//! Shared pieces: connection code, auth, local state paths, protocol constants.

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const CODE_PREFIX: &str = "pcl1_";

/// Exec stream tags (first byte of each binary frame sent by the server).
pub const TAG_STDOUT: u8 = 1;
pub const TAG_STDERR: u8 = 2;

/// Everything a client needs to reach a server: base URL + 256-bit secret.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Link {
    pub base: String,
    pub key: String, // hex, 64 chars
}

impl Link {
    /// Long opaque code the user pastes on the client: `pcl1_<base64url(key|base)>`.
    pub fn encode(&self) -> String {
        let mut raw = hex_decode(&self.key).expect("key is hex");
        raw.extend_from_slice(self.base.as_bytes());
        format!("{CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw))
    }

    pub fn decode(code: &str) -> Result<Link> {
        let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        let body = code.strip_prefix(CODE_PREFIX).context("code invalide (préfixe pcl1_ attendu)")?;
        let raw = URL_SAFE_NO_PAD.decode(body).context("code invalide (base64)")?;
        if raw.len() < 32 + 8 {
            bail!("code invalide (trop court)");
        }
        let key = hex_encode(&raw[..32]);
        let base = String::from_utf8(raw[32..].to_vec()).context("code invalide (url)")?;
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            bail!("code invalide (url)");
        }
        Ok(Link { base, key })
    }

    pub fn auth_header(&self) -> String {
        format!("Bearer {}", self.key)
    }

    pub fn ws_url(&self, path: &str) -> String {
        let b = self.base.replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
        format!("{b}{path}")
    }
}

pub fn new_key() -> String {
    let mut k = [0u8; 32];
    rand::fill(&mut k);
    hex_encode(&k)
}

pub fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// Constant-time check of an `Authorization: Bearer <key>` value.
pub fn check_auth(header: Option<&str>, key: &str) -> bool {
    use subtle::ConstantTimeEq;
    let Some(v) = header.and_then(|h| h.strip_prefix("Bearer ")) else { return false };
    v.len() == key.len() && bool::from(v.as_bytes().ct_eq(key.as_bytes()))
}

/// `~/.pclink` — local state (kept out of AppData on purpose: easy to find, portable).
pub fn state_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
    let d = PathBuf::from(home).join(".pclink");
    let _ = std::fs::create_dir_all(&d);
    d
}

/// Active client session, written by `connect`, read by `exec` / `shell`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub link: Link,
    pub drive: Option<String>,
    pub remote_root: String,
    pub pid: u32,
}

impl Session {
    pub fn path() -> PathBuf {
        state_dir().join("session.json")
    }
    pub fn save(&self) -> Result<()> {
        std::fs::write(Self::path(), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
    pub fn load() -> Option<Session> {
        serde_json::from_slice(&std::fs::read(Self::path()).ok()?).ok()
    }
    pub fn clear() {
        let _ = std::fs::remove_file(Self::path());
    }
}

/// Remote machine description returned by `/api/info`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Info {
    pub host: String,
    pub os: String,
    pub root: String,
    pub version: String,
    pub cpu: f32,
    pub cores: usize,
    pub mem_used: u64,
    pub mem_total: u64,
    pub disk_free: u64,
    pub disk_total: u64,
    pub sessions: usize,
}

pub fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["o", "Ko", "Mo", "Go", "To"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} o") } else { format!("{v:.1} {}", U[i]) }
}

/// Host pinned to an address found over DNS-over-HTTPS (see `prepare_dns`).
pub static PIN: parking_lot::Mutex<Option<(String, std::net::SocketAddr)>> = parking_lot::Mutex::new(None);

/// Ask Cloudflare's resolver directly (bypasses a stale/negative local DNS cache).
pub async fn doh_resolve(host: &str) -> Option<std::net::IpAddr> {
    let c = reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build().ok()?;
    let v: serde_json::Value = c
        .get("https://1.1.1.1/dns-query")
        .query(&[("name", host), ("type", "A")])
        .header("accept", "application/dns-json")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    v.get("Answer")?.as_array()?.iter().filter(|a| a.get("type").and_then(|t| t.as_u64()) == Some(1)).find_map(|a| a.get("data")?.as_str()?.parse().ok())
}

pub fn host_of(base: &str) -> Option<(String, u16)> {
    let u = url::Url::parse(base).ok()?;
    Some((u.host_str()?.to_string(), u.port_or_known_default()?))
}

/// A brand-new quick tunnel name can take a minute to exist in DNS, and Windows caches
/// the "not found" answer. If the system resolver fails, resolve over DoH and pin it.
pub async fn prepare_dns(link: &Link) {
    let Some((host, port)) = host_of(&link.base) else { return };
    if host.parse::<std::net::IpAddr>().is_ok() || host == "localhost" {
        return;
    }
    let start = std::time::Instant::now();
    let mut warned = false;
    loop {
        if tokio::net::lookup_host((host.as_str(), port)).await.map(|mut a| a.next().is_some()).unwrap_or(false) {
            return;
        }
        if let Some(ip) = doh_resolve(&host).await {
            *PIN.lock() = Some((host, std::net::SocketAddr::new(ip, port)));
            return;
        }
        if start.elapsed().as_secs() > 120 {
            return;
        }
        if !warned {
            eprint!("(nom du tunnel pas encore propagé, j'attends…) ");
            warned = true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Build a reqwest client tuned for the tunnel: pooled keep-alive, HTTP/2 when offered.
pub fn http_client() -> reqwest::Client {
    let mut b = reqwest::Client::builder();
    if let Some((h, a)) = PIN.lock().clone() {
        b = b.resolve(&h, a);
    }
    b
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .tcp_nodelay(true)
        .connect_timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("http client")
}

/// Fetch server info (also validates the code).
pub async fn fetch_info(client: &reqwest::Client, link: &Link) -> Result<Info> {
    let r = client
        .get(format!("{}/api/info", link.base))
        .header("authorization", link.auth_header())
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .context("serveur injoignable")?;
    if r.status() == 401 {
        bail!("code refusé par le serveur (clé incorrecte)");
    }
    if !r.status().is_success() {
        bail!("le serveur a répondu {}", r.status());
    }
    Ok(r.json().await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn code_roundtrip() {
        let l = Link { base: "https://abc-def.trycloudflare.com".into(), key: new_key() };
        let c = l.encode();
        let d = Link::decode(&format!("  {c}\n")).unwrap();
        assert_eq!(d.base, l.base);
        assert_eq!(d.key, l.key);
        assert!(check_auth(Some(&l.auth_header()), &l.key));
        assert!(!check_auth(Some("Bearer nope"), &l.key));
        assert!(!check_auth(None, &l.key));
    }
}
