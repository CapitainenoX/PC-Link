//! The PC being shared: files (WebDAV), persistent terminals, commands, and the PCs that joined it.

use crate::common::*;
use crate::pty::Session;
use crate::quota::{Counted, Quota};
use crate::transport::*;
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use dav_server::{DavHandler, davpath::DavPath, fakels::FakeLs, fs::*, localfs::LocalFs};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, watch};

/// What this PC shares; kept in `server-config.json` so a restart needs no argument.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub shares: Vec<String>,
    pub terminal: bool,
    /// "internet" (direct, see p2p.rs), "cloudflare", "lan", or "join" (member of another PC's group).
    pub route: String,
    pub join: String,
    pub shell: Vec<String>,
    /// Started and not stopped by the user: comes back with the automatic start.
    pub active: bool,
    /// Folder → most gigabytes others may add to it.
    pub limits: BTreeMap<String, f64>,
    /// The main code may also change PC-Link's settings from afar.
    pub admin: bool,
    /// Other codes, each with its own rights.
    pub accesses: Vec<Access>,
}

/// One more way into this PC: its own code, folders and rights.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Access {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
    pub shares: Vec<String>,
    pub limits: BTreeMap<String, f64>,
    pub terminal: bool,
    pub admin: bool,
    pub paused: bool,
}

impl Access {
    pub fn level(&self) -> &'static str {
        match (self.admin, self.terminal, self.shares.is_empty()) {
            (true, _, _) => "gestion complète",
            (_, true, false) => "fichiers + terminal",
            (_, true, true) => "terminal",
            _ => "fichiers",
        }
    }
    pub fn set_limit(&mut self, dir: &str, gb: f64) {
        if gb > 0.0 { self.limits.insert(dir.into(), gb) } else { self.limits.remove(dir) };
    }
    fn limit(&self, dir: &str) -> u64 {
        (self.limits.get(dir).copied().unwrap_or(0.0) * (1u64 << 30) as f64) as u64
    }
    fn key(&self) -> Option<[u8; 32]> {
        let v: Vec<u8> = (0..self.key.len() / 2).filter_map(|i| u8::from_str_radix(self.key.get(i * 2..i * 2 + 2)?, 16).ok()).collect();
        v.try_into().ok()
    }
}
impl Default for Config {
    fn default() -> Self {
        Config { shares: vec![], terminal: true, route: "internet".into(), join: String::new(), shell: vec![], active: false, limits: Default::default(), admin: false, accesses: vec![] }
    }
}
impl Config {
    pub fn load() -> Option<Self> {
        load_json("server-config.json")
    }
    pub fn save(&self) {
        save_json("server-config.json", self);
    }
    pub fn set_limit(&mut self, dir: &str, gb: f64) {
        if gb > 0.0 { self.limits.insert(dir.into(), gb) } else { self.limits.remove(dir) };
    }
    /// The rights of the main code.
    pub fn main(&self) -> Access {
        Access { shares: self.shares.clone(), limits: self.limits.clone(), terminal: self.terminal, admin: self.admin, ..Default::default() }
    }
    pub fn roles(&self) -> &'static str {
        Pc { shares: self.shares.iter().map(|_| Share::default()).collect(), terminal: self.terminal, ..Default::default() }.roles()
    }
}

/// Where the running server can be reached from this PC.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Running {
    pub pid: u32,
    pub port: u16,
}

#[derive(Clone)]
struct Disk {
    name: String,
    path: PathBuf,
    quota: Arc<Quota>,
    dav: DavHandler,
}

struct Node {
    mux: Mux,
    pc: Pc,
}

struct Pending {
    id: u64,
    name: String,
    number: String,
    reply: oneshot::Sender<bool>,
}

/// An access ready to serve.
struct Door {
    a: Access,
    key: [u8; 32],
    disks: Vec<Disk>,
}

impl Door {
    /// Same rights, new key. Never fails: a missing folder must not keep an old code alive.
    fn with_key(&self, key: [u8; 32], a: Access) -> Arc<Door> {
        Arc::new(Door { a, key, disks: self.disks.clone() })
    }

    fn open(a: Access, key: [u8; 32]) -> Result<Arc<Door>> {
        let mut disks: Vec<Disk> = vec![];
        for s in &a.shares {
            let path = PathBuf::from(strip_verbatim(&Path::new(s).canonicalize().with_context(|| format!("dossier introuvable : {s}"))?));
            if !path.is_dir() {
                bail!("ce n'est pas un dossier : {s}");
            }
            let fs = LocalFs::new(&path, false, cfg!(windows) && a.terminal, false);
            // (Files only: the library's own case matching stays off, because it could open another
            // name than the one checked. Windows ignores case by itself.)
            // With files only, nothing may lead out of the folder. (With the terminal shared too, a
            // command could go there anyway, and the owner's own links are useful.)
            let quota = Quota::new(&path, &a.id, a.limit(s));
            let dav = DavHandler::builder().filesystem(Box::new(Guarded { root: path.clone(), fs, strict: !a.terminal, quota: quota.clone() }));
            let dav = dav.locksystem(FakeLs::new()).strip_prefix("/dav").build_handler();
            disks.push(Disk { name: disk_name(&path, &disks), path, quota, dav });
        }
        if disks.is_empty() && !a.terminal && !a.admin {
            bail!("rien à partager : choisis au moins un dossier ou le terminal");
        }
        Ok(Arc::new(Door { a, key, disks }))
    }
}

/// How long a changed code can still be taken back.
const UNDO: u64 = 600;

pub struct Server {
    pub cfg: Mutex<Config>,
    name: String,
    /// Every way in; the first one is the main code.
    doors: Mutex<Vec<Arc<Door>>>,
    shell: Vec<String>,
    /// Public address once known, and what is happening meanwhile.
    pub base: watch::Sender<(Option<String>, String)>,
    /// (who, access used, connection)
    muxes: Mutex<Vec<(String, String, Mux)>>,
    nodes: Mutex<BTreeMap<String, Node>>,
    terms: Mutex<BTreeMap<u64, Arc<Session>>>,
    /// Consoles already open on this PC, refreshed at most every 1.5 s.
    windows: Mutex<BTreeMap<String, (Instant, Vec<(u32, String)>)>>,
    pending: Mutex<Vec<Pending>>,
    panel_seen: Mutex<Option<Instant>>,
    next: AtomicU64,
    started: u64,
    load: Mutex<crate::info::Load>,
    meter: Mutex<crate::info::Meter>,
    warm: tokio::sync::Mutex<VecDeque<(Instant, Child)>>,
    stop: watch::Sender<bool>,
    /// The main code before the last change: it can come back for a while (changed by mistake).
    before: Mutex<Option<(Instant, [u8; 32])>>,
    /// Stopping only to start again: the public address must survive.
    restarting: std::sync::atomic::AtomicBool,
}

fn log(lvl: &str, m: impl AsRef<str>) {
    crate::common::log("serveur", lvl, m.as_ref());
}

pub fn strip_verbatim(p: &Path) -> String {
    let s = p.to_string_lossy().to_string();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
}

pub fn which(exe: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(exe)).find(|f| f.is_file()))
}

fn powershell() -> &'static str {
    static P: std::sync::OnceLock<&str> = std::sync::OnceLock::new();
    P.get_or_init(|| if which("pwsh.exe").is_some() { "pwsh.exe" } else { "powershell.exe" })
}

fn default_shell() -> Vec<String> {
    if cfg!(windows) {
        vec![powershell().into(), "-NoLogo".into(), "-ExecutionPolicy".into(), "Bypass".into()]
    } else {
        vec![std::env::var("SHELL").ok().filter(|s| Path::new(s).exists()).unwrap_or("/bin/sh".into())]
    }
}

pub fn load_key() -> [u8; 32] {
    let p = state_dir().join("server.key");
    if let Ok(k) = std::fs::read_to_string(&p) {
        let v: Vec<u8> = (0..k.trim().len() / 2).filter_map(|i| u8::from_str_radix(k.get(i * 2..i * 2 + 2)?, 16).ok()).collect();
        if let Ok(k) = v.try_into() {
            return k;
        }
    }
    let k = random();
    let _ = write_private(&p, hex(&k));
    k
}

