//! Local network: find PCs running PC-Link, and hand over a code after a human check.
//!
//! Discovery answers with a name only. The code itself is sent over a fresh encrypted channel,
//! after someone at the server PC has approved a number shown on both screens. Nonces are
//! committed first, so a machine in the middle cannot make both numbers match.

use crate::common::{self, sha256};
use crate::transport::{Wire, tcp_wire};
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};
use tokio::net::{TcpStream, UdpSocket};

fn udp_port() -> u16 {
    std::env::var("PCLINK_UDP").ok().and_then(|p| p.parse().ok()).unwrap_or(47810)
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Query {
    pclink: u8,
    q: String,
    id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Found {
    pub name: String,
    pub port: u16,
    /// True when it is the server the query asked for.
    #[serde(default)]
    pub hit: bool,
    #[serde(skip)]
    pub addr: Option<SocketAddr>,
}

/// Answer discovery queries (runs for the server's whole life).
pub async fn responder(name: String, port: u16, mine: impl Fn(&str) -> bool) {
    let bind = || -> std::io::Result<UdpSocket> {
        let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
        s.set_reuse_address(true)?; // several servers on one PC all hear the broadcast
        s.set_nonblocking(true)?;
        s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, udp_port())).into())?;
        UdpSocket::from_std(s.into())
    };
    let Ok(s) = bind() else { return };
    let mut b = [0u8; 1024];
    loop {
        let Ok((n, from)) = s.recv_from(&mut b).await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Ok(q) = serde_json::from_slice::<Query>(&b[..n]) else { continue };
        if q.pclink != 2 || q.q != "who" {
            continue;
        }
        let hit = !q.id.is_empty() && mine(&q.id);
        if q.id.is_empty() || hit {
            let r = Found { name: name.clone(), port, hit, addr: None };
            let _ = s.send_to(&serde_json::to_vec(&r).unwrap(), from).await;
        }
    }
}

/// Broadcast address of every IPv4 network this PC is on (Wi-Fi, Ethernet…), plus loopback.
fn targets() -> Vec<Ipv4Addr> {
    let mut v = vec![Ipv4Addr::LOCALHOST, Ipv4Addr::BROADCAST];
    for (_, n) in sysinfo::Networks::new_with_refreshed_list().iter() {
        for ip in n.ip_networks() {
            if let std::net::IpAddr::V4(a) = ip.addr {
                if !a.is_loopback() && ip.prefix < 31 {
                    v.push(Ipv4Addr::from(u32::from(a) | (u32::MAX >> ip.prefix)));
                }
            }
        }
    }
    v.sort();
    v.dedup();
    v
}

async fn query(id: &str, wait: Duration, first_only: bool) -> Vec<Found> {
    let mut out: Vec<Found> = vec![];
    let Ok(s) = UdpSocket::bind("0.0.0.0:0").await else { return out };
    let _ = s.set_broadcast(true);
    let q = serde_json::to_vec(&Query { pclink: 2, q: "who".into(), id: id.into() }).unwrap();
    let targets = tokio::task::spawn_blocking(targets).await.unwrap_or_default();
    let end = Instant::now() + wait;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut b = [0u8; 1024];
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(end.into()) => return out,
            _ = tick.tick() => for t in &targets { let _ = s.send_to(&q, SocketAddrV4::new(*t, udp_port())).await; },
            r = s.recv_from(&mut b) => {
                let Ok((n, from)) = r else { continue };
                let Ok(mut f) = serde_json::from_slice::<Found>(&b[..n]) else { continue };
                f.name = f.name.chars().filter(|c| !c.is_control()).take(40).collect();
                f.addr = Some(SocketAddr::new(from.ip(), f.port));
                if first_only && f.hit { return vec![f] }
                // The same PC answers on several interfaces: keep one line per PC.
                if !out.iter().any(|o| o.name == f.name && o.port == f.port) { out.push(f) }
            }
        }
    }
}

/// The server with this id, if it is on the local network.
pub async fn find(id: &str) -> Option<SocketAddr> {
    query(id, Duration::from_millis(600), true).await.pop().filter(|f| f.hit).and_then(|f| f.addr)
}

