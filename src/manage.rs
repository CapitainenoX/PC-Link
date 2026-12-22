//! Background processes, automatic start, installation on this PC.

use crate::common::*;
use crate::server::{self, Config, Running, Status};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Start another pclink without any window; it survives this one and its terminal.
pub fn spawn_background(args: &[&str]) -> Result<()> {
    let mut c = Command::new(std::env::current_exe()?);
    c.args(args).current_dir(state_dir()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    unsafe {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::{Foundation::*, System::Console::*};
        // Do not let it inherit our output pipe: whoever reads us (a script, an AI agent) would
        // wait for the background process to end.
        for h in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            SetHandleInformation(GetStdHandle(h), HANDLE_FLAG_INHERIT, 0);
        }
        c.creation_flags(0x0800_0000 | 0x0000_0200); // no window, own Ctrl+C group
    }
    c.spawn().context("lancement en arrière-plan")?;
    Ok(())
}

/// Start (or restart) sharing in the background with this configuration.
pub async fn start_server(mut cfg: Config) -> Result<Status> {
    // Accesses are managed by the server itself: never put back an older list.
    if let Some(c) = Config::load() {
        cfg.accesses = c.accesses;
    }
    server::Server::new(cfg.clone())?; // refuses bad folders before stopping anything
    halt("restart").await;
    if !matches!(cfg.route.as_str(), "cloudflare" | "internet") {
        crate::tunnel::stop();
    }
    cfg.active = true;
    cfg.save();
    spawn_background(&["serve"])?;
    for _ in 0..1500 {
        tokio::time::sleep(Duration::from_millis(30)).await; // an old PC may need a while
        if let Some(s) = server::status().await {
            return Ok(s);
        }
    }
    bail!("le partage ne démarre pas (voir pclink logs)")
}

/// Stop sharing for good, public address included.
pub async fn stop_server() -> bool {
    let was = halt("").await;
    crate::tunnel::stop();
    was
}

async fn halt(why: &str) -> bool {
    let Some(r) = load_json::<Running>("server.json") else { return false };
    if server::local(Head { op: "stop".into(), cmd: why.into(), ..Default::default() }).await.is_err() {
        let _ = std::fs::remove_file(state_dir().join("server.json"));
        return false;
    }
    for _ in 0..500 {
        if load_json::<Running>("server.json").is_none_or(|n| n.pid != r.pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    if let Some(mut c) = Config::load() {
        c.active = false;
        c.save();
    }
    true
}

/// After an update: the connections move to the new version. Sharing keeps running as it is,
/// because restarting it would close the terminals people are using.
pub async fn refresh_agent() {
    use crate::agent::{Req, call, ensure};
    if call(Req { op: "stop".into(), ..Default::default() }).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let _ = ensure().await;
    }
}

/// Code this PC will have once its sharing runs with this version (for a remote update).
pub fn next_code() -> Result<String> {
    let c = Config::load().context("aucun partage sur ce PC")?;
    Ok(match c.route.as_str() {
        "internet" => Link { base: crate::p2p::base(), key: server::load_key() }.encode(),
        _ => "pcl2_".to_string() + "inchange",
    })
}

/// Restart sharing with the program now on disk; the caller gets a second to finish its answer.
pub async fn restart() -> Result<()> {
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let c = Config::load().context("aucun partage sur ce PC")?;
    if let Err(e) = start_server(c).await {
        // This may be the only way into that PC: put the previous version back and start it.
        log("serveur", "WARN", &format!("la nouvelle version ne démarre pas ({e:#}), retour à la précédente"));
        let me = std::env::current_exe()?;
        let old = std::fs::read_dir(me.parent().context("dossier")?)?.flatten().map(|f| f.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("pclink.old"))).max();
        if let Some(old) = old {
            let tmp = state_dir().join("previous.exe");
            std::fs::copy(&old, &tmp)?;
            replace_exe(&tmp, &me)?;
            let _ = std::fs::remove_file(&tmp);
            spawn_background(&["serve"])?;
        }
        return Err(e);
    }
    refresh_agent().await;
    Ok(())
}

/// At logon: bring back what was running (sharing, connected PCs).
pub async fn up() -> Result<()> {
    if let Some(c) = Config::load().filter(|c| c.active) {
        if server::status().await.is_none() {
            start_server(c).await?;
        }
    }
    if crate::agent::saved().iter().any(|s| s.on) {
        crate::agent::ensure().await?;
    }
    Ok(())
}

/// Where "code in a text file" goes: the real Desktop, even when it was moved (OneDrive).
pub fn code_file() -> PathBuf {
    if let Some(d) = std::env::var_os("PCLINK_DESKTOP") {
        return PathBuf::from(d).join("Code PC-Link.txt");
    }
    #[cfg(windows)]
    if let Some(d) = reg::get(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders", "Desktop").map(PathBuf::from).filter(|d| d.is_dir()) {
        return d.join("Code PC-Link.txt");
    }
    let home = PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default());
    let d = home.join("Desktop");
    if d.is_dir() { d } else { home }.join("Code PC-Link.txt")
}

