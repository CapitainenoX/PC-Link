//! Cloudflare quick tunnel: runs `cloudflared` in front of our local port and keeps it alive.
//! Downloads cloudflared once if missing (an older, still compatible build on Windows 7 and 8).

use crate::common::{self, sha256};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Last release built with Go 1.20, the last Go version that runs on Windows 7 / 8.
const LEGACY: &str = "2023.10.0";

fn exe_name() -> &'static str {
    if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" }
}

/// True on Windows older than 10, where current cloudflared builds do not start.
fn old_windows() -> bool {
    static O: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *O.get_or_init(|| {
        cfg!(windows) && (std::env::var("PCLINK_OLD_WINDOWS").is_ok() || sysinfo::System::kernel_version().and_then(|b| b.parse::<u32>().ok()).is_some_and(|b| b < 10240))
    })
}

fn find() -> Option<PathBuf> {
    let bin = common::state_dir().join("bin");
    if old_windows() {
        return Some(bin.join("cloudflared-win7.exe")).filter(|p| p.is_file());
    }
    let mut c = vec![bin.join(exe_name())];
    if let Some(d) = std::env::current_exe().ok().and_then(|m| m.parent().map(|d| d.to_path_buf())) {
        c.push(d.join(exe_name()));
    }
    c.push(r"C:\Program Files (x86)\cloudflared\cloudflared.exe".into());
    c.push(r"C:\Program Files\cloudflared\cloudflared.exe".into());
    crate::server::which(exe_name()).or_else(|| c.into_iter().find(|p| p.is_file()))
}

/// Official release from github.com/cloudflare/cloudflared, checked against the digest GitHub publishes.
fn download() -> Result<PathBuf> {
    let asset = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "cloudflared-windows-amd64.exe",
        ("windows", "x86") => "cloudflared-windows-386.exe",
        ("linux", "x86_64") => "cloudflared-linux-amd64",
        ("linux", "aarch64") => "cloudflared-linux-arm64",
        (os, arch) => bail!("installe cloudflared pour {os}/{arch}"),
    };
    let which = if old_windows() { format!("tags/{LEGACY}") } else { "latest".into() };
    let meta = common::http_get(&format!("https://api.github.com/repos/cloudflare/cloudflared/releases/{which}"), "application/vnd.github+json", 20, 4 << 20)?;
    let meta: serde_json::Value = serde_json::from_slice(&meta)?;
    let a = meta["assets"].as_array().and_then(|v| v.iter().find(|a| a["name"] == asset)).context("version de cloudflared introuvable")?;
    let b = common::http_get(a["browser_download_url"].as_str().context("adresse absente")?, "application/octet-stream", 600, 200 << 20)?;
    if a["size"].as_u64().is_some_and(|s| s != b.len() as u64) || a["digest"].as_str().is_some_and(|d| d != format!("sha256:{}", common::hex(&sha256(&[&b])))) {
        bail!("fichier cloudflared incomplet ou modifié");
    }
    let dir = common::state_dir().join("bin");
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(if old_windows() { "cloudflared-win7.exe" } else { exe_name() });
    let tmp = dest.with_extension("part");
    std::fs::write(&tmp, &b)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, &dest)?;
    Ok(dest)
}

/// A running tunnel. It outlives the server on purpose: a new address takes Cloudflare minutes to
/// activate, so restarting the share must keep the one that already works.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Live {
    pid: u32,
    port: u16,
    url: String,
}

impl Live {
    fn load() -> Option<Live> {
        common::load_json::<Live>("tunnel.json").filter(|l| running(l.pid))
    }
}

fn running(pid: u32) -> bool {
    let mut s = sysinfo::System::new();
    let p = sysinfo::Pid::from_u32(pid);
    s.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[p]), true);
    s.process(p).is_some_and(|p| p.name().to_string_lossy().to_lowercase().starts_with("cloudflared"))
}

/// Local port our kept tunnel points to, if there is one.
pub fn kept_port() -> Option<u16> {
    Live::load().map(|l| l.port)
}

/// Close our tunnel for good (sharing stopped by the user).
pub fn stop() {
    if let Some(l) = Live::load() {
        let mut s = sysinfo::System::new();
        let p = sysinfo::Pid::from_u32(l.pid);
        s.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[p]), true);
        if let Some(p) = s.process(p) {
            p.kill();
        }
    }
    let _ = std::fs::remove_file(common::state_dir().join("tunnel.json"));
}

