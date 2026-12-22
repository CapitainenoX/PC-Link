//! Internet route without addresses: the code carries the server's public identity, and iroh finds it.
//! Both PCs meet through a public iroh relay (which only sees encrypted traffic), then switch to a
//! direct connection whenever their networks allow it. Ready in about a second, and the code never
//! changes, not even after a reboot.

use crate::common;
use anyhow::{Context, Result};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr, endpoint::Connection, endpoint::presets};
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const ALPN: &[u8] = b"pclink/3";

/// One bidirectional stream; holds its connection open.
pub struct Io {
    r: iroh::endpoint::RecvStream,
    w: iroh::endpoint::SendStream,
    _c: Connection,
}
impl AsyncRead for Io {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, b: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.r), cx, b)
    }
}
impl AsyncWrite for Io {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, b: &[u8]) -> Poll<std::io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.w), cx, b)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.w), cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.w), cx)
    }
}

/// This server's lasting identity (the code's secret can change, this stays).
fn identity() -> SecretKey {
    let p = common::state_dir().join("server.id");
    if let Ok(b) = std::fs::read(&p) {
        if let Ok(b) = <[u8; 32]>::try_from(b) {
            return SecretKey::from_bytes(&b);
        }
    }
    let k = SecretKey::from_bytes(&common::random());
    let _ = common::write_private(&p, k.to_bytes());
    k
}

pub fn valid(base: &str) -> bool {
    base.strip_prefix("iroh:").is_some_and(|i| i.parse::<EndpointId>().is_ok())
}

pub fn base() -> String {
    format!("iroh:{}", identity().public())
}

/// The defaults stop at 100 Mbit/s when the other PC is 100 ms away: they wait for news before sending more.
fn tuned() -> iroh::endpoint::QuicTransportConfig {
    iroh::endpoint::QuicTransportConfig::builder().stream_receive_window((16u32 << 20).into()).send_window(32 << 20).build()
}

/// Ask the router (UPnP, PCP, NAT-PMP) for a way in, so that the two PCs talk directly instead of through
/// a relay. It only leads to this encrypted endpoint. `PCLINK_NO_UPNP=1` leaves the router alone.
fn router() -> iroh::endpoint::PortmapperConfig {
    if std::env::var_os("PCLINK_NO_UPNP").is_some() { iroh::endpoint::PortmapperConfig::Disabled } else { Default::default() }
}

/// Open the server side. Returns the address part of the code.
pub async fn listen() -> Result<(Endpoint, String)> {
    let ep = Endpoint::builder(presets::N0).transport_config(tuned()).portmapper_config(router()).secret_key(identity()).alpns(vec![ALPN.to_vec()]).bind().await.map_err(|e| anyhow::anyhow!("{e:#}"))?;
    let base = format!("iroh:{}", ep.id());
    Ok((ep, base))
}

/// True once other PCs can reach us.
pub async fn online(ep: &Endpoint, wait: u64) -> bool {
    tokio::time::timeout(Duration::from_secs(wait), ep.online()).await.is_ok()
}

pub async fn accept(ep: &Endpoint) -> Option<impl Future<Output = Result<(Io, Connection)>> + use<>> {
    let i = ep.accept().await?;
    Some(async move {
        let c = tokio::time::timeout(Duration::from_secs(15), i).await?.map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let (w, r) = tokio::time::timeout(Duration::from_secs(15), c.accept_bi()).await??;
        Ok((Io { r, w, _c: c.clone() }, c))
    })
}

pub async fn dial(base: &str) -> Result<(Io, Connection)> {
    static EP: tokio::sync::OnceCell<Endpoint> = tokio::sync::OnceCell::const_new();
    let id: EndpointId = base.trim_start_matches("iroh:").parse().ok().context("code invalide (adresse)")?;
    let ep = EP.get_or_try_init(|| async { Endpoint::builder(presets::N0).transport_config(tuned()).portmapper_config(router()).bind().await.map_err(|e| anyhow::anyhow!("réseau : {e:#}")) }).await?;
    // Knock at every relay at once: no directory lookup to wait for.
    let mut to = EndpointAddr::new(id);
    for r in iroh::defaults::prod::default_relay_map().urls::<Vec<_>>() {
        to.addrs.insert(TransportAddr::Relay(r));
    }
    let c = tokio::time::timeout(Duration::from_secs(12), ep.connect(to, ALPN)).await.ok().and_then(|c| c.ok()).context("hors ligne : PC-Link est arrêté sur l'autre PC, ou il n'a pas Internet. Je réessaie")?;
    let (w, r) = c.open_bi().await?;
    Ok((Io { r, w, _c: c.clone() }, c))
}

