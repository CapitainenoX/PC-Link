//! End-to-end encrypted connection carrying many streams.
//!
//! wire (WebSocket through Cloudflare, or plain TCP on the LAN)
//!   → Noise NNpsk0 (X25519 + AES-256-GCM, fresh keys per connection, the code's secret
//!     as pre-shared key: it never travels, and neither Cloudflare nor the Wi-Fi can read anything)
//!   → yamux (every command, terminal or file request is a cheap stream: no new handshake).

use crate::common::{Head, Link};
use anyhow::{Context as _, Result, anyhow, bail};
use bytes::{Bytes, BytesMut};
use futures_util::{Sink, SinkExt, Stream, StreamExt, future::ready};
use serde::{Deserialize, Serialize};
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready as rdy},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt};

/// AES-256-GCM, done by the processor's own instructions where it has them.
const AES: &str = "Noise_NNpsk0_25519_AESGCM_BLAKE2s";
/// What PC-Link 0.4.0 and older speak: only used with them, so that they can still be reached and updated.
const OLD: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"pclink/2";
const DENY: &[u8] = b"DENY";
const MAX_PLAIN: usize = 65535 - 16;

pub trait WireT: Stream<Item = io::Result<Bytes>> + Sink<Bytes, Error = io::Error> + Send {}
impl<T: Stream<Item = io::Result<Bytes>> + Sink<Bytes, Error = io::Error> + Send> WireT for T {}
pub type Wire = Pin<Box<dyn WireT>>;

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

pub fn ws_wire<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ws: tokio_tungstenite::WebSocketStream<S>) -> Wire {
    Box::pin(
        ws.sink_map_err(other)
            .with(|b: Bytes| ready(Ok::<_, io::Error>(Message::Binary(b))))
            .filter_map(|m| {
                ready(match m {
                    Ok(Message::Binary(b)) => Some(Ok(b)),
                    Ok(Message::Close(_)) => Some(Err(io::ErrorKind::ConnectionAborted.into())),
                    Ok(_) => None,
                    Err(e) => Some(Err(other(e))),
                })
            }),
    )
}

pub fn tcp_wire(s: TcpStream) -> Wire {
    let _ = s.set_nodelay(true);
    io_wire(s)
}

pub fn io_wire<S: AsyncRead + AsyncWrite + Send + 'static>(s: S) -> Wire {
    let c = tokio_util::codec::LengthDelimitedCodec::builder().length_field_length(4).max_frame_length(1 << 20).new_codec();
    // Several messages per system call instead of one.
    let mut f = tokio_util::codec::Framed::with_capacity(s, c, 256 * 1024);
    f.set_backpressure_boundary(256 * 1024);
    Box::pin(f.map(|r| r.map(BytesMut::freeze)))
}

// ------------------------------------------------------------------ Noise

/// Bytes moved by this process over encrypted links (shown on the dashboard).
pub static RX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static TX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct NoiseStream {
    wire: Wire,
    t: snow::TransportState,
    rbuf: Bytes,
    wbuf: Vec<u8>,
}

impl NoiseStream {
    fn poll_push(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.wbuf.is_empty() {
            rdy!(self.wire.as_mut().poll_ready(cx))?;
            let mut out = vec![0u8; self.wbuf.len() + 16];
            let n = self.t.write_message(&self.wbuf, &mut out).map_err(other)?;
            out.truncate(n);
            TX.fetch_add(self.wbuf.len() as u64, std::sync::atomic::Ordering::Relaxed);
            self.wbuf.clear();
            self.wire.as_mut().start_send(out.into())?;
        }
        Poll::Ready(Ok(()))
    }
}

impl futures_util::io::AsyncRead for NoiseStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        loop {
            if !self.rbuf.is_empty() {
                let n = buf.len().min(self.rbuf.len());
                buf[..n].copy_from_slice(&self.rbuf.split_to(n));
                return Poll::Ready(Ok(n));
            }
            match rdy!(self.wire.as_mut().poll_next(cx)) {
                None => return Poll::Ready(Ok(0)),
                Some(m) => {
                    let m = m?;
                    let mut out = vec![0u8; m.len()];
                    let n = self.t.read_message(&m, &mut out).map_err(other)?;
                    out.truncate(n);
                    RX.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                    self.rbuf = out.into();
                }
            }
        }
    }
}

