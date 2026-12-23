//! Client side, in the background: one warm encrypted connection per code, the drives, and a local
//! door used by the panel, the terminal and `pclink <command>`. That is why commands start instantly.

use crate::common::*;
use crate::transport::*;
use crate::{mount, proxy};
use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;

fn log(lvl: &str, m: impl AsRef<str>) {
    crate::common::log("client", lvl, m.as_ref());
}

/// A code the user gave once. `on` = connect it whenever the agent runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub code: String,
    pub name: String,
    pub on: bool,
    pub drives: bool,
}

pub fn saved() -> Vec<Saved> {
    load_json("pcs.json").unwrap_or_default()
}

#[derive(Serialize, Deserialize)]
struct Door {
    pid: u32,
    port: u16,
    token: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Req {
    pub token: String,
    pub op: String,
    pub code: String,
    /// PC name, or a link id for `remove`.
    pub pc: String,
    pub drives: bool,
    /// Folder the command was typed in: on a mounted drive, it runs in the same remote folder.
    pub local_cwd: String,
    /// `local_cwd` must be on a drive of `pc`: any other PC is refused.
    pub on_drive: bool,
    pub head: Head,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Drive {
    pub pc: String,
    pub share: usize,
    pub name: String,
    pub letter: Option<char>,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkInfo {
    pub id: String,
    pub name: String,
    pub code: String,
    pub on: bool,
    /// Lasts only as long as the window that opened it.
    pub temp: bool,
    /// PC being updated right now, if any.
    pub updating: String,
    pub online: bool,
    pub message: String,
    pub route: String,
    pub ms: u64,
    pub pcs: Vec<Pc>,
    pub drives: Vec<Drive>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Version of the background program (empty before 0.3.1).
    pub version: String,
    pub links: Vec<LinkInfo>,
    pub up: u64,
    pub down: u64,
}

struct Mounted {
    info: Drive,
    proxy: Option<Arc<proxy::Proxy>>,
}

struct Conn {
    link: Link,
    want_drives: bool,
    temp: std::sync::atomic::AtomicBool,
    /// (PC, version it had, since when)
    updating: Mutex<Option<(String, String, Instant)>>,
    info: Mutex<LinkInfo>,
    mux: watch::Sender<Option<Mux>>,
    drives: Mutex<BTreeMap<(String, String), Mounted>>,
    stop: watch::Sender<bool>,
}

struct Agent {
    conns: Mutex<Vec<Arc<Conn>>>,
    mounting: tokio::sync::Mutex<()>,
    stop: watch::Sender<bool>,
}

impl Conn {
    fn line(&self) -> String {
        let i = self.info.lock();
        format!("{} : {}", i.name, i.message)
    }
    /// The live connection; waits for it when it is being (re)established.
    async fn mux(&self, wait: u64) -> Result<Mux> {
        let mut r = self.mux.subscribe();
        let m = tokio::time::timeout(Duration::from_secs(wait), r.wait_for(|m| m.as_ref().is_some_and(|m| !m.is_dead()))).await;
        match m {
            Ok(Ok(m)) => Ok(m.clone().unwrap()),
            _ => bail!("{}", self.line()),
        }
    }
}

impl Agent {
    fn save(&self) {
        let mut v = saved();
        for c in self.conns.lock().iter().filter(|c| !c.temp.load(Relaxed)) {
            let i = c.info.lock();
            let s = Saved { code: i.code.clone(), name: i.name.clone(), on: true, drives: c.want_drives };
            let id = c.link.id();
            match v.iter_mut().find(|s| Link::decode(&s.code).is_ok_and(|l| l.id() == id)) {
                Some(x) => *x = s,
                None => v.insert(0, s),
            }
        }
        save_json("pcs.json", &v);
    }

    fn add(self: &Arc<Self>, code: &str, name: &str, drives: bool, temp: bool) -> Result<String> {
        let link = Link::decode(code)?;
        let id = link.id();
        let old = self.conns.lock().iter().find(|c| c.link.id() == id).cloned();
        if let Some(o) = old {
            if temp && !o.temp.load(Relaxed) {
                bail!("ce PC est déjà connecté de façon permanente");
            }
            if o.link == link && o.want_drives == drives {
                if !temp && o.temp.swap(false, Relaxed) {
                    o.info.lock().temp = false; // the user decided to keep it
                    self.save();
                }
                return Ok(id);
            }
            self.drop_conn(&o);
        }
        let c = Arc::new(Conn {
            info: Mutex::new(LinkInfo { id: id.clone(), name: if name.is_empty() { "nouveau PC".into() } else { name.into() }, code: link.encode(), on: true, temp, message: "connexion".into(), ..Default::default() }),
            link,
            want_drives: drives,
            temp: temp.into(),
            updating: Mutex::new(None),
            mux: watch::channel(None).0,
            drives: Default::default(),
            stop: watch::channel(false).0,
        });
        self.conns.lock().push(c.clone());
        tokio::spawn(self.clone().keep(c));
        self.save();
        Ok(id)
    }

    /// The PC got a new code: its previous, refused entry is of no use any more.
    fn forget_old_code(self: &Arc<Self>, c: &Arc<Conn>) {
        let (id, name) = (c.link.id(), c.info.lock().name.clone());
        let old: Vec<_> = self.conns.lock().iter().filter(|o| o.link.id() != id && { let i = o.info.lock(); i.name == name && i.message.contains("refusé") }).cloned().collect();
        let gone: Vec<String> = old.iter().map(|o| o.link.id()).collect();
        for o in old {
            self.drop_conn(&o);
        }
        let mut v = saved();
        v.retain(|s| s.name != name || Link::decode(&s.code).is_ok_and(|l| l.id() == id || (s.on && !gone.contains(&l.id()))));
        save_json("pcs.json", &v);
    }

    fn drop_conn(&self, c: &Arc<Conn>) {
        c.stop.send_replace(true);
        if let Some(m) = c.mux.borrow().as_ref() {
            m.close();
        }
        for (_, d) in std::mem::take(&mut *c.drives.lock()) {
            if let Some(p) = d.proxy {
                p.stop();
            }
            if let Some(l) = d.info.letter {
                mount::unmount(l);
            }
        }
        self.conns.lock().retain(|x| !Arc::ptr_eq(x, c));
        self.menu();
    }

    /// The right-click entries of Explorer follow the drives.
    fn menu(&self) {
        let conns = self.conns.lock().clone();
        let mut l: Vec<char> = conns.iter().flat_map(|c| c.drives.lock().values().filter_map(|d| d.info.letter).collect::<Vec<_>>()).collect();
        l.sort();
        crate::manage::explorer_menu(&l);
    }

    /// Life of one code: connect, watch, reconnect.
    async fn keep(self: Arc<Self>, c: Arc<Conn>) {
        let mut stop = c.stop.subscribe();
        let mut wait = 1;
        let mut last = String::new();
        loop {
            let hello = Hello { node: false, name: host_name(), ..Default::default() };
            let r = tokio::select! { r = dial(&c.link, &hello) => r, _ = stop.wait_for(|s| *s) => return };
            match r {
                Ok((ns, route)) => {
                    wait = 1;
                    last.clear();
                    let m = Mux::new(ns, true, |_| {});
                    {
                        let mut i = c.info.lock();
                        i.route = route.label().into();
                        i.message = format!("en ligne ({})", i.route);
                    }
                    self.watch(&c, &m, &route).await;
                    c.mux.send_replace(None);
                    c.info.lock().online = false;
                    if *c.stop.borrow() {
                        return;
                    }
                    c.info.lock().message = "connexion perdue, nouvel essai".into();
                    log("WARN", format!("{} : connexion perdue", c.info.lock().name));
                }
                Err(e) => {
                    let e = format!("{e:#}");
                    if e != last {
                        log("WARN", format!("{} : {e}", c.info.lock().name));
                        last = e.clone();
                    }
                    if e.contains("code refusé") {
                        wait = 15;
                    }
                    c.info.lock().message = e;
                }
            }
            tokio::select! { _ = tokio::time::sleep(Duration::from_secs(wait)) => {}, _ = stop.wait_for(|s| *s) => return }
            wait = (wait * 2).min(10);
        }
    }

    async fn watch(self: &Arc<Self>, c: &Arc<Conn>, m: &Mux, route: &Route) {
        let mut fails = 0;
        let mut first = true;
        while !m.is_dead() {
            let t = Instant::now();
            let r = async { anyhow::Ok(serde_json::from_value::<Vec<Pc>>(tokio::time::timeout(Duration::from_secs(8), async { ask(m.open(&Head { op: "pcs".into(), ..Default::default() }).await?).await }).await??)?) }.await;
            match r {
                Ok(pcs) => {
                    fails = 0;
                    {
                        let mut i = c.info.lock();
                        i.ms = t.elapsed().as_millis() as u64;
                        i.online = true;
                        i.route = route.label().into(); // a relayed link may have become direct
                        i.message = format!("en ligne ({})", i.route);
                        if let Some(p) = pcs.first() {
                            i.name = p.name.clone();
                        }
                        i.pcs = pcs.clone();
                    }
                    // The server now has a lasting address: remember it for next time. Only once, and only
                    // when we reached it through the address we already trusted (not found on the Wi-Fi).
                    if !c.link.base.starts_with("iroh:")
                        && matches!(route, Route::Cloudflare)
                        && let Some(b) = pcs.first().map(|p| p.base.clone()).filter(|b| crate::p2p::valid(b))
                    {
                        let code = Link { base: b, key: c.link.key }.encode();
                        if std::mem::replace(&mut c.info.lock().code, code.clone()) != code {
                            self.save();
                        }
                    }
                    if first {
                        first = false;
                        c.mux.send_replace(Some(m.clone()));
                        log("OK", c.line());
                        self.save();
                        if !c.temp.load(Relaxed) {
                            self.forget_old_code(c);
                        }
                    }
                    if c.want_drives {
                        let missing = pcs.iter().any(|p| p.shares.iter().any(|s| !c.drives.lock().contains_key(&(p.name.clone(), s.name.clone()))));
                        if missing {
                            tokio::spawn(self.clone().mount_all(c.clone(), pcs));
                        }
                    }
                }
                Err(_) => {
                    fails += 1;
                    if fails >= 2 {
                        m.close();
                    }
                }
            }
            tokio::select! { _ = m.closed() => {}, _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
        }
    }

    async fn mount_all(self: Arc<Self>, c: Arc<Conn>, pcs: Vec<Pc>) {
        let _one = self.mounting.lock().await;
        for p in &pcs {
            for (i, s) in p.shares.iter().enumerate() {
                let key = (p.name.clone(), s.name.clone());
                if c.drives.lock().contains_key(&key) || *c.stop.borrow() {
                    continue;
                }
                let (c2, pc) = (Arc::downgrade(&c), p.name.clone());
                let open: proxy::Open = Arc::new(move || {
                    let (c2, pc) = (c2.clone(), pc.clone());
                    Box::pin(async move {
                        let m = c2.upgrade().context("fermé")?.mux(15).await?;
                        m.open(&Head { to: pc, op: "dav".into(), share: Some(i), ..Default::default() }).await
                    })
                });
                let mut info = Drive { pc: p.name.clone(), share: i, name: s.name.clone(), ..Default::default() };
                let px = proxy::start(open).await;
                // The same disk gets the same letter back.
                let mut letters: BTreeMap<String, char> = load_json("letters.json").unwrap_or_default();
                let tag = format!("{}/{}", key.0, key.1);
                let r = match &px {
                    Ok(px) => {
                        let (unc, label, pref) = (px.unc(), format!("{} ({})", s.name, p.name), letters.get(&tag).copied());
                        tokio::task::spawn_blocking(move || {
                            let l = mount::free_letter(pref)?;
                            mount::mount(l, &unc, &label).map(|_| l)
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.into()))
                    }
                    Err(e) => Err(anyhow::anyhow!("{e:#}")),
                };
                match r {
                    Ok(l) => {
                        info.letter = Some(l);
                        letters.insert(tag.clone(), l);
                        save_json("letters.json", &letters);
                        log("OK", format!("{l}: = {tag}"));
                        if *c.stop.borrow() {
                            mount::unmount(l); // disconnected meanwhile
                            return;
                        }
                    }
                    Err(e) => {
                        info.error = format!("{e:#}");
                        log("WARN", format!("{tag} : {e:#}"));
                    }
                }
                c.drives.lock().insert(key, Mounted { info, proxy: px.ok() });
                self.menu();
            }
        }
    }

    fn state(&self) -> State {
        let mut links: Vec<LinkInfo> = self
            .conns
            .lock()
            .iter()
            .map(|c| {
                let mut i = c.info.lock().clone();
                let mut u = c.updating.lock();
                // Over once the PC is back with another version, or after a while without news.
                if u.as_ref().is_some_and(|(pc, old, t)| t.elapsed() > Duration::from_secs(300) || i.pcs.iter().any(|p| i.online && p.name == *pc && p.version != *old)) {
                    *u = None;
                }
                if let Some((pc, _, t)) = &*u {
                    i.updating = pc.clone();
                    i.message = format!("mise à jour en cours… {} s", t.elapsed().as_secs());
                }
                drop(u);
                i.drives = c.drives.lock().values().map(|d| d.info.clone()).collect();
                i
            })
            .collect();
        for s in saved() {
            if let Ok(l) = Link::decode(&s.code) {
                let id = l.id();
                if !links.iter().any(|x| x.id == id) {
                    links.push(LinkInfo { id, name: s.name, code: s.code, message: "déconnecté".into(), ..Default::default() });
                }
            }
        }
        State { version: VERSION.into(), links, up: TX.load(Relaxed), down: RX.load(Relaxed) }
    }

    /// Which PC a request is for: named, else the drive it was typed on, else the first with a terminal.
    async fn route(&self, r: &Req) -> Result<(Arc<Conn>, Head)> {
        let conns = self.conns.lock().clone();
        if conns.is_empty() {
            bail!("aucun PC connecté : pclink connect <code>");
        }
        let mut h = r.head.clone();
        let mut cwd = r.local_cwd.chars();
        let letter = if (r.pc.is_empty() || r.on_drive) && h.cwd.is_empty() { cwd.next().map(|c| c.to_ascii_uppercase()).filter(|_| cwd.next() == Some(':')) } else { None };
        let end = Instant::now() + Duration::from_secs(60);
        // Typed on the drive of a PC: only that PC will do, even while its link is coming back.
        let owned = letter.filter(|l| conns.iter().any(|c| c.drives.lock().values().any(|d| d.info.letter == Some(*l))));
        if r.on_drive && owned.is_none() {
            bail!("ce disque n'est plus connecté");
        }
        loop {
            for c in &conns {
                let i = c.info.lock().clone();
                if !i.online {
                    continue;
                }
                if let Some(d) = letter.and_then(|l| c.drives.lock().values().find(|d| d.info.letter == Some(l)).map(|d| d.info.clone())) {
                    if r.on_drive && d.pc != r.pc {
                        bail!("ce disque est maintenant celui de {} : rien n'a été exécuté", d.pc);
                    }
                    if let Some(p) = i.pcs.iter().find(|p| p.name == d.pc) {
                        if !p.terminal && matches!(h.op.as_str(), "exec" | "pty") {
                            bail!("{} ne partage pas son terminal : rien ne peut y être exécuté", p.name);
                        }
                        h.to = d.pc;
                        h.share = Some(d.share);
                        h.cwd = r.local_cwd[2..].trim_start_matches('\\').into();
                        return Ok((c.clone(), h));
                    }
                }
                if !r.pc.is_empty() && !r.on_drive {
                    if let Some(p) = i.pcs.iter().find(|p| p.name.eq_ignore_ascii_case(&r.pc)) {
                        h.to = p.name.clone();
                        return Ok((c.clone(), h));
                    }
                }
            }
            if r.pc.is_empty() && owned.is_none() {
                for c in &conns {
                    let i = c.info.lock().clone();
                    if let Some(p) = i.pcs.iter().find(|p| i.online && p.terminal) {
                        h.to = p.name.clone();
                        return Ok((c.clone(), h));
                    }
                }
            }
            // Still connecting (just started, or the link dropped): give it a moment.
            let trying = conns.iter().any(|c| {
                let i = c.info.lock();
                !i.online && !i.message.contains("refusé")
            });
            if !trying || Instant::now() > end {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        if !r.pc.is_empty() {
            let names: Vec<String> = conns.iter().flat_map(|c| c.info.lock().pcs.iter().map(|p| p.name.clone()).collect::<Vec<_>>()).collect();
            bail!("{} introuvable (PC connectés : {})", r.pc, names.join(", "));
        }
        let m: Vec<String> = conns.iter().filter(|c| !c.info.lock().online).map(|c| c.line()).collect();
        bail!("{}", if m.is_empty() { "aucun PC connecté ne partage son terminal".into() } else { m.join(" / ") })
    }

    /// Update PC-Link on another PC. Its code stays valid: only its program is replaced, then restarted.
    async fn update(self: &Arc<Self>, name: &str) -> Result<String> {
        let (c, pc) = {
            let conns = self.conns.lock().clone();
            conns.into_iter().find_map(|c| {
                let p = c.info.lock().pcs.iter().find(|p| p.name.eq_ignore_ascii_case(name)).cloned()?;
                Some((c, p))
            }).with_context(|| format!("{name} n'est pas connecté"))?
        };
        *c.updating.lock() = Some((pc.name.clone(), pc.version.clone(), Instant::now()));
        let m = c.mux(20).await?;
        if !crate::update::newer("0.3.0", &pc.version) {
            let s = m.open(&Head { to: pc.name.clone(), op: "update".into(), ..Default::default() }).await?;
            let v = ask_for(s, 700).await?;
            return Ok(format!("{} passe en version {} : il revient dans quelques secondes", pc.name, v["version"].as_str().unwrap_or("?")));
        }
        // Versions before 0.3 cannot do it themselves: drive their program through a command.
        if !pc.terminal {
            bail!("{} a une ancienne version et ne partage pas son terminal : mets-le à jour sur place cette fois-ci", pc.name);
        }
        // Through CMD, which behaves the same on every Windows (PowerShell 2.0 did not with those versions).
        let run = async |cmd: String| -> Result<(i32, String)> {
            let mut s = m.open(&Head { to: pc.name.clone(), op: "exec".into(), shell: "cmd".into(), cmd, ..Default::default() }).await?;
            let mut out = String::new();
            loop {
                match tokio::time::timeout(Duration::from_secs(700), read_frame(&mut s)).await?? {
                    (T_OUT | T_ERR, d) => out += &String::from_utf8_lossy(&d),
                    (T_EXIT, d) => return Ok((i32::from_le_bytes(d.try_into().unwrap_or_default()), out.replace('\u{feff}', "").trim().to_string())),
                    (T_FAIL, d) => bail!("{}", String::from_utf8_lossy(&d)),
                    _ => {}
                }
            }
        };
        let find = "powershell -NoProfile -NonInteractive -Command \"$h=$env:PCLINK_HOME;if(!$h){$h=$env:USERPROFILE+'\\.pclink'};$j=[IO.File]::ReadAllText($h+'\\server.json');(Get-Process -Id ([regex]::Match($j,'\\d+').Value)).Path\" < nul";
        let (_, exe) = run(find.into()).await?;
        if !exe.to_lowercase().ends_with(".exe") || exe.contains(['"', '\n', '%', '&']) {
            bail!("programme introuvable sur {} : {exe}", pc.name);
        }
        let (code, said) = run(format!("\"{exe}\" update")).await?;
        log(if code == 0 { "OK" } else { "WARN" }, format!("mise à jour de {} : {said}", pc.name));
        if code != 0 {
            bail!("mise à jour de {} impossible : {said}", pc.name);
        }
        let (_, out) = run(format!("\"{exe}\" next-code")).await?;
        let new = out.split_whitespace().find(|w| w.starts_with("pcl2_")).map(str::to_string);
        if new.is_none() {
            bail!("{} est à jour sur son disque, mais ne répond pas comme prévu : rien n'a été redémarré", pc.name);
        }
        run(format!("\"{exe}\" restart-soon")).await?;
        // Same secret, but reached another way from now on.
        let new = new.filter(|n| n != "pcl2_inchange");
        if new.is_some() && pc.name.eq_ignore_ascii_case(&c.info.lock().name.clone()) {
            // Unless it was closed meanwhile (a temporary session must not come back).
            if self.conns.lock().iter().any(|x| Arc::ptr_eq(x, &c)) && !*c.stop.borrow() {
                self.add(&new.unwrap(), &pc.name, c.want_drives, c.temp.load(Relaxed))?;
                let u = c.updating.lock().clone();
                let n = self.conns.lock().iter().find(|x| x.link.id() == c.link.id()).cloned();
                if let Some(n) = n.filter(|n| !Arc::ptr_eq(n, &c)) {
                    *n.updating.lock() = u;
                }
            }
        }
        Ok(format!("{} est mis à jour : il revient dans quelques secondes", pc.name))
    }

    async fn serve(self: Arc<Self>, s: TcpStream, token: String) -> Result<()> {
        let _ = s.set_nodelay(true);
        let mut s = BufReader::new(s);
        let r: Req = serde_json::from_str(&tokio::time::timeout(Duration::from_secs(5), read_line(&mut s)).await??)?;
        if !bool::from(subtle::ConstantTimeEq::ct_eq(r.token.as_bytes(), token.as_bytes())) {
            bail!("jeton refusé");
        }
        let a: Result<Value> = match r.op.as_str() {
            "open" => {
                let t = async {
                    let (c, h) = self.route(&r).await?;
                    c.mux(20).await?.open(&h).await
                }
                .await;
                match t {
                    Ok(mut t) => {
                        s.write_all(b"{}\n").await?;
                        let _ = tokio::io::copy_bidirectional_with_sizes(&mut s, &mut t, 64 * 1024, 64 * 1024).await;
                        return Ok(());
                    }
                    Err(e) => Err(e),
                }
            }
            "state" => Ok(json!(self.state())),
            // The caller keeps this connection open as long as it wants the PC: closing its window,
            // or a crash, ends the session and takes the drives away.
            "temp" => match self.add(&r.code, "", r.drives, true) {
                Ok(id) => {
                    s.write_all(format!("{}\n", json!({ "id": id })).as_bytes()).await?;
                    let _ = tokio::io::AsyncReadExt::read(&mut s, &mut [0u8; 1]).await;
                    let c = self.conns.lock().iter().find(|c| c.link.id() == id && c.temp.load(Relaxed)).cloned();
                    if let Some(c) = c {
                        log("INFO", format!("{} : session temporaire terminée", c.info.lock().name));
                        let a = self.clone();
                        tokio::task::spawn_blocking(move || a.drop_conn(&c)).await?;
                    }
                    return Ok(());
                }
                Err(e) => Err(e),
            },
            "add" => self.add(&r.code, &saved().iter().find(|s| s.code == r.code).map(|s| s.name.clone()).unwrap_or_default(), r.drives, false).map(|id| json!({ "id": id })),
            "remove" | "forget" => {
                let c = self.conns.lock().iter().find(|c| r.pc.is_empty() || c.link.id() == r.pc || c.info.lock().name.eq_ignore_ascii_case(&r.pc)).cloned();
                if let Some(c) = &c {
                    let (a, c) = (self.clone(), c.clone());
                    tokio::task::spawn_blocking(move || a.drop_conn(&c)).await?;
                }
                let mut v = saved();
                let hit = |s: &Saved| r.pc.is_empty() || s.name.eq_ignore_ascii_case(&r.pc) || Link::decode(&s.code).is_ok_and(|l| l.id() == r.pc);
                if r.op == "forget" { v.retain(|s| !hit(s)) } else { v.iter_mut().filter(|s| hit(s)).for_each(|s| s.on = false) }
                save_json("pcs.json", &v);
                Ok(json!({}))
            }
            "update" => {
                let u = self.update(&r.pc).await;
                if u.is_err() {
                    for c in self.conns.lock().iter() {
                        *c.updating.lock() = None;
                    }
                }
                u.map(|m| json!({ "message": m }))
            }
            "stop" => {
                self.stop.send_replace(true);
                Ok(json!({}))
            }
            _ => Ok(json!({"err": "opération inconnue"})),
        };
        let a = a.unwrap_or_else(|e| json!({ "err": format!("{e:#}") }));
        s.write_all(format!("{a}\n").as_bytes()).await?;
        s.shutdown().await?;
        Ok(())
    }
}

pub async fn run() -> Result<()> {
    if call(Req { op: "state".into(), ..Default::default() }).await.is_ok() {
        return Ok(()); // already running
    }
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let token = hex(&random::<32>());
    let ag = Arc::new(Agent { conns: Default::default(), mounting: Default::default(), stop: watch::channel(false).0 });
    for s in saved().into_iter().filter(|s| s.on) {
        let _ = ag.add(&s.code, &s.name, s.drives, false);
    }
    save_json("agent.json", &Door { pid: std::process::id(), port: l.local_addr()?.port(), token: token.clone() });
    std::thread::spawn(mount::clean_stale);
    crate::manage::remember_version();
    log("INFO", format!("PC-Link {VERSION} : agent prêt"));
    let mut stop = ag.stop.subscribe();
    loop {
        tokio::select! {
            r = l.accept() => if let Ok((s, _)) = r {
                let (a, t) = (ag.clone(), token.clone());
                tokio::spawn(async move { let _ = a.serve(s, t).await; });
            },
            _ = stop.wait_for(|s| *s) => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    let _ = std::fs::remove_file(state_dir().join("agent.json"));
    let conns = ag.conns.lock().clone();
    for c in conns {
        ag.drop_conn(&c);
    }
    log("INFO", "agent arrêté");
    tokio::time::sleep(Duration::from_millis(150)).await;
    Ok(())
}

// ------------------------------------------------------------------ callers

async fn door(mut r: Req) -> Result<BufReader<TcpStream>> {
    let d: Door = load_json("agent.json").context("agent arrêté")?;
    let s = tokio::time::timeout(Duration::from_secs(1), TcpStream::connect(("127.0.0.1", d.port))).await??;
    let _ = s.set_nodelay(true);
    r.token = d.token;
    let mut s = BufReader::new(s);
    let mut l = serde_json::to_vec(&r)?;
    l.push(b'\n');
    s.write_all(&l).await?;
    Ok(s)
}

/// One request to the running agent.
pub async fn call(r: Req) -> Result<Value> {
    let secs = if r.op == "update" { 720 } else { 20 };
    ask_for(door(r).await?, secs).await
}

/// The agent's state, without starting it (saved PCs are listed as disconnected).
pub async fn state() -> State {
    match call(Req { op: "state".into(), ..Default::default() }).await {
        Ok(v) => serde_json::from_value(v).unwrap_or_default(),
        Err(_) => State {
            links: saved()
                .into_iter()
                .filter_map(|s| Some(LinkInfo { id: Link::decode(&s.code).ok()?.id(), name: s.name, code: s.code, message: "déconnecté".into(), ..Default::default() }))
                .collect(),
            ..Default::default()
        },
    }
}

/// Connect a PC until the returned handle is dropped. Nothing is saved.
pub async fn temporary(code: &str) -> Result<(String, BoxIo)> {
    ensure().await?;
    let mut s = door(Req { op: "temp".into(), code: code.into(), drives: true, ..Default::default() }).await?;
    let v: Value = serde_json::from_str(&read_line(&mut s).await?)?;
    if let Some(e) = v["err"].as_str() {
        bail!("{e}");
    }
    Ok((v["id"].as_str().unwrap_or("").into(), Box::new(s)))
}

pub async fn ensure() -> Result<()> {
    if let Ok(v) = call(Req { op: "state".into(), ..Default::default() }).await {
        // Left running by an older PC-Link: it would not understand newer requests.
        if !crate::update::newer(VERSION, v["version"].as_str().unwrap_or("0")) {
            return Ok(());
        }
        log("INFO", "ancien PC-Link en arrière-plan : je le remplace");
        let _ = call(Req { op: "stop".into(), ..Default::default() }).await;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if call(Req { op: "state".into(), ..Default::default() }).await.is_err() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(400)).await; // drives are given back
    }
    crate::manage::spawn_background(&["agent"])?;
    for _ in 0..250 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if call(Req { op: "state".into(), ..Default::default() }).await.is_ok() {
            return Ok(());
        }
    }
    bail!("l'agent PC-Link ne démarre pas (voir pclink logs)")
}

/// Stream to a remote PC through the agent.
pub async fn open(pc: &str, head: Head) -> Result<BoxIo> {
    let cwd = std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    door_to(Req { pc: pc.into(), local_cwd: cwd, head, ..Default::default() }).await
}

/// In a folder of a drive, and only if that drive is still the one of `pc`.
pub async fn open_from(folder: &str, pc: &str, head: Head) -> Result<BoxIo> {
    door_to(Req { pc: pc.into(), local_cwd: folder.into(), on_drive: true, head, ..Default::default() }).await
}

async fn door_to(r: Req) -> Result<BoxIo> {
    ensure().await?;
    let mut s = door(Req { op: "open".into(), ..r }).await?;
    let v = parse(&read_line(&mut s).await?)?;
    if let Some(e) = v.get("err").and_then(|e| e.as_str()) {
        bail!("{e}");
    }
    Ok(Box::new(s))
}
