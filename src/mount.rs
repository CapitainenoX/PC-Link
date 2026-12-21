//! Mounting the proxy as a drive letter (Windows WebDAV redirector, no driver install).

use anyhow::{Result, bail};
use std::process::Command;

#[cfg(windows)]
fn quiet(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000)
}
#[cfg(not(windows))]
fn quiet(cmd: &mut Command) -> &mut Command {
    cmd
}

/// Start the WebClient service without admin rights through its ETW service trigger
/// (the same mechanism Explorer uses).
#[cfg(windows)]
pub fn ensure_webclient() -> Result<()> {
    if webclient_running() {
        return Ok(());
    }
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Etw::*;
        let guid = windows_sys::core::GUID::from_u128(0x22b6d684_fa63_4578_87c9_effcbe6643c7);
        let mut h: i64 = 0;
        if EventRegister(&guid, None, std::ptr::null_mut(), &mut h) == 0 {
            let desc: EVENT_DESCRIPTOR = std::mem::zeroed();
            EventWrite(h, &desc, 0, std::ptr::null_mut());
            EventUnregister(h);
        }
    }
    for _ in 0..40 {
        if webclient_running() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    bail!("le service Windows « WebClient » ne démarre pas (lance `pclink setup` une fois en admin)")
}

#[cfg(windows)]
fn webclient_running() -> bool {
    quiet(Command::new("sc.exe").args(["query", "WebClient"]))
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("RUNNING"))
        .unwrap_or(false)
}

#[cfg(windows)]
pub fn free_letter(pref: Option<&str>) -> Result<char> {
    let used = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    let free = |c: char| used & (1 << (c as u8 - b'A')) == 0;
    if let Some(p) = pref.and_then(|p| p.chars().next()).map(|c| c.to_ascii_uppercase()) {
        if p.is_ascii_uppercase() && free(p) {
            return Ok(p);
        }
        bail!("le lecteur {p}: est déjà pris");
    }
    ('D'..='Z').rev().find(|&c| free(c)).ok_or_else(|| anyhow::anyhow!("aucune lettre de lecteur libre"))
}

#[cfg(windows)]
pub fn mount(letter: char, unc: &str, label: &str) -> Result<()> {
    ensure_webclient()?;
    // Explorer label for this network location (cosmetic, best effort).
    let key = format!(r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\{}", unc.replace('\\', "#"));
    let _ = quiet(Command::new("reg").args(["add", &key, "/v", "_LabelFromReg", "/t", "REG_SZ", "/d", label, "/f"])).output();
    let mut last = String::new();
    for _ in 0..3 {
        let o = quiet(Command::new("net").args(["use", &format!("{letter}:"), unc, "/persistent:no"])).output()?;
        if o.status.success() {
            return Ok(());
        }
        last = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        std::thread::sleep(std::time::Duration::from_millis(700));
    }
    bail!("montage impossible : {}", last.trim())
}

#[cfg(windows)]
pub fn unmount(letter: char) {
    let _ = quiet(Command::new("net").args(["use", &format!("{letter}:"), "/delete", "/y"])).output();
}

#[cfg(windows)]
pub fn open_explorer(letter: char) {
    let _ = Command::new("explorer.exe").arg(format!("{letter}:\\")).spawn();
}

/// One-time tuning (needs admin): lift the 50 MB file / 1 MB listing limits, auto-start WebClient.
#[cfg(windows)]
pub fn setup() -> Result<()> {
    let script = r#"
$p='HKLM:\SYSTEM\CurrentControlSet\Services\WebClient\Parameters'
Set-ItemProperty $p FileSizeLimitInBytes 0xFFFFFFFF -Type DWord
Set-ItemProperty $p FileAttributesLimitInBytes 50000000 -Type DWord
Set-ItemProperty $p SendReceiveTimeoutInSec 600 -Type DWord
Set-Service WebClient -StartupType Automatic
Restart-Service WebClient -Force
Write-Host 'PC-Link: WebClient configure.'
Start-Sleep 2
"#;
    let tmp = std::env::temp_dir().join("pclink-setup.ps1");
    std::fs::write(&tmp, script)?;
    let arg = format!("-NoProfile -ExecutionPolicy Bypass -File \"{}\"", tmp.display());
    let st = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &format!("Start-Process powershell.exe -Verb RunAs -Wait -ArgumentList '{arg}'")])
        .status()?;
    if !st.success() {
        bail!("élévation refusée");
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn free_letter(_: Option<&str>) -> Result<char> {
    bail!("montage automatique disponible sur Windows ; ici, monte l'URL WebDAV affichée (davfs2 / Finder)")
}
#[cfg(not(windows))]
pub fn mount(_: char, _: &str, _: &str) -> Result<()> {
    bail!("non supporté")
}
#[cfg(not(windows))]
pub fn unmount(_: char) {}
#[cfg(not(windows))]
pub fn open_explorer(_: char) {}
#[cfg(not(windows))]
pub fn setup() -> Result<()> {
    Ok(())
}
