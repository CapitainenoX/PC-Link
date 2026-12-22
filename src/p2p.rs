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

/// Open the server side. Returns the address part of the code.
pub async fn listen() -> Result<(Endpoint, String)> {
    let ep = Endpoint::builder(presets::N0).secret_key(identity()).alpns(vec![ALPN.to_vec()]).bind().await.map_err(|e| anyhow::anyhow!("{e:#}"))?;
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
    let ep = EP.get_or_try_init(|| async { Endpoint::builder(presets::N0).bind().await.map_err(|e| anyhow::anyhow!("réseau : {e:#}")) }).await?;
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