/// "direct" when the two PCs talk to each other without a relay.
pub fn path(c: &Connection) -> &'static str {
    if c.paths().iter().any(|p| p.is_selected() && matches!(p.remote_addr(), TransportAddr::Ip(_))) { "Internet, direct" } else { "Internet, relais" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UdpSocket;
    use std::{net::SocketAddr, sync::Arc, time::Instant};

    /// A network that takes 50 ms each way, between a client and `to`. IPv6 on one side and IPv4 on the
    /// other: the two ends cannot find each other directly and skip it.
    async fn far(to: SocketAddr) -> SocketAddr {
        let (a, b) = (Arc::new(UdpSocket::bind("[::1]:0").await.unwrap()), Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        for s in [&a, &b] {
            let s = socket2::SockRef::from(&**s);
            let _ = (s.set_recv_buffer_size(64 << 20), s.set_send_buffer_size(64 << 20));
        }
        let addr = a.local_addr().unwrap();
        let client = Arc::new(parking_lot::Mutex::new(None::<SocketAddr>));
        for (from, out, up) in [(a.clone(), b.clone(), true), (b, a, false)] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
            let c = client.clone();
            tokio::spawn(async move {
                let mut m = vec![0u8; 65536];
                loop {
                    let Ok((n, who)) = from.recv_from(&mut m).await else { continue };
                    if up {
                        *c.lock() = Some(who);
                    }
                    let _ = tx.send((Instant::now() + Duration::from_millis(50), m[..n].to_vec()));
                }
            });
            let c = client.clone();
            tokio::spawn(async move {
                while let Some((t, m)) = rx.recv().await {
                    tokio::time::sleep_until(t.into()).await;
                    let dst = if up { Some(to) } else { *c.lock() };
                    if let Some(d) = dst {
                        let _ = out.send_to(&m, d).await;
                    }
                }
            });
        }
        addr
    }

    async fn speed(cfg: iroh::endpoint::QuicTransportConfig) -> (f64, Duration) {
        let ep = |at: &str| Endpoint::builder(presets::Minimal).relay_mode(iroh::RelayMode::Disabled).transport_config(cfg.clone()).clear_ip_transports().bind_addr(at).unwrap();
        let srv = ep("127.0.0.1:0").alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        let cli = ep("[::1]:0").bind().await.unwrap();
        let to = EndpointAddr::new(srv.id()).with_ip_addr(far(srv.bound_sockets()[0]).await);
        let s2 = srv.clone();
        tokio::spawn(async move {
            let (mut io, _c) = accept(&s2).await.unwrap().await.unwrap();
            let b = vec![7u8; 1 << 20];
            let _ = io.read_u8().await;
            while io.write_all(&b).await.is_ok() {}
        });
        let c = cli.connect(to, ALPN).await.unwrap();
        let (mut w, mut r) = c.open_bi().await.unwrap();
        w.write_all(b"x").await.unwrap();
        let (mut b, mut n, t) = (vec![0u8; 1 << 20], 0usize, Instant::now());
        let mut from = t;
        while t.elapsed() < Duration::from_secs(8) {
            let k = AsyncReadExt::read(&mut r, &mut b).await.unwrap();
            // The first seconds are the connection finding its speed.
            if t.elapsed() < Duration::from_secs(3) { from = Instant::now() } else { n += k }
        }
        let rtt = c.paths().iter().filter(|p| p.is_selected()).map(|p| p.rtt()).next().unwrap_or_default();
        (n as f64 / from.elapsed().as_secs_f64() / 1e6, rtt)
    }

    /// `cargo test --release -- --ignored --nocapture far_away`
    #[ignore = "a measure"]
    #[tokio::test(flavor = "multi_thread")]
    async fn far_away() {
        let a = speed(Default::default()).await;
        let b = speed(tuned()).await;
        println!("default {a:?}\ntuned   {b:?}");
        assert!(a.1 > Duration::from_millis(90) && b.1 > Duration::from_millis(90), "the slow network was bypassed");
    }
}
