//! Background processes, automatic start, installation on this PC.

use crate::common::*;
use crate::server::{self, Config, Running, Status};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// The program that runs in the background, which is the part that uses the network. Windows asks about
/// the firewall once per file: the portable exe, the installed copy and the one of the automatic start
/// are the same program, so always run the same file, and never one the firewall blocks when it allows
/// another: a blocked PC cannot be reached directly, everything then goes through a slower relay.
pub fn background_exe() -> std::io::Result<PathBuf> {
    let me = std::env::current_exe()?;
    // A test profile must not run the real installation.
    if std::env::var_os("PCLINK_HOME").is_some() && std::env::var_os("PCLINK_INSTALL_DIR").is_none() {
        return Ok(me);
    }
    let copies = [installed_exe(), state_dir().join("bin").join("pclink.exe"), me.clone()].into_iter().filter(|p| same(p, &me)).collect();
    Ok(choose(copies, &firewall_rules(), &home(), |p| same(p, &me)).unwrap_or(me))
}

/// Windows ignores case in paths; the firewall writes them in lower case.
pub fn same_path(a: &Path, b: &Path) -> bool {
    a == b || (cfg!(windows) && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase())
}

/// The version in use on this PC, and where it is.
#[derive(serde::Serialize, serde::Deserialize)]
struct Current {
    version: String,
    exe: PathBuf,
}

/// Called by the background programs: they are what an update restarts.
pub fn remember_version() {
    let Ok(exe) = std::env::current_exe() else { return };
    if !is_ours(&exe, &home()) {
        return;
    }
    if load_json::<Current>("current.json").is_none_or(|c| !c.exe.is_file() || !crate::update::newer(&c.version, VERSION)) {
        save_json("current.json", &Current { version: VERSION.into(), exe });
    }
}

/// An old copy was started by hand while this PC has a newer PC-Link: that one should open instead.
pub fn newer_copy() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let c = load_json::<Current>("current.json")?;
    (std::env::var_os("PCLINK_HANDED").is_none() && crate::update::newer(&c.version, VERSION) && is_ours(&c.exe, &home()) && c.exe.is_file() && !same_path(&c.exe, &me)).then_some(c.exe)
}

fn same(a: &Path, b: &Path) -> bool {
    let size = |p: &Path| p.metadata().map(|m| m.len()).ok();
    same_path(a, b) || (size(a).is_some() && size(a) == size(b) && std::fs::read(a).ok() == std::fs::read(b).ok())
}

/// The copy the firewall treats best, the first one when equal. If all are blocked, a copy somewhere
/// else that it allows.
fn choose(copies: Vec<PathBuf>, rules: &[String], home: &Path, same: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let rank = |p: &PathBuf| verdict(rules, &p.to_string_lossy()) as u8;
    let best = copies.into_iter().min_by_key(rank)?;
    if rank(&best) == Network::Blocked as u8 {
        return allowed(rules, home).into_iter().find(|p| same(p)).or(Some(best));
    }
    Some(best)
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default()
}

/// Inside the user's own folder: elsewhere (a shared folder, a USB stick, the network) someone else could
/// swap the file before we run it.
fn is_ours(p: &Path, home: &Path) -> bool {
    let parts = |p: &Path| p.components().map(|c| c.as_os_str().to_ascii_lowercase()).collect::<Vec<_>>();
    home.is_absolute() && home.parent().is_some() && parts(p).starts_with(&parts(home)) && !p.components().any(|c| c == std::path::Component::ParentDir)
}

/// Every `pclink.exe` of this user the firewall lets in.
fn allowed(rules: &[String], home: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = rules.iter().filter_map(|r| r.split('|').find_map(|p| p.strip_prefix("App="))).map(PathBuf::from).collect();
    v.retain(|p| is_ours(p, home));
    v.retain(|p| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("pclink.exe")) && matches!(verdict(rules, &p.to_string_lossy()), Network::Always | Network::Some));
    v.sort();
    v.dedup();
    v
}