impl futures_util::io::AsyncWrite for NoiseStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if self.wbuf.len() >= MAX_PLAIN {
            rdy!(self.poll_push(cx))?;
        }
        let n = buf.len().min(MAX_PLAIN - self.wbuf.len());
        self.wbuf.extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        rdy!(self.poll_push(cx))?;
        self.wire.as_mut().poll_flush(cx)
    }
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        rdy!(self.poll_push(cx))?;
        self.wire.as_mut().poll_close(cx)
    }
}

/// Who is connecting: a client that uses the PCs, or a PC joining the group.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Hello {
    pub node: bool,
    pub name: String,
    /// Speaks AES. Said (authenticated) in the old encryption too: a PC that also does then knows
    /// that somebody in between pushed them to it, and refuses.
    pub aes: bool,
}

/// Connect with AES, or with the older encryption if the other PC does not know AES yet.
/// `dial` is called again for that: a refused connection cannot be used twice.
pub async fn secure<T, F: Future<Output = Result<(Wire, T)>>>(dial: impl Fn() -> F, key: &[u8; 32], hello: &Hello) -> Result<(NoiseStream, T)> {
    let (w, t) = dial().await?;
    let e = match handshake_client(w, key, hello, AES).await {
        Ok(s) => return Ok((s, t)),
        Err(e) => e,
    };
    if !e.is::<Denied>() {
        return Err(e);
    }
    let (w, t) = dial().await?;
    Ok((handshake_client(w, key, hello, OLD).await?, t))
}

#[derive(Debug)]
struct Denied;
impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("code refusé : il a été changé sur l'autre PC")
    }
}
impl std::error::Error for Denied {}

async fn handshake_client(mut wire: Wire, key: &[u8; 32], hello: &Hello, pattern: &str) -> Result<NoiseStream> {
    let hello = &Hello { aes: true, ..hello.clone() };
    let mut hs = snow::Builder::new(pattern.parse()?).prologue(PROLOGUE)?.psk(0, key)?.build_initiator()?;
    let mut buf = vec![0u8; 4096];
    let n = hs.write_message(&serde_json::to_vec(hello)?, &mut buf)?;
    wire.send(Bytes::copy_from_slice(&buf[..n])).await?;
    let m = tokio::time::timeout(Duration::from_secs(15), wire.next()).await.context("le PC ne répond pas")?.context("le PC a fermé la connexion")??;
    if m.as_ref() == DENY {
        return Err(Denied.into());
    }
    hs.read_message(&m, &mut buf).map_err(|_| anyhow!("code refusé : chiffrement différent"))?;
    let mut t = hs.into_transport_mode()?;
    // Key confirmation: the server registers nothing before this (blocks replayed hellos).
    let n = t.write_message(b"ok", &mut buf)?;
    wire.send(Bytes::copy_from_slice(&buf[..n])).await?;
    Ok(NoiseStream { wire, t, rbuf: Bytes::new(), wbuf: vec![] })
}

/// Also returns which of the `keys` was used: each one is a different access to this PC.
pub async fn handshake_server(mut wire: Wire, keys: &[[u8; 32]]) -> Result<(NoiseStream, Hello, usize)> {
    let wait = Duration::from_secs(15);
    let mut buf = vec![0u8; 65535];
    let m = tokio::time::timeout(wait, wire.next()).await?.context("fermé")??;
    let mut found = None;
    for (pattern, i, key) in [AES, OLD].iter().flat_map(|p| keys.iter().enumerate().map(move |(i, k)| (*p, i, k))) {
        let mut hs = snow::Builder::new(pattern.parse()?).prologue(PROLOGUE)?.psk(0, key)?.build_responder()?;
        if let Ok(n) = hs.read_message(&m, &mut buf) {
            let hello: Hello = serde_json::from_slice(&buf[..n])?;
            if pattern == AES || !hello.aes {
                found = Some((hs, hello, i));
            }
            break;
        }
    }
    let Some((mut hs, hello, which)) = found else {
        let _ = wire.send(Bytes::from_static(DENY)).await;
        // Closing at once could overtake the answer: the other side hangs up first.
        let _ = tokio::time::timeout(Duration::from_secs(2), wire.next()).await;
        let _ = wire.close().await;
        bail!("code refusé");
    };
    let n = hs.write_message(&[], &mut buf)?;
    wire.send(Bytes::copy_from_slice(&buf[..n])).await?;
    let mut t = hs.into_transport_mode()?;
    let m = tokio::time::timeout(wait, wire.next()).await?.context("fermé")??;
    let n = t.read_message(&m, &mut buf).map_err(|_| anyhow!("confirmation invalide"))?;
    if &buf[..n] != b"ok" {
        bail!("confirmation invalide");
    }
    Ok((NoiseStream { wire, t, rbuf: Bytes::new(), wbuf: vec![] }, hello, which))
}