/// Keep a tunnel open for ever. `state(address once known, message)` reports every change.
pub async fn run(port: u16, state: impl Fn(Option<String>, String)) {
    let mut wait = 2;
    loop {
        let t = Instant::now();
        if let Err(e) = once(port, &state).await {
            state(None, format!("tunnel : {e:#}"));
        }
        if t.elapsed() > Duration::from_secs(300) {
            wait = 2;
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (wait * 2).min(60);
    }
}

async fn once(port: u16, state: &impl Fn(Option<String>, String)) -> Result<()> {
    let live = match Live::load().filter(|l| l.port == port && !l.url.is_empty()) {
        Some(l) => l,
        None => {
            stop();
            open(port, state).await?
        }
    };
    // The code is final from here: give it at once. The local network needs nothing more, and other
    // PCs keep trying until Cloudflare has activated the address.
    let url = Some(live.url.clone());
    let mut online = false;
    let mut said = false;
    let mut misses = 0;
    loop {
        if !running(live.pid) {
            bail!("cloudflared s'est arrêté");
        }
        let ok = crate::transport::dial_ws(&live.url).await.is_ok();
        if ok && !online {
            state(url.clone(), "en ligne sur Internet".into());
        } else if !ok && !online && !said {
            said = true;
            state(url.clone(), "code prêt. Wi-Fi : tout de suite. Internet : Cloudflare active l'adresse (jusqu'à quelques minutes)".into());
        }
        online |= ok;
        misses = if ok { 0 } else { misses + 1 };
        // Worked, then nothing for five minutes while this PC reaches Cloudflare: the address is dead.
        if online && misses >= 10 && common::resolve("trycloudflare.com", 443).await.is_some() {
            stop();
            bail!("l'adresse ne répond plus, j'en ouvre une autre");
        }
        tokio::time::sleep(Duration::from_secs(if online { 30 } else { 2 })).await;
    }
}

async fn open(port: u16, state: &impl Fn(Option<String>, String)) -> Result<Live> {
    let exe = match find() {
        Some(p) => p,
        None => {
            state(None, "téléchargement de cloudflared (une seule fois)".into());
            tokio::task::spawn_blocking(download).await?.context("téléchargement de cloudflared")?
        }
    };
    state(None, "ouverture du tunnel Cloudflare".into());
    let log = common::state_dir().join("logs").join("cloudflared.log");
    let _ = std::fs::create_dir_all(log.parent().unwrap());
    let _ = std::fs::remove_file(&log);
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["tunnel", "--no-autoupdate", "--logfile"]).arg(&log).args(["--url", &format!("http://127.0.0.1:{port}")]);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_0200); // no window, not stopped by our Ctrl+C
    }
    // Killed on every way out of this function until the tunnel is recorded as usable.
    struct Guard(std::process::Child, bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.1 {
                let _ = self.0.kill();
                let _ = std::fs::remove_file(common::state_dir().join("tunnel.json"));
            }
        }
    }
    let mut child = Guard(cmd.spawn().context("lancement de cloudflared")?, false);
    // Recorded at once, so that it can be stopped even if PC-Link is killed while it opens.
    let mut l = Live { pid: child.0.id(), port, url: String::new() };
    common::write_private(&common::state_dir().join("tunnel.json"), serde_json::to_vec(&l)?)?;
    let t = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let text = std::fs::read(&log).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
        let url = text.lines().find_map(extract_url);
        if let Some(url) = url.filter(|_| text.contains("Registered tunnel connection")) {
            l.url = url;
            common::write_private(&common::state_dir().join("tunnel.json"), serde_json::to_vec(&l)?)?;
            child.1 = true;
            return Ok(l);
        }
        let gone = child.0.try_wait()?.is_some();
        if gone || t.elapsed() > Duration::from_secs(90) {
            let why: String = text.lines().rev().find(|l| l.contains("\"error\"")).unwrap_or("").chars().take(300).collect();
            bail!("Cloudflare n'a pas ouvert le tunnel {why}");
        }
    }
}

fn extract_url(line: &str) -> Option<String> {
    let i = line.find("https://")?;
    let rest = &line[i..];
    let end = rest.find(|c: char| c.is_whitespace() || c == '|' || c == '"' || c == '\\').unwrap_or(rest.len());
    let u = &rest[..end];
    (u.ends_with(".trycloudflare.com") && !u.starts_with("https://api.")).then(|| u.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn url() {
        let l = "2026-12-21T10:00:00Z INF |  https://foo-bar-baz.trycloudflare.com                                  |";
        assert_eq!(super::extract_url(l).unwrap(), "https://foo-bar-baz.trycloudflare.com");
        assert!(super::extract_url("INF https://api.trycloudflare.com/x").is_none());
    }
}