/// `rel` inside `root`, or an error. "x/D:evil" and "..\\x" must not get out: on Windows, pushing a
/// component with a drive prefix replaces the whole path.
fn within(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut out = root.to_path_buf();
    for part in rel.split(['/', '\\']) {
        match part {
            "" | "." => {}
            _ if part == ".." || part.contains([':', '\0']) => bail!("chemin hors du dossier partagé"),
            _ if Path::new(part).components().eq([Component::Normal(part.as_ref())]) => out.push(part),
            _ => bail!("chemin hors du dossier partagé"),
        }
    }
    // A link already in the folder may lead elsewhere: compare the real locations.
    let real = root.canonicalize()?;
    let mut near = Err(anyhow!("chemin introuvable"));
    for p in out.ancestors() {
        match p.canonicalize() {
            Ok(r) => {
                near = Ok(r);
                break;
            }
            // Something is there but leads nowhere we can read: a broken link could still be written through.
            Err(_) if p.symlink_metadata().is_ok() => bail!("lien illisible"),
            Err(_) => {}
        }
    }
    let near = near?;
    if !near.starts_with(&real) {
        bail!("chemin hors du dossier partagé");
    }
    Ok(out)
}

/// A shared folder that checks where every access really lands, links included. The check sits here,
/// under the WebDAV handler, so no spelling of an address and no recursive copy can go around it.
#[derive(Clone)]
struct Guarded {
    root: PathBuf,
    fs: Box<LocalFs>,
    /// Links leading outside are refused.
    strict: bool,
    quota: Arc<Quota>,
}

impl Guarded {
    fn check(&self, p: &DavPath) -> FsResult<()> {
        if !self.strict {
            return Ok(());
        }
        within(&self.root, p.as_rel_ospath().to_str().ok_or(FsError::Forbidden)?).map(|_| ()).map_err(|_| FsError::Forbidden)
    }

    async fn size(&self, p: &DavPath) -> u64 {
        DavFileSystem::metadata(&*self.fs, p).await.map_or(0, |m| if m.is_file() { m.len() } else { 0 })
    }
}

/// Forward a call once each path has been checked.
macro_rules! checked {
    ($(fn $f:ident($($p:ident),+ $(; $x:ident: $t:ty)?) -> $r:ty;)*) => {$(
        fn $f<'a>(&'a self, $($p: &'a DavPath),+ $(, $x: $t)?) -> FsFuture<'a, $r> {
            Box::pin(async move {
                $(self.check($p)?;)+
                DavFileSystem::$f(&*self.fs, $($p),+ $(, $x)?).await
            })
        }
    )*};
}

impl DavFileSystem for Guarded {
    checked! {
        fn read_dir(path; meta: ReadDirMeta) -> FsStream<Box<dyn DavDirEntry>>;
        fn metadata(path) -> Box<dyn DavMetaData>;
        fn symlink_metadata(path) -> Box<dyn DavMetaData>;
        fn create_dir(path) -> ();
        fn remove_dir(path) -> ();
        fn rename(from, to) -> ();
        fn set_modified(path; tm: std::time::SystemTime) -> ();
        fn set_created(path; tm: std::time::SystemTime) -> ();
    }

    fn open<'a>(&'a self, path: &'a DavPath, options: OpenOptions) -> FsFuture<'a, Box<dyn DavFile>> {
        Box::pin(async move {
            self.check(path)?;
            if !options.write && !options.append {
                return DavFileSystem::open(&*self.fs, path, options).await;
            }
            let old = self.size(path).await;
            let kept = if options.truncate { 0 } else { old };
            // Explorer announces the size: refuse at once rather than half-way through.
            if options.size.is_some_and(|n| !self.quota.fits(n.saturating_sub(old))) {
                return Err(FsError::InsufficientStorage);
            }
            let f = DavFileSystem::open(&*self.fs, path, options).await?;
            self.quota.give(old - kept);
            Ok(Counted::new(f, self.quota.clone(), kept))
        })
    }
    fn remove_file<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            self.check(path)?;
            let n = self.size(path).await;
            DavFileSystem::remove_file(&*self.fs, path).await?;
            self.quota.give(n);
            Ok(())
        })
    }
    fn copy<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            self.check(from)?;
            self.check(to)?;
            let (n, old) = (self.size(from).await, self.size(to).await);
            if !self.quota.fits(n.saturating_sub(old)) {
                return Err(FsError::InsufficientStorage);
            }
            DavFileSystem::copy(&*self.fs, from, to).await?;
            self.quota.give(old);
            self.quota.take(n);
            self.quota.commit();
            Ok(())
        })
    }
    /// What Windows shows as the drive's size and free space.
    fn get_quota(&'_ self) -> FsFuture<'_, (u64, Option<u64>)> {
        let (used, total) = self.quota.space();
        Box::pin(async move { Ok((used, Some(total))) })
    }
}

/// WebDAV path whose decoded form could be read as another drive or parent folder by Windows.
fn sneaky(path: &str) -> bool {
    let p = percent_encoding::percent_decode_str(path).decode_utf8_lossy().to_string();
    p.contains(['\\', ':', '\0']) || p.split('/').any(|s| s == "..")
}

/// "D:\dev\mc" → "mc", "E:\" → "E", unique within the PC.
fn disk_name(p: &Path, used: &[Disk]) -> String {
    let base: String = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string_lossy().chars().filter(|c| c.is_alphanumeric()).collect());
    let base = if base.is_empty() { "disque".to_string() } else { base };
    (1..).map(|i| if i == 1 { base.clone() } else { format!("{base}-{i}") }).find(|n| !used.iter().any(|d| d.name.eq_ignore_ascii_case(n))).unwrap()
}

impl Server {
    pub fn new(cfg: Config) -> Result<Arc<Server>> {
        let mut doors = vec![Door::open(cfg.main(), load_key())?];
        for a in cfg.accesses.iter().filter(|a| !a.paused) {
            // One bad folder (unplugged disk) must not close the PC to everybody else.
            match a.key().context("clé illisible").and_then(|k| Door::open(a.clone(), k)) {
                Ok(d) => doors.push(d),
                Err(e) => log("WARN", format!("accès « {} » ignoré : {e:#}", a.name)),
            }
        }
        Ok(Arc::new(Server {
            name: host_name(),
            shell: if cfg.shell.is_empty() { default_shell() } else { cfg.shell.clone() },
            cfg: Mutex::new(cfg),
            doors: Mutex::new(doors),
            base: watch::channel((None, "démarrage".to_string())).0,
            muxes: Default::default(),
            nodes: Default::default(),
            terms: Default::default(),
            windows: Default::default(),
            pending: Default::default(),
            panel_seen: Mutex::new(None),
            next: AtomicU64::new(1),
            started: now(),
            load: Default::default(),
            meter: Default::default(),
            warm: Default::default(),
            stop: watch::channel(false).0,
            before: Default::default(),
            restarting: Default::default(),
        }))
    }

    fn main(&self) -> Arc<Door> {
        self.doors.lock()[0].clone()
    }

    fn code_of(&self, key: &[u8; 32]) -> Option<String> {
        self.base.borrow().0.clone().map(|base| Link { base, key: *key }.encode())
    }
    pub fn code(&self) -> Option<String> {
        self.code_of(&self.main().key)
    }

    /// Cut every connection made with this access.
    fn cut(&self, id: &str) {
        self.muxes.lock().retain(|(_, a, m)| {
            if a == id {
                m.close();
            }
            a != id
        });
    }

    /// Put `d` in place of the door with the same id (or add it) and save the configuration.
    fn install(&self, d: Arc<Door>, change: impl FnOnce(&mut Config)) {
        let id = d.a.id.clone();
        {
            let mut v = self.doors.lock();
            match v.iter().position(|x| x.a.id == id) {
                Some(i) => v[i] = d,
                None => v.push(d),
            }
        }
        let mut c = self.cfg.lock();
        change(&mut c);
        c.save();
        drop(c);
        self.cut(&id); // whoever is connected comes back at once, with the new rights
    }

