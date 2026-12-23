//! Updates from GitHub releases: checked in the background, installed only when asked.

use crate::common::*;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Where releases are published ("owner/name"); a build can override it with `PCLINK_REPO`.
pub const REPO: &str = match option_env!("PCLINK_REPO") {
    Some(r) => r,
    None => "CapitainenoX/PC-Link",
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Release {
    pub version: String,
    url: String,
    sha256: String,
    checked: u64,
}

/// The new program is on disk: this window is only waiting to be opened again.
pub static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Latest published version, as far as we know.
pub fn latest() -> Option<String> {
    load_json::<Release>("update.json").map(|r| r.version).filter(|v| !v.is_empty())
}

/// Is a PC on `v` behind? Compared with what is published: that is what it would download.
pub fn behind(v: &str, latest: Option<&str>) -> bool {
    !v.is_empty() && newer(latest.unwrap_or(VERSION), v)
}

pub fn newer(a: &str, b: &str) -> bool {
    let v = |s: &str| s.trim_start_matches('v').split('.').map(|x| x.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    v(a) > v(b)
}

/// Latest release if it is newer than this program. Blocking.
pub fn check() -> Result<Option<Release>> {
    let url = std::env::var("PCLINK_UPDATE_URL").unwrap_or_else(|_| format!("https://api.github.com/repos/{REPO}/releases/latest"));
    let b = http_get(&url, "application/vnd.github+json", 10, 4 << 20).map_err(|e| {
        let m = format!("{e:#}");
        if m.contains("404") { anyhow::anyhow!("aucune version publiée pour l'instant") } else { e }
    })?;
    let v: serde_json::Value = serde_json::from_slice(&b)?;
    let want = if cfg!(windows) { "pclink.exe".to_string() } else { format!("pclink-{}-{}", std::env::consts::OS, std::env::consts::ARCH) };
    let mut r = Release { version: v["tag_name"].as_str().context("réponse inattendue")?.trim_start_matches('v').into(), checked: now(), ..Default::default() };
    if let Some(a) = v["assets"].as_array().and_then(|a| a.iter().find(|a| a["name"] == want.as_str())) {
        r.url = a["browser_download_url"].as_str().unwrap_or("").into();
        r.sha256 = a["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).unwrap_or("").into();
    }
    save_json("update.json", &r);
    Ok(Some(r).filter(|r| newer(&r.version, VERSION) && !r.url.is_empty()))
}

/// Same, but asks GitHub at most once an hour; silent when offline. Blocking.
pub fn check_quietly() -> Option<Release> {
    match load_json::<Release>("update.json").filter(|r| now().saturating_sub(r.checked) < 3600) {
        Some(r) => Some(r).filter(|r| newer(&r.version, VERSION) && !r.url.is_empty()),
        None => match check() {
            Ok(r) => r,
            Err(_) => {
                // Offline: what we knew is still true. Ask again later.
                let r = Release { checked: now(), ..load_json("update.json").unwrap_or_default() };
                save_json("update.json", &r);
                Some(r).filter(|r| newer(&r.version, VERSION) && !r.url.is_empty())
            }
        },
    }
}

/// Download, verify the published SHA-256, swap the exe. Running servers keep the old version until restarted.
pub fn apply(r: &Release) -> Result<String> {
    if r.sha256.is_empty() {
        bail!("cette version n'a pas d'empreinte SHA-256 : je refuse de l'installer");
    }
    let b = http_get(&r.url, "application/octet-stream", 600, 200 << 20)?;
    if hex(&sha256(&[&b])) != r.sha256 {
        bail!("le fichier téléchargé ne correspond pas à son empreinte : rien n'a été changé");
    }
    let tmp = state_dir().join("update.part");
    std::fs::write(&tmp, &b)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    let me = std::env::current_exe()?;
    let copies = crate::manage::allowed_copies(); // before the swap: they are found by comparing
    crate::manage::replace_exe(&tmp, &me)?;
    if crate::manage::installed() && !crate::manage::same_path(&me, &crate::manage::installed_exe()) {
        crate::manage::replace_exe(&tmp, &crate::manage::installed_exe())?;
    }
    // The copy used by the automatic start, when PC-Link is not installed.
    let boot = state_dir().join("bin").join("pclink.exe");
    if boot.is_file() && !crate::manage::same_path(&boot, &me) {
        let _ = crate::manage::replace_exe(&tmp, &boot);
    }
    for c in copies.into_iter().filter(|c| !crate::manage::same_path(c, &boot) && !crate::manage::same_path(c, &crate::manage::installed_exe())) {
        let _ = crate::manage::replace_exe(&tmp, &c);
    }
    let _ = std::fs::remove_file(&tmp);
    DONE.store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(format!("version {} installée. Relance PC-Link pour l'utiliser", r.version))
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_pc_that_is_behind_is_offered_an_update() {
        assert!(super::behind("0.3.0", Some("0.4.2")));
        assert!(!super::behind("0.4.2", Some("0.4.2")));
        // Not published yet: there is nothing to download.
        assert!(!super::behind("0.4.2", Some("0.4.1")));
        assert!(!super::behind("", Some("0.4.2")));
    }
    #[test]
    fn versions() {
        assert!(super::newer("v0.10.0", "0.9.9"));
        assert!(!super::newer("0.2.0", "0.2.0"));
    }
}
