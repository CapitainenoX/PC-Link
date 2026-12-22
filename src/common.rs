//! Shared pieces: connection code, wire messages, local state paths, logs, small HTTP client.

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const CODE_PREFIX: &str = "pcl2_";

/// Everything needed to reach a server: public address + 256-bit secret.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub base: String,
    pub key: [u8; 32],
}

impl Link {
    pub fn encode(&self) -> String {
        let mut raw = self.key.to_vec();
        raw.extend_from_slice(self.base.as_bytes());
        format!("{CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw))
    }

    pub fn decode(code: &str) -> Result<Link> {
        let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        if code.starts_with("pcl1_") {
            bail!("ce code vient d'une ancienne version : mets PC-Link à jour sur l'autre PC, puis reprends son nouveau code");
        }
        let body = code.strip_prefix(CODE_PREFIX).context("code invalide (il commence par pcl2_)")?;
        let raw = URL_SAFE_NO_PAD.decode(body).context("code invalide (incomplet ou mal copié)")?;
        if raw.len() < 32 + 8 {
            bail!("code invalide (trop court)");
        }
        let base = String::from_utf8(raw[32..].to_vec()).context("code invalide (adresse)")?;
        if !(base.starts_with("https://") || base.starts_with("tcp://") || base.starts_with("iroh:")) {
            bail!("code invalide (adresse)");
        }
        Ok(Link { base, key: raw[..32].try_into().unwrap() })
    }

    /// Short tag that recognises the same server on the local network without revealing the key.
    pub fn id(&self) -> String {
        key_id(&self.key)
    }
}

pub fn key_id(key: &[u8; 32]) -> String {
    hex(&sha256(&[b"pclink-id", key.as_slice()])[..8])
}

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut k = [0u8; N];
    rand::fill(&mut k);
    k
}

// ------------------------------------------------------------------ messages

/// First line of every stream: which PC, which operation, and its parameters.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Head {
    /// Target PC name; empty = the PC that answers the code.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub to: String,
    pub op: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cmd: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub shell: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share: Option<usize>,
    #[serde(skip_serializing_if = "zero")]
    pub id: u64,
    pub cols: u16,
    pub rows: u16,
}
fn zero(v: &u64) -> bool {
    *v == 0
}

/// Frame tags used after the head line by `exec` and `pty`.
pub const T_OUT: u8 = 1;
pub const T_ERR: u8 = 2;
pub const T_EXIT: u8 = 3;
pub const T_IN: u8 = 4;
pub const T_EOF: u8 = 5;
pub const T_SIZE: u8 = 6;
pub const T_META: u8 = 7;
pub const T_FAIL: u8 = 8;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Share {
    pub name: String,
    pub path: String,
    /// Room left for others, and what the drive shows as its size.
    pub free: u64,
    pub total: u64,
    /// Most others may add, in bytes (0 = no limit), and what they added.
    pub limit: u64,
    pub used: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Term {
    pub id: u64,
    pub title: String,
    pub viewers: usize,
    pub age: u64,
    /// Already open on that PC, not started by PC-Link.
    pub foreign: bool,
}

/// Terminals are shown as "3", or "w4242" for a window that was already open there.
pub fn term_name(id: u64) -> String {
    if id >= crate::console::BASE { format!("w{}", id - crate::console::BASE) } else { id.to_string() }
}
pub fn term_id(s: &str) -> Option<u64> {
    match s.strip_prefix('w') {
        Some(n) => n.parse::<u64>().ok().map(|n| n + crate::console::BASE),
        None => s.parse().ok(),
    }
}

/// One PC reachable through a code, as reported by `info`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pc {
    pub name: String,
    pub os: String,
    pub version: String,
    pub cpu: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub shares: Vec<Share>,
    pub terminal: bool,
    pub terms: Vec<Term>,
    /// Lasting address of the PC that answers the code; clients save it in place of an older one.
    pub base: String,
    /// This code may also change PC-Link's settings there.
    pub admin: bool,
    /// Name of the access used, when it is not the main code.
    pub access: String,
}

impl Pc {
    pub fn roles(&self) -> &'static str {
        match (self.shares.is_empty(), self.terminal) {
            (false, true) => "fichiers + terminal",
            (false, false) => "fichiers",
            _ => "terminal",
        }
    }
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