    /// Create, change, renew or delete an access. `me` = the access of whoever asks from afar.
    fn access(&self, order: &str, me: Option<&str>) -> Result<serde_json::Value> {
        #[derive(Deserialize)]
        struct Order {
            #[serde(rename = "do")]
            what: String,
            access: Access,
        }
        let Order { what, access: mut a } = serde_json::from_str(order).context("demande illisible")?;
        a.name = a.name.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string();
        let old = self.cfg.lock().accesses.iter().find(|x| x.id == a.id).cloned();
        if me == Some(a.id.as_str()) && (what != "save" || a.paused || !a.admin) {
            bail!("c'est l'accès que tu utilises en ce moment : tu te couperais du PC");
        }
        match what.as_str() {
            "save" => {
                if a.name.is_empty() {
                    bail!("donne un nom à cet accès");
                }
                match &old {
                    Some(o) => a.key = o.key.clone(),
                    None if a.id.is_empty() => (a.id, a.key) = (hex(&random::<4>()), hex(&random::<32>())),
                    None => bail!("cet accès n'existe plus"),
                }
                let key = a.key().context("clé illisible")?;
                let d = Door::open(a.clone(), key)?;
                let keep = a.clone();
                let change = move |c: &mut Config| match c.accesses.iter_mut().find(|x| x.id == keep.id) {
                    Some(x) => *x = keep,
                    None => c.accesses.push(keep),
                };
                if a.paused {
                    self.doors.lock().retain(|x| x.a.id != a.id);
                    let mut c = self.cfg.lock();
                    change(&mut c);
                    c.save();
                    drop(c);
                    self.cut(&a.id);
                } else {
                    self.install(d, change);
                }
                log("OK", format!("accès « {} » : {}{}", a.name, a.level(), if a.paused { ", en pause" } else { "" }));
                Ok(json!({ "id": a.id, "code": self.code_of(&key) }))
            }
            "rotate" => {
                let mut o = old.context("cet accès n'existe plus")?;
                let key = random();
                o.key = hex(&key);
                let k2 = o.key.clone();
                let id = o.id.clone();
                let change = move |c: &mut Config| c.accesses.iter_mut().filter(|x| x.id == id).for_each(|x| x.key = k2.clone());
                let live = self.doors.lock().iter().find(|x| x.a.id == o.id).cloned();
                if live.is_none() {
                    let mut c = self.cfg.lock();
                    change(&mut c);
                    c.save();
                } else if let Some(d) = live {
                    self.install(d.with_key(key, o.clone()), change);
                }
                log("WARN", format!("accès « {} » : nouveau code, l'ancien est refusé", o.name));
                Ok(json!({ "code": self.code_of(&key) }))
            }
            "delete" => {
                let o = old.context("cet accès n'existe plus")?;
                self.doors.lock().retain(|x| x.a.id != o.id);
                let mut c = self.cfg.lock();
                c.accesses.retain(|x| x.id != o.id);
                c.save();
                drop(c);
                self.cut(&o.id);
                log("WARN", format!("accès « {} » supprimé, connexions coupées", o.name));
                Ok(json!({}))
            }
            _ => bail!("demande inconnue"),
        }
    }

    /// New settings for the main code. Applied at once: no restart, open terminals stay.
    fn configure(&self, order: &str, me: Option<&str>) -> Result<serde_json::Value> {
        let new: Config = serde_json::from_str(order).context("demande illisible")?;
        let now = self.cfg.lock().clone();
        if me.is_some() && (new.route != now.route || (!new.join.is_empty() && new.join != now.join)) {
            bail!("la façon de se connecter se change sur le PC lui-même : à distance, tu risquerais de le perdre");
        }
        if me == Some("") && !new.admin {
            bail!("c'est l'accès que tu utilises en ce moment : tu ne peux pas lui retirer la gestion");
        }
        let d = Door::open(new.main(), self.main().key)?;
        self.install(d, |c| {
            (c.shares, c.limits, c.terminal, c.admin) = (new.shares, new.limits, new.terminal, new.admin);
        });
        log("OK", format!("réglages du partage changés : {}", self.cfg.lock().roles()));
        Ok(json!({}))
    }

    fn state(&self, base: Option<String>, msg: impl Into<String>) {
        let msg = msg.into();
        log("INFO", &msg);
        self.base.send_replace((base, msg));
    }

    /// The new code is sent to nobody, not even to members of the group: knowing the old code is
    /// all they ever proved, and a leaked one is the very reason to change it.
    fn rotate(&self) -> Option<String> {
        *self.before.lock() = Some((Instant::now(), self.main().key));
        self.set_key(random());
        log("WARN", "nouveau code : l'ancien est refusé, connexions coupées");
        self.code()
    }

    /// Seconds left to take back the last change of code.
    fn undo(&self) -> u64 {
        self.before.lock().as_ref().map_or(0, |b| UNDO.saturating_sub(b.0.elapsed().as_secs()))
    }

    /// The code was changed by mistake: the previous one works again, the new one no longer does.
    fn unrotate(&self) -> Result<Option<String>> {
        if self.undo() == 0 {
            bail!("trop tard : l'ancien code ne peut plus revenir");
        }
        let (_, k) = self.before.lock().take().context("aucun ancien code à remettre")?;
        self.set_key(k);
        log("WARN", "ancien code remis : le nouveau est refusé, connexions coupées");
        Ok(self.code())
    }

    fn set_key(&self, k: [u8; 32]) {
        let _ = write_private(&state_dir().join("server.key"), hex(&k));
        let old = self.main();
        self.doors.lock()[0] = old.with_key(k, old.a.clone());
        self.cut("");
    }

    fn pc(&self, d: &Door) -> Pc {
        let (cpu, mem_used, mem_total) = self.load.lock().read();
        static OS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        Pc {
            name: self.name.clone(),
            os: OS.get_or_init(|| sysinfo::System::long_os_version().unwrap_or_else(|| std::env::consts::OS.into())).clone(),
            version: VERSION.into(),
            cpu,
            mem_used,
            mem_total,
            shares: d
                .disks
                .iter()
                .map(|d| {
                    Share { name: d.name.clone(), path: d.path.to_string_lossy().into(), free: d.quota.room(), total: d.quota.space().1, limit: d.quota.limit, used: d.quota.used() }
                })
                .collect(),
            terminal: d.a.terminal,
            terms: self.term_list(d),
            admin: d.a.admin,
            access: d.a.name.clone(),
            base: self.base.borrow().0.clone().filter(|b| b.starts_with("iroh:")).unwrap_or_default(),
        }
    }

    /// Consoles open in the folders of this access.
    fn windows(&self, d: &Door) -> Vec<(u32, String)> {
        let mut w = self.windows.lock();
        match w.get(&d.a.id) {
            Some((t, v)) if t.elapsed() < Duration::from_millis(1500) => v.clone(),
            _ => {
                let v = crate::console::list(&d.disks.iter().map(|d| d.path.clone()).collect::<Vec<_>>());
                w.insert(d.a.id.clone(), (Instant::now(), v.clone()));
                v
            }
        }
    }

    /// Our terminals, then every other console window open on this PC.
    fn term_list(&self, d: &Door) -> Vec<Term> {
        if !d.a.terminal {
            return vec![];
        }
        let live = self.terms.lock().clone();
        let mut v: Vec<Term> = live.values().filter(|t| !t.foreign).map(|t| t.info()).collect();
        for (pid, title) in self.windows(d) {
            let id = crate::console::BASE + pid as u64;
            v.push(Term { id, title, viewers: live.get(&id).map_or(0, |t| t.info().viewers), age: 0, foreign: true });
        }
        v
    }

