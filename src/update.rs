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

/// Same, but asks GitHub at most every six hours; silent when offline. Blocking.
pub fn check_quietly() -> Option<Release> {
    match load_json::<Release>("update.json").filter(|r| now().saturating_sub(r.checked) < 6 * 3600) {
        Some(r) => Some(r).filter(|r| newer(&r.version, VERSION) && !r.url.is_empty()),
        None => match check() {
            Ok(r) => r,
            Err(_) => {
                save_json("update.json", &Release { checked: now(), ..Default::default() });
                None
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
    crate::manage::replace_exe(&tmp, &me)?;
    if crate::manage::installed() && me != crate::manage::installed_exe() {
        crate::manage::replace_exe(&tmp, &crate::manage::installed_exe())?;
    }
    // The copy used by the automatic start, when PC-Link is not installed.
    let boot = state_dir().join("bin").join("pclink.exe");
    if boot.is_file() && boot != me {
        let _ = crate::manage::replace_exe(&tmp, &boot);
    }
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(state_dir().join("update.json"));
    Ok(format!("version {} installée. Relance PC-Link pour l'utiliser", r.version))
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions() {
        assert!(super::newer("v0.10.0", "0.9.9"));
        assert!(!super::newer("0.2.0", "0.2.0"));
    }
}
