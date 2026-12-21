//! Client-side local WebDAV gateway. Windows mounts `\\127.0.0.1@PORT\<secret>` and
//! this proxy forwards to the remote server through the tunnel, adding the key,
//! keeping pooled HTTP/2 connections, caching directory listings briefly, dropping
//! Explorer junk lookups, and splitting huge uploads under the edge body limit.

use crate::common::Link;
use anyhow::Result;
use bytes::{Bytes, BytesMut};
use futures_util::{StreamExt, TryStreamExt};
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::{Request, Response, StatusCode, body::Frame, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

type Body = BoxBody<Bytes, std::io::Error>;

const LIST_TTL: Duration = Duration::from_secs(3);
const BIG_UPLOAD: u64 = 64 * 1024 * 1024; // above this, chunk (edge limit is 100 MB/request)
const CHUNK: usize = 16 * 1024 * 1024;
const JUNK: [&str; 6] = ["desktop.ini", "thumbs.db", "autorun.inf", "folder.jpg", "folder.gif", "albumartsmall.jpg"];

pub struct Proxy {
    pub link: Link,
    pub prefix: String, // "/<secret>"
    pub port: u16,
    client: reqwest::Client,
    cache: Mutex<HashMap<String, (Instant, Bytes)>>,
    pub up: AtomicU64,
    pub down: AtomicU64,
    pub reqs: AtomicU64,
    pub log: Mutex<VecDeque<(Instant, String, String)>>, // (when, method, path)
}

impl Proxy {
    fn note(&self, m: &str, p: &str) {
        let mut l = self.log.lock();
        if l.len() >= 100 {
            l.pop_front();
        }
        l.push_back((Instant::now(), m.to_string(), p.to_string()));
    }
    pub fn unc(&self) -> String {
        format!(r"\\127.0.0.1@{}\{}", self.port, &self.prefix[1..])
    }
}

pub async fn start(link: Link) -> Result<Arc<Proxy>> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let secret = &crate::common::new_key()[..24];
    let px = Arc::new(Proxy {
        link,
        prefix: format!("/pcl{secret}"),
        port,
        client: crate::common::http_client(),
        cache: Mutex::new(HashMap::new()),
        up: AtomicU64::new(0),
        down: AtomicU64::new(0),
        reqs: AtomicU64::new(0),
        log: Mutex::new(VecDeque::new()),
    });
    let p2 = px.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else { continue };
            let _ = sock.set_nodelay(true);
            let p = p2.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let p = p.clone();
                    async move { Ok::<_, std::convert::Infallible>(handle(p, req).await.unwrap_or_else(|e| err(502, &e.to_string()))) }
                });
                let _ = hyper::server::conn::http1::Builder::new().keep_alive(true).serve_connection(TokioIo::new(sock), svc).await;
            });
        }
    });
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
    px.reqs.fetch_add(1, Relaxed);
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let m = method.as_str();

    // The redirector probes the server root before the share: answer locally.
    let Some(rest) = path.strip_prefix(&px.prefix).filter(|r| r.is_empty() || r.starts_with('/')) else {
        if m == "OPTIONS" {
            return Ok(Response::builder()
                .status(200)
                .header("DAV", "1, 2")
                .header("MS-Author-Via", "DAV")
                .header("Allow", "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK")
                .body(full(""))?);
        }
        return Ok(err(404, "not found"));
    };
    let rest = rest.to_string();
    if matches!(m, "PROPFIND" | "GET" | "HEAD") && is_junk(&rest) {
        return Ok(err(404, "not found"));
    }
    let mutating = !matches!(m, "GET" | "HEAD" | "PROPFIND" | "OPTIONS");
    if mutating {
        px.cache.lock().clear();
    }
    let decoded = percent_encoding::percent_decode_str(&rest).decode_utf8_lossy().to_string();
    if !matches!(m, "PROPFIND" | "OPTIONS" | "HEAD" | "LOCK" | "UNLOCK" | "PROPPATCH") {
        px.note(m, if decoded.is_empty() { "/" } else { &decoded });
    }

    let mut url = format!("{}/dav{}", px.link.base, rest);
    if let Some(q) = req.uri().query() {
        url.push('?');
        url.push_str(q);
    }
    let depth = req.headers().get("depth").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let len: Option<u64> = req.headers().get("content-length").and_then(|v| v.to_str().ok()?.parse().ok());

    if m == "PUT" && len.is_some_and(|l| l > BIG_UPLOAD) {
        return chunked_put(&px, &decoded, req.into_body()).await;
    }

    let mut rb = px.client.request(reqwest::Method::from_bytes(m.as_bytes())?, &url).header("authorization", px.link.auth_header());
    for (k, v) in req.headers() {
        let k = k.as_str();
        if matches!(k, "host" | "connection" | "keep-alive" | "transfer-encoding" | "content-length" | "authorization" | "te" | "upgrade") {
            continue;
        }
        if k == "destination" {
            // http://127.0.0.1:PORT/<secret>/x  ->  https://tunnel/dav/x
            let d = v.to_str().unwrap_or("");
            if let Some(i) = d.find(&px.prefix) {
                rb = rb.header("destination", format!("{}/dav{}", px.link.base, &d[i + px.prefix.len()..]));
            }
            continue;
        }
        rb = rb.header(k, v);
    }

    // Request body: small ones buffered (fast path, cacheable PROPFIND), big ones streamed.
    let mut cache_key = None;
    if len.unwrap_or(0) <= 8 * 1024 * 1024 {
        let body = req.into_body().collect().await?.to_bytes();
        px.up.fetch_add(body.len() as u64, Relaxed);
        if m == "PROPFIND" {
            let key = format!("{depth}|{rest}|{}", fxhash(&body));
            if let Some((t, data)) = px.cache.lock().get(&key) {
                if t.elapsed() < LIST_TTL {
                    return Ok(multistatus(data.clone()));
                }
            }
            cache_key = Some(key);
        }
        rb = rb.body(body);
    } else {
        let pu = px.clone();
        let s = req.into_body().into_data_stream().map_ok(move |b| {
            pu.up.fetch_add(b.len() as u64, Relaxed);
            b
        });
        rb = rb.body(reqwest::Body::wrap_stream(s));
    }

    let r = rb.send().await?;
    let status = r.status().as_u16();
    let mut out = Response::builder().status(status);
    let xml = r.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|c| c.contains("xml"));
    for (k, v) in r.headers() {
        let k = k.as_str();
        if matches!(k, "connection" | "keep-alive" | "transfer-encoding" | "alt-svc" | "server" | "cf-ray" | "nel" | "report-to") || k.starts_with("cf-") {
            continue;
        }
        if xml && k == "content-length" {
            continue;
        }
        if k == "location" {
            out = out.header(k, v.to_str().unwrap_or("").replacen("/dav", &px.prefix, 1));
            continue;
        }
        out = out.header(k, v);
    }
    if xml {
        // Hrefs come back as /dav/...; the mounted share lives at /<secret>/...
        let data = r.bytes().await?;
        px.down.fetch_add(data.len() as u64, Relaxed);
        let fixed = Bytes::from(replace_all(&data, b">/dav", px.prefix.as_bytes()));
        if let (Some(k), 207) = (cache_key, status) {
            px.cache.lock().insert(k, (Instant::now(), fixed.clone()));
        }
        return Ok(out.header("content-length", fixed.len()).body(full(fixed))?);
    }
    let pd = px.clone();
    let stream = r.bytes_stream().map(move |c| match c {
        Ok(b) => {
            pd.down.fetch_add(b.len() as u64, Relaxed);
            Ok(Frame::data(b))
        }
        Err(e) => Err(std::io::Error::other(e)),
    });
    Ok(out.body(BodyExt::boxed(StreamBody::new(stream)))?)
}