    /// Folder for a command: absolute path, `share` + relative path, or the first shared folder.
    fn dir(&self, d: &Door, h: &Head) -> PathBuf {
        let root = h.share.and_then(|i| d.disks.get(i)).or(d.disks.first()).map(|d| d.path.clone());
        let root = root.or_else(|| std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from)).unwrap_or_else(|| ".".into());
        let p = root.join(h.cwd.replace('/', std::path::MAIN_SEPARATOR_STR));
        if p.is_dir() { p } else { root }
    }

    /// File for `get`/`put`. With the terminal shared any path is fair game (a command could reach
    /// it anyway); with files only, it must stay inside a shared folder.
    fn file(&self, d: &Door, h: &Head) -> Result<PathBuf> {
        if d.a.terminal {
            return Ok(self.dir(d, &Head { cwd: String::new(), ..h.clone() }).join(&h.cwd));
        }
        within(&d.disks.get(h.share.unwrap_or(0)).context("aucun dossier partagé")?.path, &h.cwd)
    }

    fn spawn_mux(self: &Arc<Self>, ns: NoiseStream, client: bool, local: bool, door: Arc<Door>) -> Mux {
        let st = self.clone();
        Mux::new(ns, client, move |s| {
            let (st, door) = (st.clone(), door.clone());
            tokio::spawn(async move {
                if let Err(e) = st.handle(s, local, door).await {
                    log("WARN", format!("{e:#}"));
                }
            });
        })
    }

    async fn welcome(self: Arc<Self>, wire: Wire, from: String, local: bool) {
        let doors = self.doors.lock().clone();
        let keys: Vec<[u8; 32]> = doors.iter().map(|d| d.key).collect();
        let (ns, hello, i) = match handshake_server(wire, &keys).await {
            Ok(x) => x,
            Err(e) if e.to_string() == "fermé" || e.to_string().contains("without closing handshake") => return, // our own reachability check
            Err(e) => return log("WARN", format!("connexion refusée ({from}) : {e:#}")),
        };
        let door = doors[i].clone();
        let id = door.a.id.clone();
        // Only the owner's own program holds the main key and calls from this very PC.
        let local = local && i == 0 && !hello.node;
        let mux = self.spawn_mux(ns, false, local, door.clone());
        let who: String = hello.name.chars().filter(|c| !c.is_control()).take(40).collect();
        if !local {
            self.muxes.lock().push((who.clone(), id.clone(), mux.clone()));
        }
        // Changed or removed while it was connecting (checked after it can be cut).
        if !self.doors.lock().iter().any(|d| Arc::ptr_eq(d, &door)) {
            return mux.close();
        }
        if local {
            return mux.closed().await; // the panel or the CLI of this very PC
        }
        if hello.node && !id.is_empty() {
            log("WARN", format!("{who} voulait rejoindre le groupe avec un accès secondaire : refusé"));
            return mux.close();
        }
        log("OK", format!("{who} connecté ({from}){}", if id.is_empty() { String::new() } else { format!(", accès « {} »", door.a.name) }));
        if hello.node { self.node(&who, mux.clone()).await } else { mux.closed().await }
        self.muxes.lock().retain(|(_, _, m)| !m.is_dead());
        log("INFO", format!("{who} déconnecté"));
    }

    /// A PC joined the group: keep its description fresh while it is connected.
    async fn node(self: &Arc<Self>, who: &str, mux: Mux) {
        let mut name = who.to_string();
        let mut fails = 0;
        let mut first = true;
        while !mux.is_dead() && fails < 3 {
            let r = async { anyhow::Ok(serde_json::from_value::<Pc>(ask(mux.open(&Head { op: "pc".into(), ..Default::default() }).await?).await?)?) }.await;
            match r {
                Ok(mut pc) => {
                    fails = 0;
                    let mut n = self.nodes.lock();
                    if first {
                        // Same name twice (two installs, cloned PCs): keep both reachable. A dead entry is replaced.
                        let taken = |x: &str| x.eq_ignore_ascii_case(&self.name) || n.get(x).is_some_and(|o| !o.mux.is_dead());
                        name = (1..).map(|i| if i == 1 { who.to_string() } else { format!("{who}-{i}") }).find(|x| !taken(x)).unwrap();
                        log("OK", format!("{name} a rejoint le groupe ({})", pc.roles()));
                        first = false;
                    }
                    pc.name = name.clone();
                    n.insert(name.clone(), Node { mux: mux.clone(), pc });
                }
                Err(_) => fails += 1,
            }
            tokio::select! { _ = mux.closed() => break, _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
        }
        mux.close();
        if !first {
            self.nodes.lock().remove(&name);
        }
    }

    async fn handle(self: Arc<Self>, mut s: MuxStream, local: bool, door: Arc<Door>) -> Result<()> {
        let mut h: Head = serde_json::from_str(&read_line(&mut s).await?)?;
        let me = (!local).then_some(door.a.id.as_str());
        let allowed = match h.op.as_str() {
            "stop" | "decide" => local,
            "status" | "rotate" | "unrotate" | "access" | "configure" => local || door.a.admin,
            "update" => local || door.a.admin || door.a.terminal,
            _ => true,
        };
        if !allowed {
            return refuse(&mut s, &h.op, "ton code ne donne pas ce droit sur ce PC").await;
        }
        // Other PCs of the group belong to the main code (and to those who manage this PC).
        let group = door.a.id.is_empty() || door.a.admin;
        if !group && !h.to.is_empty() && !h.to.eq_ignore_ascii_case(&self.name) {
            return refuse(&mut s, &h.op, "ton code ne donne accès qu'à ce PC").await;
        }
        if !h.to.is_empty() && !h.to.eq_ignore_ascii_case(&self.name) {
            let mux = self.nodes.lock().iter().find(|(n, _)| n.eq_ignore_ascii_case(&h.to)).map(|(_, n)| n.mux.clone());
            let Some(mux) = mux else { return refuse(&mut s, &h.op, &format!("{} n'est pas connecté", h.to)).await };
            h.to.clear();
            let mut t = mux.open(&h).await?;
            let _ = tokio::io::copy_bidirectional_with_sizes(&mut s, &mut t, 64 * 1024, 64 * 1024).await;
            return Ok(());
        }
        let term_op = matches!(h.op.as_str(), "exec" | "pty" | "kill");
        if term_op && !door.a.terminal {
            return refuse(&mut s, &h.op, "ce PC ne partage pas son terminal").await;
        }
        if h.op == "dav" && door.disks.is_empty() {
            bail!("aucun disque partagé");
        }
        let answer = match h.op.as_str() {
            "exec" => return self.exec(door, h, s).await,
            "pty" => return self.pty(door, h, s).await,
            "dav" => return self.dav(door, h, s).await,
            "get" => return self.get(door, h, s).await,
            "put" => return self.put(door, h, s).await,
            "pc" => {
                let st = self.clone();
                serde_json::to_value(tokio::task::spawn_blocking(move || st.pc(&door)).await?)?
            }
            "info" => {
                let st = self.clone();
                // Files only: the state of the PC, not what its owner runs nor its other disks.
                let all = local || door.a.terminal || door.a.admin;
                serde_json::to_value(tokio::task::spawn_blocking(move || st.meter.lock().read(&st.name, all)).await?)?
            }
            "pcs" => {
                let st = self.clone();
                let mut v = vec![tokio::task::spawn_blocking(move || st.pc(&door)).await?];
                v.extend(self.nodes.lock().values().map(|n| n.pc.clone()).filter(|_| group));
                json!(v)
            }
            "kill" => {
                let t = self.terms.lock().get(&h.id).cloned();
                match t {
                    Some(t) => {
                        t.kill();
                        json!({})
                    }
                    None => json!({"err": "ce terminal n'existe plus"}),
                }
            }
            "status" => {
                if local {
                    *self.panel_seen.lock() = Some(Instant::now());
                }
                let (base, msg) = self.base.borrow().clone();
                json!(Status {
                    code: self.code().unwrap_or_default(),
                    online: base.is_some() || (self.cfg.lock().route == "join" && msg.starts_with("relié")),
                    message: msg,
                    cfg: {
                        let mut c = self.cfg.lock().clone();
                        c.accesses.clear();
                        if !local {
                            c.join.clear();
                        }
                        c
                    },
                    accesses: {
                        let live = self.muxes.lock().iter().map(|(_, a, _)| a.clone()).collect::<Vec<_>>();
                        self.cfg.lock().accesses.iter().map(|a| AccessInfo {
                            code: a.key().and_then(|k| self.code_of(&k)).unwrap_or_default(),
                            connected: live.iter().filter(|x| **x == a.id).count(),
                            access: Access { key: String::new(), ..a.clone() },
                        }).collect()
                    },
                    undo: self.undo(),
                    me: door.a.id.clone(),
                    started: self.started,
                    clients: self.muxes.lock().iter().filter(|(_, _, m)| !m.is_dead()).map(|(n, _, _)| n.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect(),
                    pcs: std::iter::once(self.pc(&self.main())).chain(self.nodes.lock().values().map(|n| n.pc.clone())).collect(),
                    pending: if !local { vec![] } else { self.pending.lock().iter().map(|p| Ask { id: p.id, name: p.name.clone(), number: p.number.clone() }).collect() },
                    version: VERSION.into(),
                    rx: RX.load(Relaxed),
                    tx: TX.load(Relaxed),
                })
            }
            "update" => {
                // Only ever an official, newer release: `update` checks its fingerprint.
                log("INFO", "mise à jour demandée à distance");
                let (base, before) = self.base.borrow().clone();
                self.base.send_replace((base.clone(), "mise à jour en cours, PC-Link redémarre tout seul".into()));
                let r = tokio::task::spawn_blocking(|| match crate::update::check() {
                    Ok(Some(r)) => crate::update::apply(&r).map(|_| r.version),
                    Ok(None) => Err(anyhow!("ce PC a déjà la dernière version ({VERSION})")),
                    Err(e) => Err(e),
                })
                .await?;
                match r {
                    Ok(v) => {
                        log("OK", format!("version {v} installée, redémarrage"));
                        crate::manage::spawn_background(&["restart"])?;
                        json!({ "version": v })
                    }
                    Err(e) => {
                        self.base.send_replace((base, before));
                        json!({ "err": format!("{e:#}") })
                    }
                }
            }
            "rotate" if me == Some("") => json!({"err": "c'est l'accès que tu utilises en ce moment : change ce code sur le PC lui-même"}),
            "rotate" => json!({"code": self.rotate()}),
            // Whoever holds the new code would cut themselves off.
            "unrotate" if me == Some("") => json!({"err": "à faire sur le PC lui-même"}),
            "unrotate" => self.unrotate().map(|c| json!({ "code": c })).unwrap_or_else(|e| json!({ "err": format!("{e:#}") })),
            "access" => self.access(&h.cmd, me).unwrap_or_else(|e| json!({ "err": format!("{e:#}") })),
            "configure" => self.configure(&h.cmd, me).unwrap_or_else(|e| json!({ "err": format!("{e:#}") })),
            "decide" => {
                self.decide(h.id, h.cmd == "yes");
                json!({})
            }
            "stop" => {
                self.restarting.store(h.cmd == "restart", Relaxed);
                self.stop.send_replace(true);
                json!({})
            }
            o => json!({"err": format!("opération inconnue ({o}) : mets PC-Link à jour")}),
        };
        s.write_all(format!("{answer}\n").as_bytes()).await?;
        s.shutdown().await?;
        Ok(())
    }

    // -------------------------------------------------------------- pairing (LAN)

    fn decide(&self, id: u64, yes: bool) {
        let mut p = self.pending.lock();
        if let Some(i) = p.iter().position(|p| p.id == id) {
            let _ = p.remove(i).reply.send(yes);
        }
    }

    async fn pair(self: Arc<Self>, name: String, number: String) -> Result<String> {
        if self.cfg.lock().route == "join" {
            bail!("ce PC fait partie d'un groupe : demande le code au PC principal");
        }
        let (tx, rx) = oneshot::channel();
        let id = self.next.fetch_add(1, Relaxed);
        {
            let mut p = self.pending.lock();
            if p.len() >= 3 {
                bail!("trop de demandes en attente sur ce PC");
            }
            p.push(Pending { id, name: name.clone(), number: number.clone(), reply: tx });
        }
        log("INFO", format!("{name} demande le code (nombre {number})"));
        // No panel open here: ask with a plain Windows dialog.
        if !self.panel_seen.lock().is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
            let (st, n, k) = (self.clone(), name.clone(), number.clone());
            std::thread::spawn(move || {
                if let Some(yes) = ask_dialog(&n, &k) {
                    st.decide(id, yes);
                }
            });
        }
        let r = tokio::time::timeout(Duration::from_secs(120), rx).await;
        self.pending.lock().retain(|p| p.id != id);
        match r {
            Ok(Ok(true)) => {
                // Approved while the tunnel is still opening: wait for the code instead of failing.
                let mut b = self.base.subscribe();
                let _ = tokio::time::timeout(Duration::from_secs(100), b.wait_for(|b| b.0.is_some())).await;
                log("OK", format!("code envoyé à {name}"));
                self.code().context("le code n'est pas encore prêt, réessaie dans une minute")
            }
            Ok(_) => Err(anyhow!("refusé sur l'autre PC")),
            Err(_) => Err(anyhow!("personne n'a validé sur l'autre PC")),
        }
    }

    // -------------------------------------------------------------- terminals

    async fn pty(self: Arc<Self>, d: Arc<Door>, h: Head, mut s: MuxStream) -> Result<()> {
        let sess = if h.id > 0 {
            let known = self.terms.lock().get(&h.id).filter(|t| !t.done()).cloned();
            match known {
                Some(t) => Ok(t),
                None if h.id > crate::console::BASE => {
                    let pid = (h.id - crate::console::BASE) as u32;
                    let st = self.clone();
                    tokio::task::spawn_blocking(move || {
                        // Only a console from the list: never attach to an arbitrary process.
                        let (_, title) = st.windows(&d).into_iter().find(|w| w.0 == pid).context("ce terminal n'existe plus")?;
                        let (st2, id) = (st.clone(), h.id);
                        let t = Session::attach(pid, title, move || {
                            // Someone may already look again through a fresh session: leave that one.
                            let mut t = st2.terms.lock();
                            if t.get(&id).is_some_and(|t| t.done()) {
                                t.remove(&id);
                            }
                        })?;
                        st.terms.lock().insert(h.id, t.clone());
                        anyhow::Ok(t)
                    })
                    .await?
                }
                None => Err(anyhow!("ce terminal n'existe plus")),
            }
        } else {
            let id = self.next.fetch_add(1, Relaxed);
            let argv = match h.shell.as_str() {
                "cmd" if cfg!(windows) => vec!["cmd.exe".to_string()],
                _ => self.shell.clone(),
            };
            let (st, dir) = (self.clone(), self.dir(&d, &h));
            tokio::task::spawn_blocking(move || {
                let st2 = st.clone();
                let t = Session::start(id, &argv, &dir, h.cols, h.rows, move || {
                    st2.terms.lock().remove(&id);
                    log("INFO", format!("terminal {id} fermé"));
                })?;
                if !t.done() {
                    st.terms.lock().insert(id, t.clone());
                }
                log("OK", format!("terminal {id} ouvert"));
                Ok(t)
            })
            .await?
        };
        let sess = match sess {
            Ok(t) => t,
            Err(e) => return refuse(&mut s, "pty", &format!("{e:#}")).await,
        };
        sess.viewers.fetch_add(1, Relaxed);
        let r = attach(&sess, s).await;
        // Nobody looks any more: stop reading that window.
        if sess.viewers.fetch_sub(1, Relaxed) == 1 && sess.foreign {
            self.terms.lock().retain(|_, t| !Arc::ptr_eq(t, &sess));
            sess.kill();
        }
        r
    }

    // -------------------------------------------------------------- commands

    /// PowerShell takes about a second to start: keep some ready, already initialised.
    pub fn keep_warm(self: &Arc<Self>) {
        if !cfg!(windows) {
            return;
        }
        let st = self.clone();
        tokio::spawn(async move {
            loop {
                if st.doors.lock().iter().any(|d| d.a.terminal) {
                    let mut w = st.warm.lock().await;
                    // Old ones miss environment changes (a freshly installed tool in PATH).
                    w.retain_mut(|(t, c)| t.elapsed() < Duration::from_secs(600) && matches!(c.try_wait(), Ok(None)));
                    while w.len() < 2 {
                        match warm_ps() {
                            Ok(c) => w.push_back((Instant::now(), c)),
                            Err(_) => return,
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
    }

    async fn take_ps(self: &Arc<Self>) -> Result<Child> {
        let mut w = self.warm.lock().await;
        while let Some((_, mut c)) = w.pop_front() {
            if matches!(c.try_wait(), Ok(None)) {
                if let Ok(n) = warm_ps() {
                    w.push_back((Instant::now(), n));
                }
                return Ok(c);
            }
        }
        warm_ps()
    }

    async fn exec(self: Arc<Self>, d: Arc<Door>, h: Head, s: MuxStream) -> Result<()> {
        let t0 = Instant::now();
        let dir = self.dir(&d, &h);
        let ps = cfg!(windows) && h.shell != "cmd";
        let child = if ps {
            self.take_ps().await
        } else if cfg!(windows) {
            let mut c = Command::new("cmd.exe");
            piped(&mut c);
            #[cfg(windows)]
            if ready_console() {
                c.creation_flags(0).raw_arg(format!("/d /s /c \"{}\"", h.cmd));
            } else {
                c.raw_arg(format!("/d /s /c \"chcp 65001>nul & {}\"", h.cmd));
            }
            c.current_dir(&dir).spawn().map_err(Into::into)
        } else {
            piped(Command::new("/bin/sh").args(["-c", &h.cmd])).current_dir(&dir).spawn().map_err(Into::into)
        };
        let (rd, mut wr) = tokio::io::split(s);
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return Ok(write_frame(&mut wr, T_FAIL, format!("{e:#}").as_bytes()).await?),
        };
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        if ps {
            use base64::Engine;
            let req = base64::engine::general_purpose::STANDARD.encode(format!("{}\n{}", dir.display(), h.cmd));
            let i = stdin.as_mut().unwrap();
            i.write_all(format!("{req}\n").as_bytes()).await?;
            i.flush().await?;
            // The shell answers one marker byte once it stops reading stdin for itself.
            let mut b = [0u8; 1];
            while let Ok(1) = stdout.read(&mut b).await {
                if b[0] == 1 {
                    break;
                }
            }
        }
        let (otx, mut orx) = tokio::sync::mpsc::channel::<(u8, Vec<u8>)>(64);
        let o2 = otx.clone();
        tokio::spawn(async move { pump(T_OUT, &mut stdout, otx).await });
        tokio::spawn(async move { pump(T_ERR, &mut stderr, o2).await });
        let mut input = frames(rd);
        let mut first = ps;
        let (mut open, mut listening) = (true, true);
        let mut code = None;
        while open {
            tokio::select! {
                o = orx.recv() => match o {
                    // PowerShell 2.0 starts its output with an invisible mark that breaks comparisons.
                    Some((T_OUT, d)) if std::mem::take(&mut first) && d.starts_with(b"\xEF\xBB\xBF") => if write_frame(&mut wr, T_OUT, &d[3..]).await.is_err() { kill_tree(&mut child).await; return Ok(()) },
                    Some((t, d)) => if write_frame(&mut wr, t, &d).await.is_err() { kill_tree(&mut child).await; return Ok(()) },
                    None => open = false,
                },
                m = input.recv(), if listening => match m {
                    Some((T_IN, d)) => if let Some(i) = stdin.as_mut() { let _ = i.write_all(&d).await; let _ = i.flush().await; },
                    Some((T_EOF, _)) => stdin = None,
                    Some(_) => {}
                    None => {
                        // The caller left (Ctrl+C, timeout): stop the command too.
                        if code.is_none() { kill_tree(&mut child).await; return Ok(()) }
                        listening = false;
                    }
                },
                c = child.wait(), if code.is_none() => code = Some(c?.code().unwrap_or(-1)),
                // A program left running in the background may hold the pipes: do not wait for it.
                _ = tokio::time::sleep(Duration::from_millis(300)), if code.is_some() => open = false,
            }
        }
        let code = match code {
            Some(c) => c,
            None => child.wait().await?.code().unwrap_or(-1),
        };
        write_frame(&mut wr, T_EXIT, &code.to_le_bytes()).await?;
        wr.shutdown().await?;
        log(if code == 0 { "OK" } else { "WARN" }, format!("exec [{code}] {} ms  {}", t0.elapsed().as_millis(), h.cmd.chars().take(160).collect::<String>()));
        Ok(())
    }

    // -------------------------------------------------------------- files

    async fn dav(self: Arc<Self>, d: Arc<Door>, h: Head, s: MuxStream) -> Result<()> {
        let dav = d.disks.get(h.share.unwrap_or(0)).context("disque inconnu")?.dav.clone();
        let svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
            let dav = dav.clone();
            async move {
                let to = req.headers().get("destination").map(|d| d.to_str().unwrap_or(":").trim_start_matches("http://pclink").to_string());
                if cfg!(windows) && (sneaky(req.uri().path()) || to.is_some_and(|t| sneaky(&t))) {
                    let mut r = hyper::Response::new(dav_server::body::Body::from("chemin refusé"));
                    *r.status_mut() = hyper::StatusCode::FORBIDDEN;
                    return Ok(r);
                }
                Ok::<_, std::convert::Infallible>(dav.handle(req).await)
            }
        });
        let _ = hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(s), svc).await;
        Ok(())
    }

    async fn get(self: Arc<Self>, d: Arc<Door>, h: Head, mut s: MuxStream) -> Result<()> {
        let r = async {
            let p = self.file(&d, &h)?;
            let f = tokio::fs::File::open(&p).await.with_context(|| format!("{}", p.display()))?;
            let m = f.metadata().await?;
            if m.is_dir() {
                bail!("{} est un dossier", p.display());
            }
            anyhow::Ok((f, m.len()))
        }
        .await;
        match r {
            Ok((mut f, n)) => {
                s.write_all(format!("{}\n", json!({"size": n})).as_bytes()).await?;
                let mut b = vec![0; 256 * 1024];
                loop {
                    let k = f.read(&mut b).await?;
                    if k == 0 {
                        break;
                    }
                    s.write_all(&b[..k]).await?;
                }
                s.shutdown().await?;
                Ok(())
            }
            Err(e) => refuse(&mut s, "get", &format!("{e:#}")).await,
        }
    }

    /// `id` = expected size. Written aside then renamed: an interrupted copy leaves the old file intact.
    async fn put(self: Arc<Self>, d: Arc<Door>, h: Head, mut s: MuxStream) -> Result<()> {
        let r = async {
            let p = self.file(&d, &h)?;
            let name = p.file_name().filter(|_| !p.is_dir()).with_context(|| format!("{} est un dossier : donne aussi un nom de fichier", p.display()))?.to_string_lossy().to_string();
            if let Some(d) = p.parent() {
                tokio::fs::create_dir_all(d).await?;
            }
            let quota = d.disks.iter().find(|d| p.starts_with(&d.path)).map(|d| d.quota.clone());
            let old = p.metadata().map_or(0, |m| m.len());
            if let Some(q) = quota.as_ref().filter(|q| !q.fits(h.id.saturating_sub(old))) {
                bail!("{}", q.why());
            }
            let part = p.with_file_name(format!("{name}.pclink-part"));
            let mut f = tokio::fs::File::create(&part).await.with_context(|| format!("{}", p.display()))?;
            let n = tokio::io::copy_buf(&mut tokio::io::BufReader::with_capacity(256 * 1024, (&mut s).take(h.id)), &mut f).await?;
            f.flush().await?;
            drop(f);
            if n != h.id {
                let _ = tokio::fs::remove_file(&part).await;
                bail!("copie interrompue");
            }
            if let Err(e) = tokio::fs::rename(&part, &p).await {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(e).with_context(|| format!("{}", p.display()));
            }
            if let Some(q) = quota {
                q.give(old);
                q.take(n);
                q.commit();
            }
            log("OK", format!("reçu {} ({})", p.display(), human_bytes(n)));
            anyhow::Ok(p.display().to_string())
        }
        .await;
        let a = match r {
            Ok(p) => json!({"path": p}),
            Err(e) => json!({"err": format!("{e:#}")}),
        };
        s.write_all(format!("{a}\n").as_bytes()).await?;
        s.shutdown().await?;
        Ok(())
    }
}

/// Snapshot shown by the panel.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub code: String,
    pub online: bool,
    pub message: String,
    pub cfg: Config,
    pub accesses: Vec<AccessInfo>,
    /// Access used by whoever asked (empty = the main code).
    pub me: String,
    /// Seconds left to put the previous main code back.
    pub undo: u64,
    pub started: u64,
    pub clients: Vec<String>,
    pub pcs: Vec<Pc>,
    pub pending: Vec<Ask>,
    pub version: String,
    pub rx: u64,
    pub tx: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccessInfo {
    pub access: Access,
    pub code: String,
    pub connected: usize,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    pub id: u64,
    pub name: String,
    pub number: String,
}

async fn refuse(s: &mut MuxStream, op: &str, msg: &str) -> Result<()> {
    if matches!(op, "exec" | "pty") {
        write_frame(s, T_FAIL, msg.as_bytes()).await?;
    } else {
        s.write_all(format!("{}\n", json!({ "err": msg })).as_bytes()).await?;
    }
    s.shutdown().await?;
    Ok(())
}

async fn attach(sess: &Arc<Session>, s: MuxStream) -> Result<()> {
    let (rd, mut wr) = tokio::io::split(s);
    let (hist, mut sub) = sess.join();
    write_frame(&mut wr, T_META, json!({"id": sess.id, "title": sess.title, "cols": sess.size().0, "rows": sess.size().1, "foreign": sess.foreign}).to_string().as_bytes()).await?;
    if !hist.is_empty() {
        write_frame(&mut wr, T_OUT, &hist).await?;
    }
    if sess.done() {
        write_frame(&mut wr, T_EXIT, &[]).await?;
        return Ok(());
    }
    let mut input = frames(rd);
    loop {
        tokio::select! {
            o = sub.recv() => match o {
                Ok(b) if b.is_empty() => { write_frame(&mut wr, T_EXIT, &[]).await?; break }
                Ok(b) => {
                    // Merge bursts: fewer, bigger frames.
                    let mut v = b.to_vec();
                    let mut end = false;
                    while v.len() < 256 * 1024 {
                        match sub.try_recv() { Ok(x) if x.is_empty() => { end = true; break } Ok(x) => v.extend_from_slice(&x), _ => break }
                    }
                    write_frame(&mut wr, T_OUT, &v).await?;
                    if end { write_frame(&mut wr, T_EXIT, &[]).await?; break }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            },
            m = input.recv() => match m {
                Some((T_IN, d)) => { let _ = sess.input.send(d); }
                Some((T_SIZE, d)) if d.len() == 4 => sess.resize(u16::from_le_bytes([d[0], d[1]]), u16::from_le_bytes([d[2], d[3]])),
                Some(_) => {}
                None => break,
            },
        }
    }
    let _ = wr.shutdown().await;
    Ok(())
}

/// The background server has a console of its own that nobody sees. Commands that use it, already set
/// to UTF-8, start twice as fast as with a new console and `chcp` each time.
#[cfg(windows)]
fn ready_console() -> bool {
    use windows_sys::Win32::System::Console::*;
    unsafe extern "system" fn ignore(_: u32) -> i32 {
        1
    }
    static HIDDEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    unsafe {
        // Started by hand in a visible window: leave that window alone.
        let ok = *HIDDEN.get_or_init(|| {
            let ok = GetConsoleCP() != 0 && GetConsoleWindow().is_null();
            if ok {
                // A command that sends Ctrl+Break around must not stop the share.
                SetConsoleCtrlHandler(Some(ignore), 1);
            }
            ok
        });
        // Each time: a command may have changed it.
        ok && SetConsoleOutputCP(65001) != 0 && SetConsoleCP(65001) != 0
    }
}

fn piped(c: &mut Command) -> &mut Command {
    use std::process::Stdio;
    if let Ok(e) = crate::manage::background_exe() {
        c.env("PCLINK_EXE", e);
    }
    c.env("PCLINK", "1").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // no window
    c
}

/// Works from PowerShell 2.0 (Windows 7) to 7. Loads the slow parts first, then waits for one line:
/// base64("folder\ncommand"). The command runs as typed; its real exit code comes back.
/// (No double quotes in it: it travels as one -Command argument.)
const WARM: &str = r"
$ProgressPreference='SilentlyContinue'
if($env:PCLINK_EXE){Set-Alias pclink $env:PCLINK_EXE}
$__u=New-Object System.Text.UTF8Encoding $false
try{[Console]::OutputEncoding=$__u;[Console]::InputEncoding=$__u}catch{};$OutputEncoding=$__u
Get-ChildItem -LiteralPath $env:SystemRoot -Filter win.ini|Out-String|Out-Null
$__l=[Console]::In.ReadLine();if(!$__l){exit 0}
$__j=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($__l));$__i=$__j.IndexOf([char]10)
Set-Location -LiteralPath $__j.Substring(0,$__i);[Environment]::CurrentDirectory=$__j.Substring(0,$__i)
$__c=$__j.Substring($__i+1);[Console]::Out.Write([char]1);[Console]::Out.Flush()
$Error.Clear();$global:LASTEXITCODE=0
. ([scriptblock]::Create($__c))|Out-Host
if($LASTEXITCODE){exit $LASTEXITCODE};if($Error.Count){exit 1};exit 0
";

fn warm_ps() -> Result<Child> {
    let mut c = Command::new(powershell());
    if powershell() == "powershell.exe" {
        // PowerShell 2.0 (Windows 7) otherwise swallows its whole input before running anything.
        c.args(["-InputFormat", "None"]);
    }
    c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &WARM.trim().replace('\n', ";").replace('\r', "")]);
    Ok(piped(&mut c).spawn()?)
}