/// The other copies of this very program that the firewall allows: an update must not leave them behind.
pub fn allowed_copies() -> Vec<PathBuf> {
    let Ok(me) = std::env::current_exe() else { return vec![] };
    if std::env::var_os("PCLINK_HOME").is_some() {
        return vec![]; // a test profile must not touch the real installation
    }
    allowed(&firewall_rules(), &home()).into_iter().filter(|p| !same_path(p, &me) && same(p, &me)).collect()
}

/// Start another pclink without any window; it survives this one and its terminal.
pub fn spawn_background(args: &[&str]) -> Result<()> {
    let mut c = Command::new(background_exe()?);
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

/// Where "code in a text file" goes.
pub fn code_file() -> PathBuf {
    desktop().join("Code PC-Link.txt")
}

/// The real Desktop, even when it was moved (OneDrive).
fn desktop() -> PathBuf {
    if let Some(d) = std::env::var_os("PCLINK_DESKTOP") {
        return d.into();
    }
    #[cfg(windows)]
    if let Some(d) = reg::get(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders", "Desktop").map(PathBuf::from).filter(|d| d.is_dir()) {
        return d;
    }
    let home = PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default());
    let d = home.join("Desktop");
    if d.is_dir() { d } else { home }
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
    let old = dst.exists().then(|| dst.with_extension(format!("old{}", now())));
    if let Some(old) = &old
        && let Err(e) = std::fs::rename(dst, old)
    {
        let _ = std::fs::remove_file(&new);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&new, dst) {
        // Never leave the PC without its program.
        if let Some(old) = old {
            let _ = std::fs::rename(old, dst);
        }
        return Err(e.into());
    }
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
        command()?;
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
        shortcut(&exe, &start_menu())?;
        if let Some(p) = desktop_icon() {
            shortcut(&exe, &p)?;
        }
        if autostart() {
            set_autostart(true)?; // point it at the installed copy
        }
    }
    Ok("PC-Link est installé : icône sur le Bureau et dans le menu Démarrer. La commande « pclink » marche dans tout nouveau terminal".into())
}

/// Make `pclink` known to terminals (PATH) and to Win+R.
#[cfg(windows)]
fn command() -> Result<()> {
    let dir = install_dir().to_string_lossy().to_string();
    let path = reg::get(&reg::env(), "Path").unwrap_or_default();
    if !path.split(';').any(|p| p.trim_end_matches('\\').eq_ignore_ascii_case(&dir)) {
        reg::set(&reg::env(), "Path", &if path.is_empty() { dir.clone() } else { format!("{};{dir}", path.trim_end_matches(';')) }, true)?;
        reg::broadcast();
    }
    reg::set(&reg::app(), "", &installed_exe().to_string_lossy(), false)
}

/// One line of the installation check.
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub info: String,
}

/// Is the installed copy complete, and does it really start? Empty when PC-Link is only used from its file.
pub fn check() -> Vec<Check> {
    let mut v = vec![];
    #[cfg(windows)]
    if installed() || reg::get(&reg::uninstall(), "InstallLocation").is_some() {
        let dir = install_dir().to_string_lossy().to_string();
        // Run it: a file that is there can still be damaged or blocked.
        let out = hidden(Command::new(installed_exe()).arg("version")).output().ok().filter(|o| o.status.success());
        let ver = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_start_matches("pclink ").to_string());
        v.push(match ver {
            Some(ver) if crate::update::newer(VERSION, &ver) => Check { name: "Programme", ok: false, info: format!("version {ver}, ce fichier est plus récent ({VERSION})") },
            Some(ver) => Check { name: "Programme", ok: true, info: format!("version {ver}, démarre bien") },
            None => Check { name: "Programme", ok: false, info: if installed() { "présent mais ne démarre pas" } else { "disparu" }.into() },
        });
        let path = reg::get(&reg::env(), "Path").unwrap_or_default();
        let ok = path.split(';').any(|p| p.trim_end_matches('\\').eq_ignore_ascii_case(&dir));
        v.push(Check { name: "Commande", ok, info: if ok { "« pclink » dans tout nouveau terminal" } else { "« pclink » n'est plus connu des terminaux" }.into() });
        for (name, p) in [("Menu Démarrer", Some(start_menu())), ("Bureau", desktop_icon())] {
            if let Some(p) = p {
                let ok = p.is_file();
                v.push(Check { name, ok, info: if ok { "icône en place" } else { "pas d'icône" }.into() });
            }
        }
        let (ok, info) = match network() {
            Network::Always => (true, "autorisé partout, Windows ne demandera plus"),
            Network::Some => (false, "autorisé, mais Windows redemandera sur un autre type de réseau"),
            Network::Blocked => (false, "bloqué par le pare-feu Windows"),
            Network::Unknown => (false, "Windows posera la question"),
        };
        v.push(Check { name: "Réseau", ok, info: info.into() });
    }
    v
}

