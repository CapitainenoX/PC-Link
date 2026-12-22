//! Local WebDAV gateway for one remote disk. Windows mounts `\\\\127.0.0.1@PORT\\<secret>`; each request
//! becomes a stream on the encrypted connection. Caches folder listings briefly, drops Explorer's junk lookups.

use crate::transport::MuxStream;
use anyhow::Result;
use bytes::Bytes;
use futures_util::{StreamExt, future::BoxFuture};
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::{Request, Response, StatusCode, body::Frame, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{
        Arc,
    },
    time::{Duration, Instant},
};

type Body = BoxBody<Bytes, std::io::Error>;
/// Opens a fresh stream to the remote disk (waits a little while the connection is being restored).
pub type Open = Arc<dyn Fn() -> BoxFuture<'static, Result<MuxStream>> + Send + Sync>;

const LIST_TTL: Duration = Duration::from_secs(3);
const JUNK: [&str; 6] = ["desktop.ini", "thumbs.db", "autorun.inf", "folder.jpg", "folder.gif", "albumartsmall.jpg"];

pub struct Proxy {
    prefix: String, // "/<secret>"
    port: u16,
    open: Open,
    cache: Mutex<HashMap<String, (Instant, Bytes)>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Proxy {
    pub fn unc(&self) -> String {
        format!(r"\\127.0.0.1@{}\{}", self.port, &self.prefix[1..])
    }
    pub fn stop(&self) {
        if let Some(t) = self.task.lock().take() {
            t.abort();
        }
    }
}

pub async fn start(open: Open) -> Result<Arc<Proxy>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let px = Arc::new(Proxy {
        prefix: format!("/pcl{}", crate::common::hex(&crate::common::random::<12>())),
        port: listener.local_addr()?.port(),
        open,
        cache: Default::default(),
        task: Mutex::new(None),
    });
    let p2 = Arc::downgrade(&px);
    let t = tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else { continue };
            let Some(p) = p2.upgrade() else { return };
            let _ = sock.set_nodelay(true);
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let p = p.clone();
                    async move { Ok::<_, std::convert::Infallible>(handle(p, req).await.unwrap_or_else(|e| err(502, &e.to_string()))) }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(sock), svc).await;
            });
        }
    });
    *px.task.lock() = Some(t);
    Ok(px)
}

fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).map_err(|n| match n {}).boxed()
}

fn err(code: u16, msg: &str) -> Response<Body> {
    Response::builder().status(code).body(full(msg.to_string())).unwrap()
}

fn is_junk(path: &str) -> bool {
    let last = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("");
    let last = percent_encoding::percent_decode_str(last).decode_utf8_lossy().to_lowercase();
    JUNK.contains(&last.as_str())
}