/// Every PC sharing with PC-Link on the local network.
pub async fn scan() -> Vec<Found> {
    let mut v = query("", Duration::from_millis(1500), false).await;
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

// ------------------------------------------------------------------ pairing

const AES: &str = "Noise_NN_25519_AESGCM_BLAKE2s";
/// For PC-Link 0.4.0 and older.
const OLD: &str = "Noise_NN_25519_ChaChaPoly_BLAKE2s";

struct Chan {
    wire: Wire,
    t: snow::TransportState,
    hash: Vec<u8>,
}

impl Chan {
    async fn send(&mut self, b: &[u8]) -> Result<()> {
        let mut out = vec![0u8; b.len() + 16];
        self.t.write_message(b, &mut out)?;
        self.wire.send(out.into()).await?;
        Ok(())
    }
    async fn recv(&mut self, wait: u64) -> Result<Vec<u8>> {
        let m = recv(&mut self.wire, wait).await?;
        let mut out = vec![0u8; m.len()];
        let n = self.t.read_message(&m, &mut out)?;
        out.truncate(n);
        Ok(out)
    }
}

async fn recv(w: &mut Wire, wait: u64) -> Result<Bytes> {
    Ok(tokio::time::timeout(Duration::from_secs(wait), w.next()).await.context("pas de réponse de l'autre PC")?.context("l'autre PC a fermé la connexion")??)
}

fn number(hash: &[u8], a: &[u8], b: &[u8]) -> String {
    let h = sha256(&[b"pclink-pair", hash, a, b]);
    format!("{:06}", u32::from_le_bytes(h[..4].try_into().unwrap()) % 1_000_000)
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Answer {
    code: String,
    err: String,
}

/// Encrypted channel to a PC (`Q` = AES, `P` = before 0.4.1).
async fn channel(to: SocketAddr, aes: bool) -> Result<Chan> {
    let s = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(to)).await.context("PC injoignable (pare-feu ?)")??;
    let mut wire = tcp_wire(s);
    wire.send(Bytes::from_static(if aes { b"Q" } else { b"P" })).await?;
    let mut hs = snow::Builder::new(if aes { AES } else { OLD }.parse()?).build_initiator()?;
    let mut buf = vec![0u8; 2048];
    // Part of what the displayed number is made from: nobody in between can hide that we know AES.
    let n = hs.write_message(b"aes", &mut buf)?;
    wire.send(Bytes::copy_from_slice(&buf[..n])).await?;
    let m = recv(&mut wire, 10).await?;
    hs.read_message(&m, &mut buf)?;
    let hash = hs.get_handshake_hash().to_vec();
    Ok(Chan { wire, t: hs.into_transport_mode()?, hash })
}

/// Ask a PC for its code. `show` receives the number to compare; returns once the other side decides.
pub async fn request_code(to: SocketAddr, show: impl FnOnce(String)) -> Result<String> {
    let mut c = match channel(to, true).await {
        Ok(c) => c,
        Err(_) => channel(to, false).await?,
    };
    let mine: [u8; 32] = common::random();
    let mut first = sha256(&[&mine]).to_vec();
    first.extend_from_slice(common::host_name().as_bytes());
    c.send(&first).await?;
    let theirs = c.recv(10).await?;
    c.send(&mine).await?;
    show(number(&c.hash, &mine, &theirs));
    let a: Answer = serde_json::from_value(crate::transport::parse(&String::from_utf8_lossy(&c.recv(130).await?))?)?;
    if !a.err.is_empty() {
        bail!("{}", a.err);
    }
    Ok(a.code)
}

/// Server side: `decide(name, number)` waits for the person in front of this PC.
pub async fn give_code<F: Future<Output = Result<String>>>(mut wire: Wire, aes: bool, decide: impl FnOnce(String, String) -> F) -> Result<()> {
    let mut hs = snow::Builder::new(if aes { AES } else { OLD }.parse()?).build_responder()?;
    let mut buf = vec![0u8; 2048];
    let m = recv(&mut wire, 10).await?;
    let n = hs.read_message(&m, &mut buf)?;
    if !aes && &buf[..n] == b"aes" {
        bail!("demande falsifiée : chiffrement affaibli en route");
    }
    let n = hs.write_message(&[], &mut buf)?;
    wire.send(Bytes::copy_from_slice(&buf[..n])).await?;
    let hash = hs.get_handshake_hash().to_vec();
    let mut c = Chan { wire, t: hs.into_transport_mode()?, hash };
    let first = c.recv(10).await?;
    if first.len() < 32 {
        bail!("demande invalide");
    }
    let name: String = String::from_utf8_lossy(&first[32..]).chars().filter(|c| !c.is_control()).take(40).collect();
    let mine: [u8; 32] = common::random();
    c.send(&mine).await?;
    let theirs = c.recv(10).await?;
    if sha256(&[&theirs])[..] != first[..32] {
        return Err(anyhow!("demande falsifiée"));
    }
    let a = match decide(name, number(&c.hash, &theirs, &mine)).await {
        Ok(code) => Answer { code, ..Default::default() },
        Err(e) => Answer { err: e.to_string(), ..Default::default() },
    };
    c.send(&serde_json::to_vec(&a)?).await?;
    let _ = c.wire.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn pushed_to_the_old_encryption_is_refused() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            // Somebody in between drops the AES request, so that the client falls back.
            drop(l.accept().await.unwrap());
            let mut w = tcp_wire(l.accept().await.unwrap().0);
            assert_eq!(recv(&mut w, 5).await.unwrap().as_ref(), b"P");
            give_code(w, false, |_, _| async { Ok("secret".into()) }).await
        });
        assert!(request_code(addr, |_| panic!("no number may be shown")).await.is_err());
        assert!(srv.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn pairing_shows_the_same_number() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        tokio::spawn(async move {
            let mut w = tcp_wire(l.accept().await.unwrap().0);
            assert_eq!(recv(&mut w, 5).await.unwrap().as_ref(), b"Q");
            give_code(w, true, |_, n| async move {
                tx2.send(n).unwrap();
                Ok("pcl2_test".into())
            })
            .await
            .unwrap();
        });
        let code = request_code(addr, move |n| tx.send(n).unwrap()).await.unwrap();
        assert_eq!(code, "pcl2_test");
        assert_eq!(rx.recv().unwrap(), rx.recv().unwrap());
    }
}