/// What the Windows firewall says about the background program, best first.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Network {
    /// Allowed on every kind of network: Windows will not ask.
    Always,
    /// Allowed on some: Windows asks again on another kind (home, public Wi-Fi).
    Some,
    Unknown,
    Blocked,
}

pub fn network() -> Network {
    if cfg!(not(windows)) {
        return Network::Always;
    }
    background_exe().map_or(Network::Unknown, |exe| verdict(&firewall_rules(), &exe.to_string_lossy()))
}

fn firewall_rules() -> Vec<String> {
    #[cfg(windows)]
    return reg::values(r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules");
    #[cfg(not(windows))]
    vec![]
}

/// Rules look like "v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=6|Profile=Public|App=C:\…|Name=…|".
fn verdict(rules: &[String], exe: &str) -> Network {
    let mut n = Network::Unknown;
    for r in rules {
        let has = |k: &str, v: &str| r.split('|').any(|p| p.split_once('=').is_some_and(|(a, b)| a == k && b.eq_ignore_ascii_case(v)));
        if !has("App", exe) || !has("Active", "TRUE") || !has("Dir", "In") {
            continue;
        }
        if has("Action", "Block") {
            return Network::Blocked; // wins over any permission
        }
        let whole = !r.contains("|Profile=") && !r.contains("|Protocol=") && !r.contains("|RA4=") && !r.contains("|LPort");
        n = if whole || n == Network::Always { Network::Always } else { Network::Some };
    }
    n
}

/// One Windows confirmation, then no question any more, on any network. Blocking.
pub fn allow_network() -> Result<()> {
    crate::mount::firewall(&background_exe()?)
}

/// Installed, then damaged by something else (a cleaner, an antivirus, another installer rewriting
/// PATH): put back what is missing. Does nothing after a real uninstall.
pub fn repair() {
    // A test profile must not touch the real installation.
    if std::env::var_os("PCLINK_HOME").is_some() && std::env::var_os("PCLINK_INSTALL_DIR").is_none() {
        return;
    }
    #[cfg(windows)]
    if reg::get(&reg::uninstall(), "InstallLocation").is_some_and(|d| PathBuf::from(d) == install_dir()) {
        let r = if installed() {
            let r = command();
            // An update replaces the program only: keep the version shown by Windows right.
            if std::env::current_exe().ok() == Some(installed_exe()) {
                let _ = reg::set(&reg::uninstall(), "DisplayVersion", VERSION, false);
            }
            if start_menu().is_file() { r } else { r.and_then(|_| shortcut(&installed_exe(), &start_menu())) }
        } else {
            install().map(|_| log("client", "WARN", "l'installation avait disparu : remise en place"))
        };
        if let Err(e) = r {
            log("client", "WARN", &format!("réparation de l'installation : {e:#}"));
        }
    }
}

#[cfg(windows)]
fn start_menu() -> PathBuf {
    std::env::var_os("PCLINK_INSTALL_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(r"Microsoft\Windows\Start Menu\Programs")).join("PC-Link.lnk")
}

/// Tests that install elsewhere leave the real Desktop alone.
#[cfg(windows)]
fn desktop_icon() -> Option<PathBuf> {
    (std::env::var_os("PCLINK_INSTALL_DIR").is_none() || std::env::var_os("PCLINK_DESKTOP").is_some()).then(|| desktop().join("PC-Link.lnk"))
}

#[cfg(windows)]
fn shortcut(exe: &std::path::Path, at: &std::path::Path) -> Result<()> {
    let vbs = state_dir().join("shortcut.vbs");
    let t = format!(
        "Set s=CreateObject(\"WScript.Shell\").CreateShortcut(\"{}\")\r\ns.TargetPath=\"{}\"\r\ns.WorkingDirectory=\"%USERPROFILE%\"\r\ns.Description=\"PC-Link\"\r\ns.Save\r\n",
        at.display(),
        exe.display()
    );
    std::fs::write(&vbs, utf16(&t))?;
    let ok = hidden(Command::new("wscript.exe").arg("//B").arg(&vbs)).status()?.success();
    let _ = std::fs::remove_file(&vbs);
    if !ok {
        bail!("raccourci impossible : {}", at.display());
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
        reg::delete_tree(&reg::app());
        explorer_menu(&[]);
        let _ = std::fs::remove_file(start_menu());
        if let Some(p) = desktop_icon() {
            let _ = std::fs::remove_file(p);
        }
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

// ------------------------------------------------------------------ right-click in Explorer

/// Files that can be run on the PC they are on.
pub const RUNNABLE: [&str; 6] = ["bat", "cmd", "exe", "ps1", "py", "jar"];

/// « Exécuter avec PC-Link » on programs and « Ouvrir un terminal ici » on folders, on these drives only.
pub fn explorer_menu(letters: &[char]) {
    // A test profile must not touch the real settings.
    if std::env::var_os("PCLINK_HOME").is_some() && std::env::var_os("PCLINK_REG").is_none() {
        return;
    }
    #[cfg(windows)]
    {
        static LAST: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);
        let only = letters.iter().map(|l| format!("System.ItemPathDisplay:~<\"{l}:\\\"")).collect::<Vec<_>>().join(" OR ");
        let mut last = LAST.lock();
        if last.as_ref() == Some(&only) {
            return;
        }
        let r = (|| -> Result<()> {
            let exe = background_exe()?.to_string_lossy().to_string();
            for (key, label) in RUNNABLE.iter().map(|e| (format!(r"SystemFileAssociations\.{e}"), "Exécuter avec PC-Link")).chain([("Directory".into(), "Ouvrir un terminal PC-Link ici")]) {
                let k = reg::verb(&key);
                if only.is_empty() {
                    reg::delete_tree(&k);
                    continue;
                }
                // The limit first: the entry never shows on this PC's own files, not even for an instant.
                for (n, v) in [("AppliesTo", only.as_str()), ("MultiSelectModel", "Single"), ("Icon", &exe), ("MUIVerb", label)] {
                    reg::set(&k, n, v, false)?;
                }
                reg::set(&format!(r"{k}\command"), "", &format!("\"{exe}\" open \"%1\""), false)?;
            }
            Ok(())
        })();
        match r {
            Ok(()) => *last = Some(only),
            Err(e) => log("client", "WARN", &format!("clic droit de l'explorateur : {e:#}")),
        }
    }
    #[cfg(not(windows))]
    let _ = letters;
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
    pub fn app() -> String {
        base(r"Software\Microsoft\Windows\CurrentVersion\App Paths\pclink.exe")
    }
    pub fn verb(class: &str) -> String {
        base(&format!(r"Software\Classes\{class}\shell\PC-Link"))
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
    /// Every text value of a key of the machine.
    pub fn values(key: &str) -> Vec<String> {
        let mut v = vec![];
        unsafe {
            let mut k: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, w(key).as_ptr(), 0, KEY_READ, &mut k) != 0 {
                return v;
            }
            let (mut name, mut data) = (vec![0u16; 16384], vec![0u16; 32768]);
            for i in 0.. {
                let (mut n, mut d, mut t) = (name.len() as u32, data.len() as u32 * 2, 0u32);
                match RegEnumValueW(k, i, name.as_mut_ptr(), &mut n, std::ptr::null(), &mut t, data.as_mut_ptr() as _, &mut d) {
                    0 if t == REG_SZ => v.push(String::from_utf16_lossy(&data[..d as usize / 2]).trim_end_matches('\0').to_string()),
                    0 | 234 => {} // 234: too long to be one of ours
                    _ => break,
                }
            }
            RegCloseKey(k);
        }
        v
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn firewall_rules_are_understood() {
        let r = |x: &str| format!("v2.33|{x}|Name=pclink|");
        let exe = r"C:\App\pclink.exe";
        let ask = |v: &[&str]| verdict(&v.iter().map(|x| r(x)).collect::<Vec<_>>(), exe);
        let all = r"Action=Allow|Active=TRUE|Dir=In|App=C:\app\PCLINK.exe";
        let one = r"Action=Allow|Active=TRUE|Dir=In|Protocol=6|Profile=Public|App=C:\App\pclink.exe";
        assert_eq!(ask(&[]), Network::Unknown);
        assert_eq!(ask(&[r"Action=Allow|Active=TRUE|Dir=In|App=C:\autre\pclink.exe"]), Network::Unknown);
        assert_eq!(ask(&[one]), Network::Some);
        assert_eq!(ask(&[all, one]), Network::Always);
        assert_eq!(ask(&[one, all]), Network::Always);
        assert_eq!(ask(&[all, r"Action=Block|Active=TRUE|Dir=In|Protocol=17|Profile=Public|App=C:\App\pclink.exe"]), Network::Blocked);
        assert_eq!(ask(&[r"Action=Allow|Active=FALSE|Dir=In|App=C:\App\pclink.exe"]), Network::Unknown);
    }

    #[test]
    fn the_background_program_is_one_the_firewall_lets_in() {
        let rule = |act: &str, exe: &str| format!("v2.10|Action={act}|Active=TRUE|Dir=In|App={exe}|Name=x|");
        let (inst, bin, dl) = (PathBuf::from(r"C:\A\pclink.exe"), PathBuf::from(r"C:\B\pclink.exe"), PathBuf::from(r"C:\Users\Me\D\pclink.exe"));
        let pick = |c: &[&PathBuf], r: &[String], twin: bool| choose(c.iter().map(|p| p.to_path_buf()).collect(), r, Path::new(r"C:\Users\me"), |_| twin).unwrap();
        // Nothing known: the usual order.
        assert_eq!(pick(&[&inst, &bin, &dl], &[], true), inst);
        // Refused in one place, accepted in another.
        let r = [rule("Block", r"C:\b\pclink.exe"), rule("Allow", r"C:\users\me\d\pclink.exe")];
        assert_eq!(pick(&[&bin, &dl], &r, true), dl);
        // Started from the refused one (at logon): the accepted copy is found, if it is the same program.
        assert_eq!(pick(&[&bin], &r, true).to_string_lossy().to_lowercase(), r"c:\users\me\d\pclink.exe");
        assert_eq!(pick(&[&bin], &r, false), bin);
        // Another program is never taken for a copy, and a refusal wins over a permission.
        assert_eq!(pick(&[&bin], &[r[0].clone(), rule("Allow", r"C:\users\me\d\other.exe")], true), bin);
        assert_eq!(pick(&[&bin], &[r[0].clone(), r[1].clone(), rule("Block", r"C:\users\me\d\pclink.exe")], true), bin);
        // Never a place where someone else could swap the file.
        for p in [r"C:\Temp\pclink.exe", r"\\nas\x\pclink.exe", r"C:\Users\me2\pclink.exe", r"C:\Users\me\..\x\pclink.exe"] {
            assert_eq!(pick(&[&bin], &[r[0].clone(), rule("Allow", p)], true), bin, "{p}");
        }
    }
}