fn multistatus(data: Bytes) -> Response<Body> {
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header("content-type", "application/xml; charset=utf-8")
        .header("content-length", data.len())
        .body(full(data))
        .unwrap()
}

/// Upload in 16 MB pieces through `/api/upload` (stays below the per-request edge limit).
async fn chunked_put(px: &Arc<Proxy>, path: &str, body: Incoming) -> Result<Response<Body>> {
    let mut s = body.into_data_stream();
    let mut buf = BytesMut::with_capacity(CHUNK);
    let mut offset: u64 = 0;
    loop {
        let next = s.next().await.transpose()?;
        if let Some(b) = &next {
            buf.extend_from_slice(b);
        }
        let last = next.is_none();
        if buf.len() >= CHUNK || last {
            let piece = buf.split().freeze();
            let n = piece.len() as u64;
            let r = px
                .client
                .put(format!("{}/api/upload", px.link.base))
                .query(&[("path", path.to_string()), ("offset", offset.to_string()), ("done", (last as u8).to_string())])
                .header("authorization", px.link.auth_header())
                .body(piece)
                .send()
                .await?;
            if !r.status().is_success() {
                return Ok(err(500, &format!("upload: {}", r.status())));
            }
            px.up.fetch_add(n, Relaxed);
            offset += n;
        }
        if last {
            break;
        }
    }
    Ok(Response::builder().status(201).body(full(""))?)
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