// ------------------------------------------------------------------ streams

pub type MuxStream = BufReader<Compat<yamux::Stream>>;
type Opener = oneshot::Sender<MuxStream>;

/// Handle on a live encrypted connection; clone freely.
#[derive(Clone)]
pub struct Mux {
    tx: mpsc::UnboundedSender<Opener>,
    dead: watch::Receiver<bool>,
    stop: Arc<watch::Sender<bool>>,
}

impl Mux {
    pub fn new(ns: NoiseStream, client: bool, on_stream: impl Fn(MuxStream) + Send + Sync + 'static) -> Mux {
        let (tx, mut rx) = mpsc::unbounded_channel::<Opener>();
        let (dead_tx, dead) = watch::channel(false);
        let (stop, mut stopped) = watch::channel(false);
        tokio::spawn(async move {
            // Its small default blocks are the fast ones: larger ones made uploads a third slower.
            let mut conn = yamux::Connection::new(ns, yamux::Config::default(), if client { yamux::Mode::Client } else { yamux::Mode::Server });
            let mut want: Option<Opener> = None;
            let mut open = true;
            let drive = std::future::poll_fn(|cx| {
                loop {
                    if want.is_none() && open {
                        match rx.poll_recv(cx) {
                            Poll::Ready(Some(o)) => want = Some(o),
                            Poll::Ready(None) => open = false,
                            Poll::Pending => {}
                        }
                    }
                    let mut again = false;
                    if want.is_some() {
                        match conn.poll_new_outbound(cx) {
                            Poll::Ready(Ok(s)) => {
                                let _ = want.take().unwrap().send(BufReader::with_capacity(16 * 1024, s.compat()));
                                again = true;
                            }
                            Poll::Ready(Err(_)) => return Poll::Ready(()),
                            Poll::Pending => {}
                        }
                    }
                    match conn.poll_next_inbound(cx) {
                        Poll::Ready(Some(Ok(s))) => {
                            on_stream(BufReader::with_capacity(16 * 1024, s.compat()));
                            again = true;
                        }
                        Poll::Ready(_) => return Poll::Ready(()),
                        Poll::Pending => {}
                    }
                    if !again {
                        return Poll::Pending;
                    }
                }
            });
            let halted = async {
                // Losing the handle is not a request to stop: its streams may still be in use.
                if stopped.wait_for(|s| *s).await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! { _ = drive => {}, _ = halted => {} }
            let _ = tokio::time::timeout(Duration::from_secs(1), std::future::poll_fn(|cx| conn.poll_close(cx))).await;
            let _ = dead_tx.send(true);
        });
        Mux { tx, dead, stop: Arc::new(stop) }
    }

    pub async fn open(&self, h: &Head) -> Result<MuxStream> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(tx).map_err(|_| anyhow!("connexion perdue"))?;
        let mut s = rx.await.map_err(|_| anyhow!("connexion perdue"))?;
        send_head(&mut s, h).await?;
        Ok(s)
    }
    pub fn close(&self) {
        let _ = self.stop.send(true);
    }
    pub fn is_dead(&self) -> bool {
        *self.dead.borrow()
    }
    pub async fn closed(&self) {
        let _ = self.dead.clone().wait_for(|d| *d).await;
    }
}

/// Anything that carries one operation (encrypted stream, or the local agent's socket).
pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}
pub type BoxIo = Box<dyn Io>;