async fn handle(px: Arc<Proxy>, req: Request<Incoming>) -> Result<Response<Body>> {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let m = method.as_str();
    // The redirector probes the server root before the share: answer locally.
    let Some(rest) = path.strip_prefix(&px.prefix).filter(|r| r.is_empty() || r.starts_with('/')).map(str::to_string) else {
        if m == "OPTIONS" {
            return Ok(Response::builder()
                .header("DAV", "1, 2")
                .header("MS-Author-Via", "DAV")
                .header("Allow", "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK")
                .body(full(""))?);
        }
        return Ok(err(404, "not found"));
    };
    if matches!(m, "PROPFIND" | "GET" | "HEAD") && is_junk(&rest) {
        return Ok(err(404, "not found"));
    }
    if !matches!(m, "GET" | "HEAD" | "PROPFIND" | "OPTIONS") {
        px.cache.lock().clear();
    }

    let mut rb = Request::builder().method(method.clone()).uri(format!("/dav{rest}{}", req.uri().query().map(|q| format!("?{q}")).unwrap_or_default())).header("host", "pclink");
    let depth = req.headers().get("depth").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    for (k, v) in req.headers() {
        match k.as_str() {
            "host" | "connection" | "keep-alive" | "transfer-encoding" | "te" | "upgrade" => {}
            "content-length" if m == "PROPFIND" => {} // set again from the body really sent
            "destination" => {
                // http://127.0.0.1:PORT/<secret>/x → http://pclink/dav/x
                let d = v.to_str().unwrap_or("");
                if let Some(i) = d.find(&px.prefix) {
                    rb = rb.header("destination", format!("http://pclink/dav{}", &d[i + px.prefix.len()..]));
                }
            }
            _ => rb = rb.header(k, v),
        }
    }
    let mut cache_key = None;
    let body: Body = if m == "PROPFIND" {
        let b = req.into_body().collect().await?.to_bytes();
        let key = format!("{depth}|{rest}|{}", fxhash(&b));
        if let Some((t, data)) = px.cache.lock().get(&key) {
            if t.elapsed() < LIST_TTL {
                return Ok(multistatus(data.clone()));
            }
        }
        cache_key = Some(key);
        // Windows asks for "everything", which by the standard leaves the disk space out: ask for it too.
        if b.is_empty() && rest.trim_matches('/').is_empty() {
            rb = rb.header("content-type", "application/xml");
            full(r#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:allprop/><D:include><D:quota-available-bytes/><D:quota-used-bytes/></D:include></D:propfind>"#)
        } else {
            full(b)
        }
    } else {
        req.into_body().map_err(std::io::Error::other).boxed()
    };

    let s = (px.open)().await?;
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s)).await?;
    tokio::spawn(conn);
    let r = tx.send_request(rb.body(body)?).await?;
    let status = r.status();
    let mut out = Response::builder().status(status);
    let xml = r.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|c| c.contains("xml"));
    for (k, v) in r.headers() {
        match k.as_str() {
            "connection" | "keep-alive" | "transfer-encoding" => {}
            "content-length" if xml => {}
            "location" => out = out.header(k, v.to_str().unwrap_or("").replacen("/dav", &px.prefix, 1)),
            _ => out = out.header(k, v),
        }
    }
    if xml {
        // Links come back as /dav/…; the mounted disk lives at /<secret>/…
        let data = r.into_body().collect().await?.to_bytes();
        let data = with_space(data);
        let fixed = Bytes::from(replace_all(&data, b">/dav", px.prefix.as_bytes()));
        if let (Some(k), StatusCode::MULTI_STATUS) = (cache_key, status) {
            let mut c = px.cache.lock();
            c.retain(|_, (t, _)| t.elapsed() < LIST_TTL);
            c.insert(k, (Instant::now(), fixed.clone()));
        }
        return Ok(out.header("content-length", fixed.len()).body(full(fixed))?);
    }
    let stream = r.into_body().into_data_stream().map(move |c| {
        // Holding `tx` keeps the one-shot connection open until the body is fully read.
        let _ = &tx;
        c.map(Frame::data).map_err(std::io::Error::other)
    });
    Ok(out.body(BodyExt::boxed(StreamBody::new(stream)))?)
}

/// Windows only reads the space of a drive from two property names of its own. Without them it
/// shows the size of the local C: drive instead.
fn with_space(data: Bytes) -> Bytes {
    let Ok(s) = std::str::from_utf8(&data) else { return data };
    let num = |tag: &str| -> Option<u64> {
        let i = s.find(&format!("<D:{tag}>"))? + tag.len() + 4;
        s[i..i + s[i..].find('<')?].parse().ok()
    };
    let (Some(free), Some(used)) = (num("quota-available-bytes"), num("quota-used-bytes")) else { return data };
    s.replacen("<D:quota-available-bytes>", &format!("<D:availablespace>{free}</D:availablespace><D:totalspace>{}</D:totalspace><D:quota-available-bytes>", free + used), 1).into()
}

fn multistatus(data: Bytes) -> Response<Body> {
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header("content-type", "application/xml; charset=utf-8")
        .header("content-length", data.len())
        .body(full(data))
        .unwrap()
}

fn replace_all(hay: &[u8], from: &[u8], to_suffix: &[u8]) -> Vec<u8> {
    // `from` is ">/dav"; we keep the '>' and swap "/dav" for the prefix.
    let mut out = Vec::with_capacity(hay.len() + 256);
    let mut i = 0;
    while i < hay.len() {
        if hay[i..].starts_with(from) {
            out.push(b'>');
            out.extend_from_slice(to_suffix);
            i += from.len();
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}

fn fxhash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3))
}

#[cfg(test)]
mod tests {
    #[test]
    fn rewrite() {
        let x = br#"<D:href>/dav/a%20b/</D:href><D:href>/dav/</D:href>"#;
        let y = super::replace_all(x, b">/dav", b"/pclXYZ");
        assert_eq!(std::str::from_utf8(&y).unwrap(), "<D:href>/pclXYZ/a%20b/</D:href><D:href>/pclXYZ/</D:href>");
        assert!(super::is_junk("/foo/Desktop.ini"));
        assert!(!super::is_junk("/foo/main.rs"));
    }
}
