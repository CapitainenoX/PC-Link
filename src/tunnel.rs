//! Cloudflare quick tunnel: runs `cloudflared` against our localhost port and
//! reports the public https URL. Downloads cloudflared once if it is missing.

use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq)]
pub enum TunnelState {
    Starting(String),
    Online(String),
    Failed(String),
}

fn exe_name() -> &'static str {
    if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" }
}

/// PATH, then next to our own binary, then the default Windows install dir, then ~/.pclink/bin.
pub fn find_cloudflared() -> Option<PathBuf> {
    if let Some(p) = crate::server::which(exe_name()) {
        return Some(p);
    }
    let mut cands = vec![crate::common::state_dir().join("bin").join(exe_name())];
    if let Ok(me) = std::env::current_exe() {
        if let Some(d) = me.parent() {
            cands.insert(0, d.join(exe_name()));
        }
    }
    if cfg!(windows) {
        cands.push(PathBuf::from(r"C:\Program Files (x86)\cloudflared\cloudflared.exe"));
        cands.push(PathBuf::from(r"C:\Program Files\cloudflared\cloudflared.exe"));
    }
    cands.into_iter().find(|p| p.is_file())
}

/// Official release asset from github.com/cloudflare/cloudflared.
async fn download(state: &watch::Sender<TunnelState>) -> Result<PathBuf> {
    let asset = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "cloudflared-windows-amd64.exe",
        ("windows", "x86") => "cloudflared-windows-386.exe",
        ("linux", "x86_64") => "cloudflared-linux-amd64",
        ("linux", "aarch64") => "cloudflared-linux-arm64",
        ("linux", "arm") => "cloudflared-linux-arm",
        (os, arch) => bail!("cloudflared introuvable : installe-le pour {os}/{arch} (brew install cloudflared, etc.)"),
    };
    let _ = state.send(TunnelState::Starting("téléchargement de cloudflared…".into()));
    let url = format!("https://github.com/cloudflare/cloudflared/releases/latest/download/{asset}");
    let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::limited(10)).build()?;
    let bytes = client.get(&url).send().await?.error_for_status()?.bytes().await?;
    let dir = crate::common::state_dir().join("bin");
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(exe_name());
    std::fs::write(&dest, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(dest)
}

/// Start the tunnel; the returned child must be kept alive (killed on drop).
pub async fn start(port: u16, state: watch::Sender<TunnelState>) -> Result<Child> {
    let exe = match find_cloudflared() {
        Some(p) => p,
        None => download(&state).await.context("téléchargement de cloudflared")?,
    };
    let _ = state.send(TunnelState::Starting("ouverture du tunnel Cloudflare…".into()));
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
    let stderr = child.stderr.take().unwrap();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut url: Option<String> = None;
        let mut dns_check = false;
        while let Ok(Some(l)) = lines.next_line().await {
            if url.is_none() {
                if let Some(u) = extract_url(&l) {
                    let _ = state.send(TunnelState::Starting(format!("connexion au réseau Cloudflare… {u}")));
                    url = Some(u);
                }
            }
            if let Some(u) = &url {
                if l.contains("Registered tunnel connection") && !dns_check {
                    // Only announce the code once the public name actually resolves.
                    dns_check = true;
                    let _ = state.send(TunnelState::Starting("propagation DNS du tunnel (≈ 1 min)…".into()));
                    let (st2, u2) = (state.clone(), u.clone());
                    tokio::spawn(async move {
                        let host = u2.trim_start_matches("https://").to_string();
                        for _ in 0..90 {
                            if crate::common::doh_resolve(&host).await.is_some() {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                        let _ = st2.send(TunnelState::Online(u2));
                    });
                }
            }
            if l.contains("ERR") && url.is_none() && l.contains("failed to request quick Tunnel") {
                let _ = state.send(TunnelState::Failed("Cloudflare a refusé le tunnel rapide (réessaie dans un instant)".into()));
            }
        }
        let _ = state.send(TunnelState::Failed("cloudflared s'est arrêté".into()));
    });
    Ok(child)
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
