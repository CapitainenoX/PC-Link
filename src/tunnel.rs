//! Cloudflare quick tunnel: runs `cloudflared` in front of our local port and keeps it alive.
//! Downloads cloudflared once if missing (an older, still compatible build on Windows 7 and 8).

use crate::common::{self, sha256};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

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

/// Keep a tunnel open for ever. `state(address once usable, message)` reports every change.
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
    let exe = match find() {
        Some(p) => p,
        None => {
            state(None, "téléchargement de cloudflared (une seule fois)".into());
            tokio::task::spawn_blocking(download).await?.context("téléchargement de cloudflared")?
        }
    };
    state(None, "ouverture du tunnel Cloudflare".into());
    let mut cmd = Command::new(exe);
    cmd.args(["tunnel", "--no-autoupdate", "--url", &format!("http://127.0.0.1:{port}")])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().context("lancement de cloudflared")?;
    #[cfg(windows)]
    kill_with_parent(&child);
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let (mut url, mut linked, mut last_err) = (None, false, String::new());
    let mut online = false;
    let mut tick = tokio::time::interval(Duration::from_millis(1000));
    loop {
        tokio::select! {
            l = lines.next_line() => {
                let Ok(Some(l)) = l else { break };
                if url.is_none() { url = extract_url(&l); }
                if l.contains(" ERR ") { last_err = l.split(" ERR ").nth(1).unwrap_or("").chars().take(160).collect(); }
                if l.contains("Registered tunnel connection") && !linked {
                    linked = true;
                    if url.is_some() { state(None, "l'adresse se propage (quelques secondes à 1 min)".into()); }
                }
            }
            // The name must exist in DNS before the code is worth giving.
            _ = tick.tick(), if linked && !online && url.is_some() => {
                let u = url.clone().unwrap();
                if common::doh(u.trim_start_matches("https://")).await.is_some() {
                    online = true;
                    state(Some(u), "en ligne sur Internet".into());
                }
            }
        }
    }
    let _ = child.kill().await;
    bail!("cloudflared s'est arrêté{}", if last_err.is_empty() { String::new() } else { format!(" ({last_err})") })
}

/// Put cloudflared in a kill-on-close job: it dies with us even if we are killed hard.
#[cfg(windows)]
fn kill_with_parent(child: &Child) {
    use windows_sys::Win32::System::JobObjects::*;
    let Some(h) = child.raw_handle() else { return };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as _, std::mem::size_of_val(&info) as u32);
        AssignProcessToJobObject(job, h as _);
        // The job handle is intentionally leaked: closing it (at our exit) kills cloudflared.
    }
}

fn extract_url(line: &str) -> Option<String> {
    let i = line.find("https://")?;
    let rest = &line[i..];
    let end = rest.find(|c: char| c.is_whitespace() || c == '|').unwrap_or(rest.len());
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
