//! Drive letters: Windows' built-in WebDAV client pointed at our local proxy (no driver to install).

use anyhow::{Result, bail};
use std::process::Command;

#[cfg(windows)]
fn quiet(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000)
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Start the WebClient service without admin rights through its ETW trigger (what Explorer does).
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
    for _ in 0..200 {
        if webclient_running() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    bail!("le service Windows « WebClient » ne démarre pas (lance « pclink setup » une fois)")
}

#[cfg(windows)]
fn webclient_running() -> bool {
    use windows_sys::Win32::System::Services::*;
    unsafe {
        let m = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if m.is_null() {
            return false;
        }
        let s = OpenServiceW(m, wide("WebClient").as_ptr(), SERVICE_QUERY_STATUS);
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        let ok = !s.is_null() && QueryServiceStatus(s, &mut st) != 0 && st.dwCurrentState == SERVICE_RUNNING;
        if !s.is_null() {
            CloseServiceHandle(s);
        }
        CloseServiceHandle(m);
        ok
    }
}

/// `pref` if it is free, else the first free letter from Z down.
#[cfg(windows)]
pub fn free_letter(pref: Option<char>) -> Result<char> {
    let used = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    let free = |c: &char| c.is_ascii_uppercase() && used & (1 << (*c as u8 - b'A')) == 0;
    pref.filter(|c| free(c)).or_else(|| ('D'..='Z').rev().find(|c| free(c))).ok_or_else(|| anyhow::anyhow!("aucune lettre de lecteur libre"))
}

#[cfg(windows)]
pub fn mount(letter: char, unc: &str, label: &str) -> Result<()> {
    use windows_sys::Win32::NetworkManagement::WNet::*;
    ensure_webclient()?;
    // Name shown in Explorer (cosmetic, best effort).
    let key = format!(r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\{}", unc.replace('\\', "#"));
    let _ = quiet(Command::new("reg").args(["add", &key, "/v", "_LabelFromReg", "/t", "REG_SZ", "/d", label, "/f"])).output();
    let (mut l, mut u) = (wide(&format!("{letter}:")), wide(unc));
    let mut r = 0;
    for _ in 0..3 {
        r = unsafe {
            let mut n: NETRESOURCEW = std::mem::zeroed();
            n.dwType = RESOURCETYPE_DISK;
            n.lpLocalName = l.as_mut_ptr();
            n.lpRemoteName = u.as_mut_ptr();
            WNetAddConnection2W(&n, std::ptr::null(), std::ptr::null(), CONNECT_TEMPORARY)
        };
        if r == 0 {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    bail!("lecteur {letter}: impossible ({})", std::io::Error::from_raw_os_error(r as i32))
}

#[cfg(windows)]
pub fn unmount(letter: char) {
    unsafe { windows_sys::Win32::NetworkManagement::WNet::WNetCancelConnection2W(wide(&format!("{letter}:")).as_ptr(), 0, 1) };
}

/// Remove drives left behind by a PC-Link that was killed (their local port no longer answers).
#[cfg(windows)]
pub fn clean_stale() {
    use windows_sys::Win32::NetworkManagement::WNet::*;
    for c in 'D'..='Z' {
        let mut b = [0u16; 512];
        let mut n = b.len() as u32;
        if unsafe { WNetGetConnectionW(wide(&format!("{c}:")).as_ptr(), b.as_mut_ptr(), &mut n) } != 0 {
            continue;
        }
        let p = String::from_utf16_lossy(&b[..b.iter().position(|x| *x == 0).unwrap_or(0)]);
        let Some((port, rest)) = p.strip_prefix(r"\\127.0.0.1@").and_then(|r| r.split_once('\\')) else { continue };
        let port: u16 = port.parse().unwrap_or(0);
        if rest.starts_with("pcl") || rest.starts_with(r"DavWWWRoot\pcl") {
            let a = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            if port == 0 || std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_millis(300)).is_err() {
                unmount(c);
            }
        }
    }
}

#[cfg(windows)]
pub fn open_explorer(letter: char) {
    let _ = Command::new("explorer.exe").arg(format!("{letter}:\\")).spawn();
}

/// One-time tuning (needs admin): lift the 50 MB file / 1 MB listing limits, start WebClient at
/// boot, and let other PCs of the local network find this one.
#[cfg(windows)]
pub fn setup() -> Result<()> {
    let exe = crate::manage::background_exe()?;
    elevated(
        &(r#"
$p='HKLM:\SYSTEM\CurrentControlSet\Services\WebClient\Parameters'
Set-ItemProperty $p FileSizeLimitInBytes 0xFFFFFFFF -Type DWord
Set-ItemProperty $p FileAttributesLimitInBytes 50000000 -Type DWord
Set-ItemProperty $p SendReceiveTimeoutInSec 600 -Type DWord
Set-Service WebClient -StartupType Automatic
Restart-Service WebClient -Force
"#.to_string() + FIREWALL),
        &exe,
    )
}

/// Any older answer about this file goes first: a refusal would win over the permission.
#[cfg(windows)]
const FIREWALL: &str = r#"
netsh advfirewall firewall delete rule name=all "program=$exe" | Out-Null
netsh advfirewall firewall add rule name=PC-Link dir=in action=allow "program=$exe" enable=yes | Out-Null
exit $LASTEXITCODE
"#;

#[cfg(windows)]
pub fn firewall(exe: &std::path::Path) -> Result<()> {
    elevated(FIREWALL, exe)
}
#[cfg(not(windows))]
pub fn firewall(_: &std::path::Path) -> Result<()> {
    Ok(())
}

/// Run a script as administrator, once Windows has asked. `$exe` in it is `exe`.
#[cfg(windows)]
fn elevated(script: &str, exe: &std::path::Path) -> Result<()> {
    // Handed over inline: a script file could be swapped by another program before it runs as admin.
    use base64::Engine;
    // The path is data in it, never code: PowerShell also accepts curly quotes as string ends.
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect::<Vec<u8>>());
    let script = format!("$exe=[Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{}'))\n{script}", b64(&exe.to_string_lossy()));
    let arg = format!("-NoProfile -EncodedCommand {}", b64(&script));
    let st = quiet(Command::new("powershell.exe").args(["-NoProfile", "-Command", &format!("try{{$p=Start-Process powershell.exe -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList '{arg}' -ErrorAction Stop;exit $p.ExitCode}}catch{{exit 1}}")])).status()?;
    if !st.success() {
        bail!("Windows n'a pas donné l'autorisation : rien n'a été changé");
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn free_letter(_: Option<char>) -> Result<char> {
    bail!("lecteurs automatiques : Windows seulement (terminal et commandes fonctionnent ici)")
}
#[cfg(not(windows))]
pub fn mount(_: char, _: &str, _: &str) -> Result<()> {
    bail!("Windows seulement")
}
#[cfg(not(windows))]
pub fn unmount(_: char) {}
#[cfg(not(windows))]
pub fn clean_stale() {}
#[cfg(not(windows))]
pub fn open_explorer(_: char) {}
#[cfg(not(windows))]
pub fn setup() -> Result<()> {
    let _ = Command::new("true");
    Ok(())
}
