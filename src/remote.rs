//! WebSocket clients: interactive PTY channel and one-shot `exec` (agent friendly).

use crate::common::{Link, Session, TAG_STDERR, TAG_STDOUT};
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::io::Write;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

pub type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub async fn connect(link: &Link, path: &str) -> Result<Ws> {
    let mut req = link.ws_url(path).into_client_request()?;
    req.headers_mut().insert("authorization", link.auth_header().parse()?);
    let pin = crate::common::PIN.lock().clone().filter(|(h, _)| crate::common::host_of(&link.base).is_some_and(|(x, _)| &x == h));
    let (ws, _) = match pin {
        Some((_, addr)) => {
            let tcp = tokio::net::TcpStream::connect(addr).await.context("connexion au tunnel")?;
            let _ = tcp.set_nodelay(true);
            tokio_tungstenite::client_async_tls(req, tcp).await.context("connexion websocket")?
        }
        None => tokio_tungstenite::connect_async(req).await.context("connexion websocket")?,
    };
    Ok(ws)
}

pub enum PtyIn {
    Data(Vec<u8>),
    Resize(u16, u16),
}

pub enum PtyOut {
    /// First message: which server terminal we are attached to.
    Meta { id: u64, title: String },
    Data(Vec<u8>),
}

/// Terminals currently alive on the server (shared by every client).
pub async fn list_sessions(client: &reqwest::Client, link: &Link) -> Result<Vec<crate::server::SessionInfo>> {
    let r = client.get(format!("{}/api/sessions", link.base)).header("authorization", link.auth_header()).send().await?;
    Ok(r.error_for_status()?.json().await?)
}

pub async fn kill_session(client: &reqwest::Client, link: &Link, id: u64) -> Result<()> {
    client.delete(format!("{}/api/sessions/{id}", link.base)).header("authorization", link.auth_header()).send().await?;
    Ok(())
}

/// Open (`attach = None`) or join a server terminal. Output goes to `on_out`;
/// returns when the terminal ends or the input side is dropped (detach).
pub async fn pty(
    link: Link,
    attach: Option<u64>,
    cols: u16,
    rows: u16,
    cwd: String,
    mut input: tokio::sync::mpsc::UnboundedReceiver<PtyIn>,
    on_out: impl Fn(PtyOut) + Send + 'static,
) -> Result<()> {
    let mut q = format!("/api/pty?cols={cols}&rows={rows}&cwd={}", percent_encoding::utf8_percent_encode(&cwd, percent_encoding::NON_ALPHANUMERIC));
    if let Some(id) = attach {
        q.push_str(&format!("&id={id}"));
    }
    let ws = connect(&link, &q).await?;
    let (mut tx, mut rx) = ws.split();
    let mut ping = tokio::time::interval(std::time::Duration::from_secs(15));
    loop {
        tokio::select! {
            i = input.recv() => match i {
                Some(PtyIn::Data(d)) => tx.send(Message::Binary(d.into())).await?,
                Some(PtyIn::Resize(c, r)) => tx.send(Message::Text(format!("{{\"resize\":[{c},{r}]}}").into())).await?,
                None => break,
            },
            m = rx.next() => match m {
                Some(Ok(Message::Binary(b))) => on_out(PtyOut::Data(b.to_vec())),
                Some(Ok(Message::Text(t))) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                    if let Some(id) = v.get("session").and_then(|x| x.as_u64()) {
                        on_out(PtyOut::Meta { id, title: v.get("title").and_then(|x| x.as_str()).unwrap_or("shell").to_string() });
                        // Joining someone else's terminal: adopt our own size.
                        tx.send(Message::Text(format!("{{\"resize\":[{cols},{rows}]}}").into())).await?;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(e)) => return Err(e.into()),
                _ => {}
            },
            _ = ping.tick() => tx.send(Message::Ping(Default::default())).await?,
        }
    }
    let _ = tx.send(Message::Close(None)).await;
    Ok(())
}

/// Map the local working dir onto the remote root when it sits on the mounted drive.
pub fn remote_cwd(s: &Session) -> String {
    let Some(d) = &s.drive else { return String::new() };
    let Ok(cwd) = std::env::current_dir() else { return String::new() };
    let c = cwd.to_string_lossy().to_string();
    let pre = format!("{}:", d.to_uppercase());
    if c.to_uppercase().starts_with(&pre) {
        c[pre.len()..].replace('\\', "/").trim_start_matches('/').to_string()
    } else {
        String::new()
    }
}

/// `pclink exec`: run one command remotely, stream stdout/stderr, return its exit code.
pub async fn exec(link: Link, cmd: String, cwd: String) -> Result<i32> {
    let ws = connect(&link, "/api/exec").await?;
    let (mut tx, mut rx) = ws.split();
    tx.send(Message::Text(serde_json::json!({ "cmd": cmd, "cwd": cwd }).to_string().into())).await?;

    // Forward piped stdin (not an interactive console), then signal EOF.
    let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<Option<Vec<u8>>>(16);
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        let _ = in_tx.send(None).await;
    } else {
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            let mut si = std::io::stdin().lock();
            loop {
                match std::io::Read::read(&mut si, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if in_tx.blocking_send(Some(buf[..n].to_vec())).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = in_tx.blocking_send(None);
        });
    }
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let mut stdin_open = true;
    loop {
        tokio::select! {
            i = in_rx.recv(), if stdin_open => match i {
                Some(Some(d)) => tx.send(Message::Binary(d.into())).await?,
                _ => { tx.send(Message::Text("eof".into())).await?; stdin_open = false; }
            },
            m = rx.next() => match m {
                Some(Ok(Message::Binary(b))) if !b.is_empty() => {
                    match b[0] {
                        TAG_STDOUT => { out.write_all(&b[1..])?; out.flush()?; }
                        TAG_STDERR => { err.write_all(&b[1..])?; err.flush()?; }
                        _ => {}
                    }
                }
                Some(Ok(Message::Text(t))) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                    if let Some(c) = v.get("exit").and_then(|c| c.as_i64()) { return Ok(c as i32) }
                }
                Some(Ok(Message::Close(_))) | None => anyhow::bail!("connexion coupée avant la fin de la commande"),
                Some(Err(e)) => return Err(e.into()),
                _ => {}
            }
        }
    }
}