async fn kill_tree(c: &mut Child) {
    #[cfg(windows)]
    if let Some(id) = c.id() {
        let mut k = Command::new("taskkill");
        k.args(["/PID", &id.to_string(), "/T", "/F"]);
        let _ = piped(&mut k).output().await;
    }
    let _ = c.kill().await;
}

async fn pump<R: tokio::io::AsyncRead + Unpin>(tag: u8, r: &mut R, tx: tokio::sync::mpsc::Sender<(u8, Vec<u8>)>) {
    let mut b = vec![0u8; 64 * 1024];
    while let Ok(n) = r.read(&mut b).await {
        if n == 0 || tx.send((tag, b[..n].to_vec())).await.is_err() {
            break;
        }
    }
}

#[cfg(windows)]
fn ask_dialog(name: &str, number: &str) -> Option<bool> {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    let w = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let t = format!("{name} demande le code de ce PC.\n\nNombre affiché sur l'autre écran :  {number}\n\nSi c'est le même, clique sur Oui. Le code donne accès à tout ce que ce PC partage.");
    let r = unsafe { MessageBoxW(std::ptr::null_mut(), w(&t).as_ptr(), w("PC-Link").as_ptr(), MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND) };
    match r {
        IDYES => Some(true),
        IDNO => Some(false),
        _ => None,
    }
}
#[cfg(not(windows))]
fn ask_dialog(_: &str, _: &str) -> Option<bool> {
    None
}