/// The code alone, so that "select all, copy" is enough.
pub fn write_code(code: &str) -> Result<String> {
    let p = code_file();
    write_private(&p, code).with_context(|| format!("{}", p.display()))?;
    Ok(format!("Code écrit dans « Code PC-Link.txt » ({})", p.parent().unwrap_or(&p).display()))
}

// ------------------------------------------------------------------ installation

/// `%LOCALAPPDATA%\Programs\PC-Link` — per user, no admin rights.
pub fn install_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PCLINK_INSTALL_DIR") {
        return d.into();
    }
    if cfg!(windows) { PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Programs").join("PC-Link") } else { PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/bin") }
}
pub fn installed_exe() -> PathBuf {
    install_dir().join(if cfg!(windows) { "pclink.exe" } else { "pclink" })
}
pub fn installed() -> bool {
    installed_exe().is_file()
}

/// Put `src` at `dst` even while `dst` is running (Windows allows renaming a running exe).
pub fn replace_exe(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    let dir = dst.parent().context("dossier")?;
    std::fs::create_dir_all(dir)?;
    let new = dst.with_extension("new");
    std::fs::copy(src, &new)?;
    if dst.exists() {
        std::fs::rename(dst, dst.with_extension(format!("old{}", now())))?;
    }
    std::fs::rename(&new, dst)?;
    for f in std::fs::read_dir(dir)?.flatten() {
        if f.file_name().to_string_lossy().starts_with("pclink.old") {
            let _ = std::fs::remove_file(f.path()); // fails while it still runs: next time
        }
    }
    Ok(())
}

pub fn install() -> Result<String> {
    let (me, exe) = (std::env::current_exe()?, installed_exe());
    if me != exe {
        replace_exe(&me, &exe)?;
    }
    #[cfg(windows)]
    {
        let dir = install_dir().to_string_lossy().to_string();
        let path = reg::get(&reg::env(), "Path").unwrap_or_default();
        if !path.split(';').any(|p| p.trim_end_matches('\\').eq_ignore_ascii_case(&dir)) {
            reg::set(&reg::env(), "Path", &if path.is_empty() { dir.clone() } else { format!("{};{dir}", path.trim_end_matches(';')) }, true)?;
            reg::broadcast();
        }
        let k = reg::uninstall();
        let q = format!("\"{}\"", exe.display());
        for (n, v) in [
            ("DisplayName", "PC-Link"),
            ("DisplayVersion", VERSION),
            ("Publisher", "CoreLabs"),
            ("InstallLocation", &dir),
            ("DisplayIcon", &exe.to_string_lossy()),
            ("UninstallString", &format!("{q} uninstall")),
        ] {
            reg::set(&k, n, v, false)?;
        }
        shortcut(&exe)?;
        if autostart() {
            set_autostart(true)?; // point it at the installed copy
        }
    }
    Ok(format!("installé dans {}. Ouvre un nouveau terminal et tape : pclink", install_dir().display()))
}