pub async fn send_head<W: AsyncWrite + Unpin>(w: &mut W, h: &Head) -> Result<()> {
    let mut l = serde_json::to_vec(h)?;
    l.push(b'\n');
    w.write_all(&l).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read_line<R: AsyncReadExt + Unpin>(r: &mut R) -> Result<String> {
    // Byte by byte: `r` is buffered, and nothing after the line may be swallowed.
    let mut v = vec![];
    loop {
        let b = r.read_u8().await.context("connexion fermée")?;
        if b == b'\n' {
            return Ok(String::from_utf8(v)?);
        }
        v.push(b);
        if v.len() > 1 << 20 {
            bail!("ligne trop longue");
        }
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, tag: u8, data: &[u8]) -> io::Result<()> {
    let mut f = Vec::with_capacity(data.len() + 5);
    f.push(tag);
    f.extend_from_slice(&(data.len() as u32).to_le_bytes());
    f.extend_from_slice(data);
    w.write_all(&f).await?;
    w.flush().await
}

/// Not cancel-safe: run it in its own task, never directly in a `select!` branch.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let tag = r.read_u8().await?;
    let n = r.read_u32_le().await? as usize;
    if n > 16 << 20 {
        return Err(other("trame trop grande"));
    }
    let mut v = vec![0; n];
    r.read_exact(&mut v).await?;
    Ok((tag, v))
}

/// Frames read by a background task (safe to `select!` on).
pub fn frames<R: AsyncRead + Send + Unpin + 'static>(mut r: R) -> mpsc::Receiver<(u8, Vec<u8>)> {
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move {
        while let Ok(f) = read_frame(&mut r).await {
            if tx.send(f).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// Text from another PC ends up on a screen: a control character in it (an escape sequence in the name
/// of a program or a folder) would be obeyed by the terminal. Only messages may have several lines.
pub fn tame(v: &mut serde_json::Value) {
    fn clean(s: &mut String, lines: bool) {
        if s.chars().any(|c| c.is_control()) {
            *s = s.chars().filter(|c| !c.is_control() || (lines && *c == '\n')).collect();
        }
    }
    match v {
        serde_json::Value::String(s) => clean(s, false),
        serde_json::Value::Array(a) => a.iter_mut().for_each(tame),
        serde_json::Value::Object(o) => {
            for (k, v) in o.iter_mut() {
                match v {
                    serde_json::Value::String(s) => clean(s, k == "err" || k == "message"),
                    v => tame(v),
                }
            }
        }
        _ => {}
    }
}

/// A line of JSON from another PC.
pub fn parse(l: &str) -> Result<serde_json::Value> {
    let mut v = serde_json::from_str(l)?;
    tame(&mut v);
    Ok(v)
}

/// One question, one JSON answer. `{"err": …}` becomes an error.
pub async fn ask<S: Io>(s: S) -> Result<serde_json::Value> {
    ask_for(s, 20).await
}

/// Same, for answers that take long.
pub async fn ask_for<S: Io>(mut s: S, secs: u64) -> Result<serde_json::Value> {
    let mut l = String::new();
    let mut r = BufReader::new(&mut s);
    tokio::time::timeout(Duration::from_secs(secs), r.read_line(&mut l)).await.context("pas de réponse")??;
    if l.is_empty() {
        bail!("connexion fermée");
    }
    let v = parse(&l)?;
    if let Some(e) = v.get("err").and_then(|e| e.as_str()) {
        bail!("{e}");
    }
    Ok(v)
}

// ------------------------------------------------------------------ dialing

async fn dial_tcp(a: std::net::SocketAddr) -> Result<Wire> {
    let mut w = tcp_wire(tokio::time::timeout(Duration::from_secs(6), TcpStream::connect(a)).await.context("pas de réponse")??);
    w.send(Bytes::from_static(b"T")).await?;
    Ok(w)
}

/// One TLS setup for the whole process, so later connections resume faster.
fn tls() -> &'static tokio_rustls::TlsConnector {
    #![allow(deprecated)] // the provider is installed in main
    static T: std::sync::OnceLock<tokio_rustls::TlsConnector> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        tokio_rustls::TlsConnector::from(Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth()))
    })
}

pub async fn dial_ws(base: &str) -> Result<Wire> {
    let host = base.trim_start_matches("https://").trim_end_matches('/').to_string();
    // Every Cloudflare entry point serves every address. Going through a well-known one avoids waiting
    // for the new name to reach DNS resolvers, which also remember "does not exist" for a while.
    let name = if host.ends_with(".trycloudflare.com") { "trycloudflare.com" } else { &host };
    let a = crate::common::resolve(name, 443).await.context("pas d'accès à Internet")?;
    let s = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(a)).await.context("pas de réponse")??;
    let _ = s.set_nodelay(true);
    let (ws, _) = tokio::time::timeout(Duration::from_secs(15), async {
        let s = tls().connect(host.clone().try_into()?, s).await?;
        anyhow::Ok(tokio_tungstenite::client_async(format!("ws://{host}/t"), s).await?)
    })
    .await
    .context("pas de réponse")?
    .map_err(|e| {
        let m = e.to_string();
        if m.contains("530") || m.contains("502") || m.contains("404") { anyhow!("pas encore joignable par Internet : l'adresse est neuve (jusqu'à quelques minutes), ou PC-Link est arrêté là-bas. Je réessaie") } else { anyhow!(m) }
    })?;
    Ok(ws_wire(ws))
}