// ------------------------------------------------------------------ life cycle

/// Run the server until it is stopped (Ctrl+C, or the panel).
pub async fn run(cfg: Config) -> Result<()> {
    let st = Server::new(cfg.clone())?;
    // Raw encrypted connections: this PC's panel, and the local network.
    let mut lan = None;
    for p in [47811u16, 0] {
        if let Ok(l) = tokio::net::TcpListener::bind(("0.0.0.0", p)).await {
            lan = Some(l);
            break;
        }
    }
    let lan = lan.context("réseau indisponible")?;
    let port = lan.local_addr()?.port();
    save_json("server.json", &Running { pid: std::process::id(), port });
    crate::manage::remember_version();
    log("INFO", format!("PC-Link {VERSION} démarre : {} ({})", cfg.roles(), cfg.shares.join(", ")));

    let s2 = st.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, from)) = lan.accept().await else { continue };
            let st = s2.clone();
            tokio::spawn(async move {
                use futures_util::StreamExt;
                let mut w = tcp_wire(sock);
                match tokio::time::timeout(Duration::from_secs(10), w.next()).await {
                    Ok(Some(Ok(b))) if b.as_ref() == b"T" => st.welcome(w, format!("réseau local {}", from.ip()), from.ip().is_loopback()).await,
                    Ok(Some(Ok(b))) if b.as_ref() == b"Q" || b.as_ref() == b"P" => {
                        let st2 = st.clone();
                        if let Err(e) = crate::lan::give_code(w, b.as_ref() == b"Q", |n, k| st2.pair(n, k)).await {
                            log("WARN", format!("demande de code : {e:#}"));
                        }
                    }
                    _ => {}
                }
            });
        }
    });
    let s3 = st.clone();
    tokio::spawn(crate::lan::responder(st.name.clone(), port, move |id| s3.doors.lock().iter().any(|d| key_id(&d.key) == id)));
    st.keep_warm();

    let mut tunnel = None;
    match cfg.route.as_str() {
        "lan" => {
            let ip = lan_ip().unwrap_or("127.0.0.1".into());
            st.state(Some(format!("tcp://{ip}:{port}")), "prêt sur le réseau local");
        }
        "join" => {
            let link = Link::decode(&cfg.join)?;
            tokio::spawn(join_loop(st.clone(), link));
        }
        "cloudflare" => tunnel = Some(cloudflare(&st).await?),
        _ => {
            st.state(None, "ouverture de la connexion");
            match crate::p2p::listen().await {
                Ok((ep, base)) => {
                    // The code is known at once; the network needs about a second more.
                    st.state(Some(base.clone()), "code prêt, connexion à Internet en cours");
                    let (s4, ep2) = (st.clone(), ep.clone());
                    tokio::spawn(async move {
                        while let Some(i) = crate::p2p::accept(&ep2).await {
                            let st = s4.clone();
                            tokio::spawn(async move {
                                if let Ok((io, _)) = i.await {
                                    st.welcome(io_wire(io), "Internet".into(), false).await;
                                }
                            });
                        }
                    });
                    // An address opened by an earlier version still leads here: codes already given keep working.
                    if let Some(p) = crate::tunnel::kept_port() {
                        if let Ok(ws) = tokio::net::TcpListener::bind(("127.0.0.1", p)).await {
                            log("INFO", "l'ancienne adresse Cloudflare reste valable");
                            serve_ws(&st, ws);
                        } else {
                            crate::tunnel::stop(); // never leave an address leading to a port that is not ours
                        }
                    }
                    let s5 = st.clone();
                    tokio::spawn(async move {
                        while !crate::p2p::online(&ep, 20).await {
                            s5.state(Some(base.clone()), "code prêt, mais pas d'accès à Internet pour l'instant (le réseau local marche)");
                        }
                        s5.state(Some(base), "en ligne");
                    });
                }
                Err(e) => {
                    log("WARN", format!("lien direct impossible ({e:#}), je passe par Cloudflare"));
                    tunnel = Some(cloudflare(&st).await?);
                }
            }
        }
    }
    // Keep the code readable for `pclink code` and scripts on this PC.
    let mut stop = st.stop.subscribe();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = stop.wait_for(|s| *s) => {},
    }
    log("INFO", "serveur arrêté");
    if let Some(t) = tunnel {
        t.abort();
        let _ = t.await; // an unfinished opening cleans up after itself
    }
    if !st.restarting.load(Relaxed) {
        crate::tunnel::stop();
    }
    for (_, _, m) in st.muxes.lock().drain(..) {
        m.close();
    }
    for t in st.terms.lock().values() {
        t.kill();
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let _ = std::fs::remove_file(state_dir().join("server.json"));
    Ok(())
}