pub fn human_time(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..86400 => format!("{} h {:02}", s / 3600, s % 3600 / 60),
        _ => format!("{} j {} h", s / 86400, s % 86400 / 3600),
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn host_name() -> String {
    static H: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    H.get_or_init(|| {
        std::env::var("PCLINK_NAME").ok().or_else(sysinfo::System::host_name).unwrap_or_else(|| "PC".into()).split_whitespace().collect::<Vec<_>>().join("-")
    })
    .clone()
}

// ------------------------------------------------------------------ local state

/// `~/.pclink` (or `PCLINK_HOME`): keys, saved PCs, logs.
pub fn state_dir() -> PathBuf {
    let d = match std::env::var_os("PCLINK_HOME") {
        Some(h) => PathBuf::from(h),
        None => PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default()).join(".pclink"),
    };
    let _ = std::fs::create_dir_all(&d);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
    }
    d
}

/// Write a file holding secrets: owner-only on Unix, inside the user profile on Windows.
/// Written aside then renamed, so a reader never sees half a file.
pub fn write_private(path: &Path, data: impl AsRef<[u8]>) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    std::io::Write::write_all(&mut o.open(&tmp)?, data.as_ref())?;
    std::fs::rename(&tmp, path)
}

pub fn load_json<T: serde::de::DeserializeOwned>(name: &str) -> Option<T> {
    serde_json::from_slice(&std::fs::read(state_dir().join(name)).ok()?).ok()
}
pub fn save_json<T: Serialize>(name: &str, v: &T) {
    let _ = write_private(&state_dir().join(name), serde_json::to_vec_pretty(v).unwrap_or_default());
}

/// Append one line to `logs/<who>.log` (one previous file is kept past 1 MB).
pub fn log(who: &str, lvl: &str, msg: &str) {
    static L: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _g = L.lock();
    let dir = state_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join(format!("{who}.log"));
    if std::fs::metadata(&p).map(|m| m.len() > 1 << 20).unwrap_or(false) {
        let _ = std::fs::rename(&p, dir.join(format!("{who}.old.log")));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let msg = msg.replace(['\r', '\n'], " ");
        let _ = std::io::Write::write_all(&mut f, format!("{} {lvl:<5} {msg}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S")).as_bytes());
    }
}

/// Last `n` lines of the logs, oldest first, each tagged with its source.
pub fn read_logs(n: usize) -> Vec<(String, String)> {
    let mut all = vec![];
    for who in ["serveur", "client"] {
        if let Ok(b) = std::fs::read(state_dir().join("logs").join(format!("{who}.log"))) {
            let tail = &b[b.len().saturating_sub(64 * 1024)..];
            all.extend(String::from_utf8_lossy(tail).lines().filter(|l| l.len() > 20).map(|l| (who.to_string(), l.to_string())));
        }
    }
    all.sort_by(|a, b| a.1.get(..19).cmp(&b.1.get(..19)));
    all.split_off(all.len().saturating_sub(n))
}

// ------------------------------------------------------------------ network helpers

/// Blocking HTTPS GET (updates, cloudflared, DNS). TLS and root certificates are built in,
/// so it also works on systems with outdated ones.
pub fn http_get(url: &str, accept: &str, timeout: u64, max: u64) -> Result<Vec<u8>> {
    let a: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(timeout))).build().into();
    Ok(a.get(url).header("accept", accept).header("user-agent", "pclink").call()?.body_mut().with_config().limit(max).read_to_vec()?)
}

/// Ask Cloudflare's resolver directly (a brand-new tunnel name is often unknown to the local one).
pub async fn doh(host: &str) -> Option<IpAddr> {
    let url = format!("https://1.1.1.1/dns-query?name={host}&type=A");
    let b = tokio::task::spawn_blocking(move || http_get(&url, "application/dns-json", 5, 65536)).await.ok()?.ok()?;
    let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
    v.get("Answer")?.as_array()?.iter().find_map(|a| a.get("data")?.as_str()?.parse().ok())
}

/// System resolver and DNS-over-HTTPS at the same time: first answer wins.
pub async fn resolve(host: &str, port: u16) -> Option<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some((ip, port).into());
    }
    let sys = async { tokio::net::lookup_host((host, port)).await.ok()?.find(|a| a.is_ipv4()) };
    let doh = async { doh(host).await.map(|ip| SocketAddr::from((ip, port))) };
    tokio::pin!(sys, doh);
    tokio::select! {
        a = &mut sys => if a.is_some() { a } else { doh.await },
        a = &mut doh => if a.is_some() { a } else { sys.await },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn code_roundtrip() {
        let l = Link { base: "https://abc-def.trycloudflare.com".into(), key: random() };
        let d = Link::decode(&format!("  {}\n", l.encode())).unwrap();
        assert_eq!(d, l);
        assert!(Link::decode("pcl1_abc").unwrap_err().to_string().contains("ancienne version"));
        assert!(Link::decode("pcl2_abc").is_err());
    }
}