/// How a connection reached the other PC.
pub enum Route {
    Lan,
    Cloudflare,
    P2p(iroh::endpoint::Connection),
}
impl Route {
    pub fn label(&self) -> &'static str {
        match self {
            Route::Lan => "réseau local",
            Route::Cloudflare => "Internet, Cloudflare",
            Route::P2p(c) => crate::p2p::path(c),
        }
    }
}

/// Reach a server the fastest way: its local network address and its public one at the same time.
pub async fn dial(link: &Link, hello: &Hello) -> Result<(NoiseStream, Route)> {
    let lan = async {
        let a = crate::lan::find(&link.id()).await?;
        secure(|| async move { Ok((dial_tcp(a).await?, ())) }, &link.key, hello).await.ok().map(|x| x.0)
    };
    let reach = || async {
        anyhow::Ok(if let Some(a) = link.base.strip_prefix("tcp://") {
            (dial_tcp(a.parse()?).await?, Route::Lan)
        } else if link.base.starts_with("iroh:") {
            let (io, c) = crate::p2p::dial(&link.base).await?;
            (io_wire(io), Route::P2p(c))
        } else {
            (dial_ws(&link.base).await?, Route::Cloudflare)
        })
    };
    let net = secure(reach, &link.key, hello);
    tokio::pin!(lan, net);
    tokio::select! {
        biased;
        l = &mut lan => match l {
            Some(s) => Ok((s, Route::Lan)),
            None => net.await,
        },
        n = &mut net => match n {
            Ok(x) => Ok(x),
            Err(e) => lan.await.map(|s| (s, Route::Lan)).ok_or(e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::random;

    async fn pair(a: [u8; 32], b: [u8; 32], pattern: &str) -> (Result<NoiseStream>, Result<(NoiseStream, Hello, usize)>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let c = async { handshake_client(tcp_wire(TcpStream::connect(addr).await.unwrap()), &a, &Hello { name: "x".into(), ..Default::default() }, pattern).await };
        let s = async { handshake_server(tcp_wire(l.accept().await.unwrap().0), &[random(), b]).await };
        tokio::join!(c, s)
    }

    #[tokio::test]
    async fn encrypted_streams() {
        let k = random();
        let (c, s) = pair(k, k, AES).await;
        let (s, hello, which) = s.unwrap();
        assert_eq!((hello.name.as_str(), which), ("x", 1));
        let _srv = Mux::new(s, false, |mut st| {
            tokio::spawn(async move {
                let h: Head = serde_json::from_str(&read_line(&mut st).await.unwrap()).unwrap();
                assert_eq!(h.op, "echo");
                while let Ok((t, d)) = read_frame(&mut st).await {
                    write_frame(&mut st, t, &d).await.unwrap();
                }
            });
        });
        let c = Mux::new(c.unwrap(), true, |_| {});
        let big = vec![7u8; 3_000_000];
        let jobs = (0..8u8).map(|i| {
            let (c, big) = (c.clone(), big.clone());
            tokio::spawn(async move {
                let mut s = c.open(&Head { op: "echo".into(), ..Default::default() }).await.unwrap();
                let (mut r, mut w) = tokio::io::split(&mut s);
                let (a, b) = tokio::join!(read_frame(&mut r), write_frame(&mut w, i, &big));
                b.unwrap();
                assert_eq!(a.unwrap(), (i, big.clone()));
            })
        });
        for j in jobs {
            j.await.unwrap();
        }
    }

    #[tokio::test]
    async fn pushed_to_the_old_encryption_is_refused() {
        let k = random();
        let (c, s) = pair(k, k, OLD).await;
        assert!(c.err().unwrap().is::<Denied>() && s.is_err());
    }

    #[test]
    fn text_from_another_pc_cannot_drive_the_terminal() {
        let v = parse(r#"[{"name":"a\u001b]0;x\u0007b\nc","top":[{"name":"\u009b2Jz"}],"n":3},{"err":"un\ndeux\u001b[2J"}]"#).unwrap();
        assert_eq!(v.to_string(), r#"[{"name":"a]0;xbc","top":[{"name":"2Jz"}],"n":3},{"err":"un\ndeux[2J"}]"#);
    }

    #[tokio::test]
    async fn wrong_code_is_refused() {
        let (c, s) = pair(random(), random(), AES).await;
        assert!(c.err().unwrap().to_string().contains("code refusé"));
        assert!(s.is_err());
    }
}