#[cfg(windows)]
fn start_menu() -> PathBuf {
    std::env::var_os("PCLINK_INSTALL_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(r"Microsoft\Windows\Start Menu\Programs")).join("PC-Link.lnk")
}

#[cfg(windows)]
fn shortcut(exe: &std::path::Path) -> Result<()> {
    let vbs = state_dir().join("shortcut.vbs");
    let t = format!(
        "Set s=CreateObject(\"WScript.Shell\").CreateShortcut(\"{}\")\r\ns.TargetPath=\"{}\"\r\ns.WorkingDirectory=\"%USERPROFILE%\"\r\ns.Description=\"PC-Link\"\r\ns.Save\r\n",
        start_menu().display(),
        exe.display()
    );
    std::fs::write(&vbs, utf16(&t))?;
    let ok = hidden(Command::new("wscript.exe").arg("//B").arg(&vbs)).status()?.success();
    let _ = std::fs::remove_file(&vbs);
    if !ok {
        bail!("raccourci du menu Démarrer impossible");
    }
    Ok(())
}

/// Scripts in UTF-16 keep accented folder names intact.
#[cfg(windows)]
fn utf16(s: &str) -> Vec<u8> {
    [0xFF, 0xFE].into_iter().chain(s.encode_utf16().flat_map(|c| c.to_le_bytes())).collect()
}

fn hidden(c: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

/// Remove the app. Keys and saved PCs in `~/.pclink` are kept.
pub async fn uninstall() -> Result<String> {
    stop_server().await;
    let _ = crate::agent::call(crate::agent::Req { op: "stop".into(), ..Default::default() }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    set_autostart(false)?;
    #[cfg(windows)]
    {
        let dir = install_dir().to_string_lossy().to_string();
        if let Some(p) = reg::get(&reg::env(), "Path") {
            let keep: Vec<&str> = p.split(';').filter(|x| !x.trim_end_matches('\\').eq_ignore_ascii_case(&dir)).collect();
            if keep.len() != p.split(';').count() {
                reg::set(&reg::env(), "Path", &keep.join(";"), true)?;
                reg::broadcast();
            }
        }
        reg::delete_tree(&reg::uninstall());
        let _ = std::fs::remove_file(start_menu());
    }
    let exe = installed_exe();
    if std::env::current_exe().ok().as_ref() == Some(&exe) {
        // A running exe cannot delete itself: a hidden cmd does it right after we exit.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new("cmd.exe");
            c.raw_arg(format!("/d /c ping -n 3 127.0.0.1 >nul & del /q \"{0}\\pclink.exe\" \"{0}\\pclink.old*\" & rd \"{0}\"", install_dir().display())).current_dir(std::env::temp_dir());
            hidden(&mut c).spawn()?;
        }
    } else {
        let _ = std::fs::remove_file(&exe);
        let _ = std::fs::remove_dir(install_dir());
    }
    Ok("PC-Link est désinstallé. Tes codes restent dans le dossier .pclink de ton profil.".into())
}

// ------------------------------------------------------------------ automatic start

const RUN_NAME: &str = "PC-Link";

pub fn autostart() -> bool {
    #[cfg(windows)]
    return reg::get(&reg::run(), RUN_NAME).is_some();
    #[cfg(not(windows))]
    false
}

pub fn set_autostart(on: bool) -> Result<()> {
    #[cfg(windows)]
    {
        if !on {
            reg::delete(&reg::run(), RUN_NAME);
            return Ok(());
        }
        let exe = if installed() {
            installed_exe()
        } else {
            let e = state_dir().join("bin").join("pclink.exe");
            let me = std::env::current_exe()?;
            if me != e {
                replace_exe(&me, &e)?;
            }
            e
        };
        // A tiny script keeps the console hidden at logon.
        let vbs = state_dir().join("pclink-start.vbs");
        std::fs::write(&vbs, utf16(&format!("CreateObject(\"WScript.Shell\").Run \"\"\"{}\"\" up\", 0, False\r\n", exe.display())))?;
        reg::set(&reg::run(), RUN_NAME, &format!("wscript.exe \"{}\"", vbs.display()), false)
    }
    #[cfg(not(windows))]
    {
        if on {
            bail!("ici, lance « pclink up » avec systemd --user ou launchd");
        }
        Ok(())
    }
}

#[cfg(windows)]
mod reg {
    use anyhow::{Result, bail};
    use windows_sys::Win32::System::Registry::*;

    /// Tests point `PCLINK_REG` at a scratch key instead of the real settings.
    fn base(k: &str) -> String {
        match std::env::var("PCLINK_REG") {
            Ok(t) => format!(r"{t}\{k}"),
            Err(_) => k.to_string(),
        }
    }
    pub fn env() -> String {
        base("Environment")
    }
    pub fn run() -> String {
        base(r"Software\Microsoft\Windows\CurrentVersion\Run")
    }
    pub fn uninstall() -> String {
        base(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\PC-Link")
    }
    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
    pub fn get(key: &str, name: &str) -> Option<String> {
        let mut n = 0u32;
        let f = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        unsafe {
            if RegGetValueW(HKEY_CURRENT_USER, w(key).as_ptr(), w(name).as_ptr(), f, std::ptr::null_mut(), std::ptr::null_mut(), &mut n) != 0 {
                return None;
            }
            let mut b = vec![0u16; n as usize / 2 + 1];
            n = b.len() as u32 * 2;
            if RegGetValueW(HKEY_CURRENT_USER, w(key).as_ptr(), w(name).as_ptr(), f, std::ptr::null_mut(), b.as_mut_ptr() as _, &mut n) != 0 {
                return None;
            }
            Some(String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]))
        }
    }
    pub fn set(key: &str, name: &str, v: &str, expand: bool) -> Result<()> {
        let d = w(v);
        let r = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, w(key).as_ptr(), w(name).as_ptr(), if expand { REG_EXPAND_SZ } else { REG_SZ }, d.as_ptr() as _, d.len() as u32 * 2) };
        if r != 0 {
            bail!("registre : {}", std::io::Error::from_raw_os_error(r as i32));
        }
        Ok(())
    }
    pub fn delete(key: &str, name: &str) {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, w(key).as_ptr(), w(name).as_ptr()) };
    }
    pub fn delete_tree(key: &str) {
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, w(key).as_ptr()) };
    }
    /// New terminals see the new PATH without logging off.
    pub fn broadcast() {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        unsafe { SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, w("Environment").as_ptr() as _, SMTO_ABORTIFHUNG, 1000, std::ptr::null_mut()) };
    }
}