/// Cloudflare route: it only ever sees this local port, and only encrypted bytes go through it.
async fn cloudflare(st: &Arc<Server>) -> Result<tokio::task::JoinHandle<()>> {
    let ws = match crate::tunnel::kept_port() {
        Some(p) => tokio::net::TcpListener::bind(("127.0.0.1", p)).await.ok(),
        None => None,
    };
    let ws = match ws {
        Some(l) => l,
        None => tokio::net::TcpListener::bind("127.0.0.1:0").await?,
    };
    let port = ws.local_addr()?.port();
    serve_ws(st, ws);
    let st = st.clone();
    Ok(tokio::spawn(crate::tunnel::run(port, move |b, m| st.state(b, m))))
}

fn serve_ws(st: &Arc<Server>, ws: tokio::net::TcpListener) {
    let st = st.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = ws.accept().await else { continue };
            let st = st.clone();
            tokio::spawn(async move {
                let _ = sock.set_nodelay(true);
                if let Ok(Ok(w)) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::accept_async(sock)).await {
                    st.welcome(ws_wire(w), "Internet".into(), false).await;
                }
            });
        }
    });
}

/// Member of a group: stay connected to the main PC, which serves everything under its own code.
async fn join_loop(st: Arc<Server>, link: Link) {
    let mut wait = 1;
    loop {
        st.state(None, "connexion au PC principal");
        match dial(&link, &Hello { node: true, name: st.name.clone(), ..Default::default() }).await {
            Ok((ns, route)) => {
                let door = st.main();
                let m = st.spawn_mux(ns, true, false, door.clone());
                // Known to `cut`: when the rights change, this link closes and comes back with the new ones.
                st.muxes.lock().push(("groupe".into(), String::new(), m.clone()));
                if !Arc::ptr_eq(&door, &st.main()) {
                    m.close();
                }
                st.state(None, format!("relié au groupe ({})", route.label()));
                wait = 1;
                m.closed().await;
                st.muxes.lock().retain(|(_, _, m)| !m.is_dead());
                st.state(None, "PC principal déconnecté, nouvel essai");
            }
            Err(e) => st.state(None, format!("groupe injoignable : {e:#}")),
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (wait * 2).min(20);
    }
}

fn lan_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("1.1.1.1:80").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

/// Talk to the server of this PC, if it runs.
pub async fn local(h: Head) -> Result<serde_json::Value> {
    let r: Running = load_json("server.json").context("aucun partage en cours sur ce PC")?;
    let link = Link { base: format!("tcp://127.0.0.1:{}", r.port), key: load_key() };
    let reach = || async {
        let s = tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", r.port))).await.ok().and_then(|s| s.ok());
        let mut w = tcp_wire(s.context("aucun partage en cours sur ce PC")?);
        futures_util::SinkExt::send(&mut w, Bytes::from_static(b"T")).await?;
        Ok((w, ()))
    };
    let (ns, _) = secure(reach, &link.key, &Hello::default()).await?;
    let m = Mux::new(ns, true, |_| {});
    let r = ask(m.open(&h).await?).await;
    m.close();
    r
}

pub async fn status() -> Option<Status> {
    serde_json::from_value(local(Head { op: "status".into(), ..Default::default() }).await.ok()?).ok()
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_stay_inside_the_share() {
        let root = std::env::temp_dir().join(format!("pclink-within-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        assert_eq!(within(&root, "sub/a.txt").unwrap(), root.join("sub").join("a.txt"));
        assert!(within(&root, "new/dir/a.txt").is_ok());
        for bad in ["../x", "sub/../../x", r"..\x", "D:x", "sub/D:x", r"sub/D:\x", "a.txt:stream"] {
            assert!(within(&root, bad).is_err(), "{bad}");
        }
        assert!(sneaky("/dav/..%5C..%5Cx") && sneaky("/dav/D%3Ax") && sneaky("/dav/%2e%2e/x"));
        assert!(!sneaky("/dav/dossier%20%C3%A9/a..b.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Requests as a hostile client would send them, straight to the handler.
    #[cfg(windows)]
    #[tokio::test]
    async fn files_only_share_never_follows_links_out() {
        let t = std::env::temp_dir().join(format!("pclink-inside-{}", std::process::id()));
        let (root, out) = (t.join("share"), t.join("out"));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("secret.txt"), "SECRET").unwrap();
        std::fs::write(root.join("sub/ok.txt"), "fine").unwrap();
        let link = root.join("sub").join("link");
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&out).output().unwrap().status.success());
        let cfg = |terminal| Config { shares: vec![root.to_string_lossy().into()], terminal, ..Default::default() };
        let dav = Server::new(cfg(false)).unwrap().main().disks[0].dav.clone();
        let send = |m: &str, uri: &str, to: &str| {
            let r = hyper::Request::builder().method(m).uri(uri).header("host", "pclink");
            let r = if to.is_empty() { r } else { r.header("destination", to) };
            let dav = dav.clone();
            let r = r.body(if m == "PUT" { dav_server::body::Body::from("x") } else { dav_server::body::Body::empty() }).unwrap();
            async move {
                use http_body_util::BodyExt;
                let r = dav.handle(r).await;
                (r.status().as_u16(), r.into_body().collect().await.map(|b| String::from_utf8_lossy(&b.to_bytes()).to_string()).unwrap_or_default())
            }
        };
        assert_eq!(send("GET", "/dav/sub/ok.txt", "").await, (200, "fine".into()));
        for uri in ["/dav/sub/link/secret.txt", "/%64av/sub/link/secret.txt", "//dav/sub/link/secret.txt", "/./dav/sub/link/secret.txt", "/dav/x/../sub/link/secret.txt", "/dav/sub/lin%E2%84%AA/secret.txt", "/dav/SUB/LINK/secret.txt"] {
            let (code, body) = send("GET", uri, "").await;
            assert!(code >= 400 && !body.contains("SECRET"), "{uri}: {code}");
        }
        assert_eq!(send("GET", "/dav/SUB/OK.TXT", "").await.1, "fine");
        let (gone, dead) = (t.join("gone"), root.join("dead"));
        std::fs::create_dir_all(&gone).unwrap();
        std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&dead).arg(&gone).output().unwrap();
        std::fs::remove_dir(&gone).unwrap();
        assert!(send("MKCOL", "/dav/dead", "").await.0 >= 400 && send("PUT", "/dav/dead/x", "").await.0 >= 400 && !gone.exists());
        let _ = std::process::Command::new("cmd").args(["/c", "rd"]).arg(&dead).output();
        assert!(send("PUT", "/dav/sub/link/new.txt", "").await.0 >= 400);
        send("COPY", "/dav/sub", "http://pclink/dav/copy").await;
        assert!(root.join("copy/ok.txt").exists() && !root.join("copy/link/secret.txt").exists(), "a recursive copy must not pull files from outside");
        send("DELETE", "/dav/sub", "").await;
        assert_eq!(std::fs::read_to_string(out.join("secret.txt")).unwrap(), "SECRET", "a recursive delete must not reach outside");
        assert!(!out.join("new.txt").exists());
        let _ = std::process::Command::new("cmd").args(["/c", "rd"]).arg(&link).output();
        let _ = std::fs::remove_dir_all(&t);
    }
}
