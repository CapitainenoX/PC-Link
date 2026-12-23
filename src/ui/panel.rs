//! The panel: a live dashboard and one page per subject. Everything runs in background processes,
//! so opening it is immediate and closing it changes nothing.

use super::*;
use crate::agent::{self, LinkInfo, Req};
use crate::common::*;
use crate::info::{Info, Meter};
use crate::server::{self, Access, Config, Status};
use crate::{ai, lan, manage, mount, update};
use anyhow::Result;
use crossterm::event::{self, Event, KeyEventKind, MouseButton, MouseEventKind};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

const PAGES: [&str; 8] = ["Accueil", "Partager ce PC", "Mes PC", "PC du réseau", "Journal", "Réglages", "Accès", "Infos"];

#[derive(Clone, Debug, PartialEq)]
enum Do {
    Page(usize),
    Terminal(String),
    // sharing
    CopyCode,
    FileCode,
    ShowCode,
    NewCode,
    ToggleTerm,
    AddDisk,
    Disk(usize),
    DropDisk(usize),
    Limit(usize),
    NoLimit(usize),
    Route,
    Group,
    Start,
    Stop,
    // remote PCs
    AddCode,
    AddTemp,
    Keep(String),
    Link(String),
    Connect(String),
    Disconnect(String),
    Forget(String),
    AskUpdate(String),
    UpdatePc(String),
    CopyText(String),
    Explore(char),
    // local network
    Scan,
    Pair(std::net::SocketAddr, String),
    // settings
    Install,
    Installation,
    AllowNetwork,
    AskUninstall,
    Uninstall,
    Auto,
    Setup,
    Prompt,
    Claude,
    ClaudeOn(Vec<String>),
    ClaudeOff,
    CheckUpdate,
    Update,
    // answers
    // accesses, here or on a PC we manage
    Manage(Option<String>),
    Access(String),
    NewAccess,
    NewLevel(String, bool, bool, bool),
    NewFolder(Box<Access>),
    Save(Box<Access>),
    AskAdmin(Box<Access>),
    AddFolder(Box<Access>),
    Folder(Box<Access>, usize),
    FolderLimit(Box<Access>, usize),
    Order(&'static str, String),
    AskMode,
    SetMode(Mode),
    /// Show the state of a PC (empty = this one).
    Look(String),
    Decide(u64, bool),
    Close,
    /// Forget the changes made here and not applied.
    Revert,
    /// The main code as it was before the last change.
    OldCode,
    Quit,
    /// The user was told what it does and said yes.
    Sure(Box<Do>),
}

/// What an action costs, asked before it is done.
struct Risk {
    title: String,
    text: Vec<String>,
    yes: String,
    /// Cannot be put back, or cuts people off: « OUI » must be typed.
    typed: bool,
}

/// How much the panel shows. Nothing stops working in a lower mode: it is only out of sight.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
enum Mode {
    Simple,
    Medium,
    Advanced,
}
impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Simple => "simple",
            Mode::Medium => "moyen",
            Mode::Advanced => "avancé",
        }
    }
    fn pages(self) -> &'static [usize] {
        match self {
            Mode::Simple => &[0, 1, 2, 5],
            Mode::Medium => &[0, 1, 2, 7, 3, 6, 5],
            Mode::Advanced => &[0, 1, 2, 7, 3, 4, 5, 6],
        }
    }
    fn load() -> Mode {
        load_json("panel.json").unwrap_or(Mode::Advanced)
    }
}

/// First mode in which an action is offered.
fn since(a: &Do) -> Mode {
    match a {
        Do::ShowCode | Do::FileCode | Do::NewCode | Do::AddTemp | Do::Page(3) | Do::Page(6) | Do::Setup | Do::Prompt | Do::CopyText(_) | Do::Manage(_) => Mode::Medium,
        Do::Route | Do::Group | Do::Claude => Mode::Advanced,
        _ => Mode::Simple,
    }
}

#[derive(Clone)]
struct Item {
    label: String,
    detail: String,
    act: Do,
}
fn it(label: impl Into<String>, detail: impl Into<String>, act: Do) -> Item {
    Item { label: label.into(), detail: detail.into(), act }
}

enum Pop {
    Menu { title: String, text: Vec<String>, items: Vec<Item>, sel: usize },
    Input { title: String, hint: String, input: Input, act: Do },
    /// Waiting for the other PC to approve.
    Number { name: String, number: String },
}

#[derive(Clone, Default, PartialEq)]
struct Snap {
    server: Option<Status>,
    agent: agent::State,
    logs: Vec<(String, String)>,
    installed: bool,
    auto: bool,
    claude: bool,
    /// The PC being managed, as it describes itself.
    far: Option<Result<Status, String>>,
}

enum Msg {
    Snap(Box<Snap>),
    Done(Result<String, String>),
    Found(Vec<lan::Found>),
    Number(String, String),
    Code(String, Result<String, String>),
    Update(Option<update::Release>, bool),
    Held(crate::transport::BoxIo),
    /// Done, with a code to copy when there is one.
    Info(String, Result<Info, String>),
    Access(Result<(String, Option<String>), String>),
}

struct App {
    rt: Handle,
    tx: Sender<Msg>,
    s: Snap,
    ready: bool,
    page: usize,
    sel: usize,
    cfg: Config,
    show: bool,
    pop: Option<Pop>,
    seen: Vec<u64>, // pairing requests already shown
    guard: Option<Instant>, // a key typed as a request pops up must not answer it
    busy: Option<String>,
    note: Option<(Instant, String, bool)>,
    found: Option<Vec<lan::Found>>,
    scanning: bool,
    update: Option<update::Release>,
    scroll: usize,
    go: Option<String>, // open the terminal screen on this PC
    hits: Vec<(Rect, bool, usize)>,
    /// Bytes per second received and sent, newest last.
    hist: VecDeque<(u64, u64)>,
    last: Option<(Instant, u64, u64)>,
    enter: Option<Instant>,
    /// Temporary PCs: dropped, so disconnected, when this window closes.
    held: Vec<crate::transport::BoxIo>,
    /// The dashboard, in place of the home page (F2).
    dash: bool,
    /// PC whose accesses are shown (None = this one); the poll reads it too.
    manage: std::sync::Arc<parking_lot::Mutex<Option<String>>>,
    /// Access whose menu opens again once its change is applied.
    again: Option<String>,
    /// Last configuration seen, to follow changes made elsewhere without losing edits made here.
    seen_cfg: Option<Config>,
    mode: Mode,
    /// PC whose state is shown (empty = this one), and whether the page is open: nothing is measured otherwise.
    look: std::sync::Arc<parking_lot::Mutex<(bool, String)>>,
    looked: Option<(String, Result<Info, String>)>,
    /// Latest published version.
    latest: Option<String>,
    /// PC just forgotten, (name, code), kept while this window is open in case it was a mistake.
    forgotten: Option<(String, String)>,
}

fn onoff(b: bool) -> &'static str {
    if b { "[x]" } else { "[ ]" }
}
fn dot(b: bool) -> &'static str {
    if b { "■" } else { "□" }
}

impl App {
    fn new(rt: Handle, tx: Sender<Msg>) -> App {
        App {
            rt,
            tx,
            s: Snap::default(),
            ready: false,
            page: 0,
            hist: VecDeque::new(),
            last: None,
            enter: None,
            held: vec![],
            dash: false,
            manage: Default::default(),
            again: None,
            seen_cfg: None,
            mode: Mode::load(),
            look: Default::default(),
            looked: None,
            latest: update::latest(),
            forgotten: None,
            sel: 0,
            cfg: Config { accesses: vec![], ..Config::load().unwrap_or_default() },
            show: false,
            pop: None,
            seen: vec![],
            guard: None,
            busy: None,
            note: None,
            found: None,
            scanning: false,
            update: None,
            scroll: 0,
            go: None,
            hits: vec![],
        }
    }

    fn say(&mut self, m: impl Into<String>, ok: bool) {
        self.note = Some((Instant::now(), m.into(), ok));
    }

    /// Slow work in the background; its result shows at the bottom.
    fn job(&mut self, what: &str, f: impl Future<Output = Result<String>> + Send + 'static) {
        // Slow PC, impatient fingers: starting the same thing twice would undo it.
        if let Some(b) = &self.busy {
            let m = format!("Patiente : {b} en cours");
            return self.say(m, true);
        }
        self.busy = Some(what.into());
        self.note = None;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let _ = tx.send(Msg::Done(f.await.map_err(|e| format!("{e:#}"))));
        });
    }

    fn agent(&mut self, what: &str, done: &'static str, start: bool, r: Req) {
        self.job(what, async move {
            if start {
                agent::ensure().await?;
            }
            if agent::call(r.clone()).await.is_err() && matches!(r.op.as_str(), "forget" | "remove") {
                agent::ensure().await?;
                agent::call(r).await?;
            }
            Ok(done.into())
        });
    }

    fn target(&self) -> Option<String> {
        self.manage.lock().clone()
    }

    /// The PC whose accesses are shown.
    fn view(&self) -> Option<&Status> {
        if self.target().is_some() { self.s.far.as_ref().and_then(|f| f.as_ref().ok()) } else { self.s.server.as_ref() }
    }

    fn access(&self, id: &str) -> Option<Access> {
        let s = self.view()?;
        if id.is_empty() { Some(s.cfg.main()) } else { s.accesses.iter().find(|a| a.access.id == id).map(|a| a.access.clone()) }
    }

    /// Send an order to the PC shown, then say what happened.
    fn order(&mut self, what: &str, op: &'static str, cmd: String, done: String) {
        if let Some(b) = &self.busy {
            let m = format!("Patiente : {b} en cours");
            return self.say(m, true);
        }
        self.busy = Some(what.into());
        self.note = None;
        let (tx, target) = (self.tx.clone(), self.target());
        self.rt.spawn(async move {
            let h = Head { op: op.into(), cmd, ..Default::default() };
            let r = async {
                match target {
                    Some(pc) => crate::transport::ask(agent::open(&pc, h).await?).await,
                    None => server::local(h).await,
                }
            }
            .await;
            let _ = tx.send(Msg::Access(r.map(|v| {
                // Only a code that did not exist before is worth taking the clipboard for.
                let fresh = done.ends_with("créé") || done.starts_with("Nouveau code");
                (done, v["code"].as_str().filter(|_| fresh).map(str::to_string))
            }).map_err(|e| format!("{e:#}"))));
        });
    }

    fn save_access(&mut self, a: Access) {
        self.pop = None;
        self.again = Some(a.id.clone());
        if a.id.is_empty() && a.name.is_empty() {
            // The main code lives in the general settings.
            let Some(s) = self.view() else { return };
            let c = Config { shares: a.shares, limits: a.limits, terminal: a.terminal, admin: a.admin, ..s.cfg.clone() };
            return self.order("enregistrement", "configure", serde_json::to_string(&c).unwrap_or_default(), "Code principal modifié".into());
        }
        let new = a.id.is_empty();
        let done = format!("Accès « {} » {}", a.name, if new { "créé" } else { "modifié" });
        if new {
            self.again = None;
        }
        self.order("enregistrement", "access", serde_json::json!({ "do": "save", "access": a }).to_string(), done);
    }

    fn access_menu(&mut self, id: &str) {
        let Some(a) = self.access(id) else { return };
        let main = id.is_empty();
        let info = self.view().and_then(|s| s.accesses.iter().find(|x| x.access.id == id).cloned());
        let code = if main { self.view().map(|s| s.code.clone()) } else { info.as_ref().map(|i| i.code.clone()) }.unwrap_or_default();
        let b = |a: &Access| Box::new(a.clone());
        let mut items = vec![];
        if !code.is_empty() {
            items.push(it("Copier ce code", "à donner à la personne", Do::CopyText(code)));
        }
        items.push(it(format!("{} Terminal", onoff(a.terminal)), "lancer des commandes sur ce PC", Do::Save(Box::new(Access { terminal: !a.terminal, ..a.clone() }))));
        items.push(it(format!("{} Gestion complète", onoff(a.admin)), "régler PC-Link à distance", if a.admin { Do::Save(Box::new(Access { admin: false, ..a.clone() })) } else { Do::AskAdmin(b(&a)) }));
        for (i, d) in a.shares.iter().enumerate() {
            let max = a.limits.get(d).map_or("sans limite".into(), |m| format!("max {m} Go"));
            items.push(it(format!("[x] {}", cut_left(d, 32)), max, Do::Folder(b(&a), i)));
        }
        items.push(it("[+] Ajouter un dossier", "", Do::AddFolder(b(&a))));
        if !main {
            items.push(it(if a.paused { "Réactiver" } else { "Mettre en pause" }, if a.paused { "" } else { "coupe l'accès sans le supprimer" }, Do::Save(Box::new(Access { paused: !a.paused, ..a.clone() }))));
            items.push(it("Changer son code", "l'ancien est refusé tout de suite", Do::Order("rotate", id.into())));
            items.push(it("Supprimer cet accès", "", Do::Order("delete", id.into())));
        }
        items.push(it("Retour", "", Do::Close));
        let mut text = vec![format!("Niveau : {}", a.level())];
        if a.terminal && !a.admin {
            text.push("Le terminal permet de tout faire avec ton compte Windows : à réserver aux personnes de confiance.".into());
        }
        self.pop = Some(Pop::Menu { title: if main { "Code principal".into() } else { a.name.clone() }, text, items, sel: 0 });
    }

    fn changed(&self) -> bool {
        self.s.server.as_ref().is_some_and(|s| Config { active: true, accesses: vec![], ..s.cfg.clone() } != Config { active: true, accesses: vec![], ..self.cfg.clone() })
    }

    fn route(&self) -> &'static str {
        match self.cfg.route.as_str() {
            "lan" => "réseau local seulement",
            "join" => "groupe d'un autre PC",
            "cloudflare" => "Internet par Cloudflare (secours, plus lent à démarrer)",
            _ => "Internet et réseau local",
        }
    }

    // -------------------------------------------------------- content

    fn info(&self) -> Vec<(String, String)> {
        let row = |a: &str, b: String| (a.to_string(), b);
        match self.page {
            0 => {
                let share = match &self.s.server {
                    Some(s) => format!("{} {}, {}", dot(s.online), s.message, s.cfg.roles()),
                    None => "□ arrêté".into(),
                };
                let on = self.s.agent.links.iter().filter(|l| l.online).map(|l| l.pcs.len().max(1)).sum::<usize>();
                let mut v = vec![row("Partage de ce PC", share), row("PC connectés", if on == 0 { "□ aucun".into() } else { format!("■ {on}") })];
                let d: Vec<String> = self.s.agent.links.iter().flat_map(|l| l.drives.iter()).filter_map(|d| Some(format!("{}: {} ({})", d.letter?, d.name, d.pc))).collect();
                if !d.is_empty() {
                    v.push(row("Disques", d.join(" · ")));
                }
                v
            }
            1 => match &self.s.server {
                Some(s) => {
                    let mut v = vec![row("État", format!("{} {}, depuis {}", dot(s.online), s.message, human_time(now().saturating_sub(s.started))))];
                    if s.cfg.route != "join" {
                        v.push(row("Code", if s.code.is_empty() { "arrive dès que l'adresse est prête".into() } else if self.show { s.code.clone() } else { format!("{}…  (caché)", &s.code[..12]) }));
                    }
                    if !s.clients.is_empty() {
                        v.push(row("Connectés", s.clients.join(", ")));
                    }
                    for p in s.pcs.iter().skip(1) {
                        v.push(row("PC du groupe", format!("{} : {}", p.name, p.roles())));
                    }
                    v
                }
                None => vec![row("État", "□ arrêté. Coche ce que tu partages, puis « Démarrer ».".into())],
            },
            2 => vec![],
            6 => {
                let who = self.target();
                let mut v = vec![row("PC", who.clone().unwrap_or_else(|| format!("{} (celui-ci)", host_name())))];
                match (&who, &self.s.far, &self.s.server) {
                    (Some(_), None, _) => v.push(row("État", "connexion…".into())),
                    (Some(_), Some(Err(e)), _) => v.push(row("État", e.clone())),
                    (Some(_), Some(Ok(s)), _) | (None, _, Some(s)) => v.push(row("État", format!("{} {}", dot(s.online), s.message))),
                    _ => v.push(row("État", "□ rien n'est partagé".into())),
                }
                v
            }
            3 => vec![row("À quoi ça sert", "voir les PC de ton Wi-Fi qui ont PC-Link ouvert, et récupérer leur code sans rien recopier.".into())],
            5 => {
                let i = if self.s.installed { format!("■ installé dans {}", manage::install_dir().display()) } else { "□ pas installé : tu l'utilises depuis son fichier".into() };
                let state = match (&self.latest, &self.update) {
                    _ if update::DONE.load(std::sync::atomic::Ordering::Relaxed) => "nouvelle version installée : ferme et rouvre PC-Link".into(),
                    (_, Some(u)) => format!("la {} est disponible", u.version),
                    (Some(_), None) => "à jour".into(),
                    _ => "dernière version inconnue (pas d'accès à GitHub)".into(),
                };
                vec![row("Version", format!("PC-Link {VERSION}, {state}")), row("Installation", i), row("Démarrage auto", format!("{} {}", dot(self.s.auto), if self.s.auto { "activé" } else { "désactivé" }))]
            }
            7 => {
                let pc = self.look.lock().1.clone();
                let known = self.online().find(|(_, p)| p.name == pc);
                let mut v = match &self.looked {
                    Some((_, Ok(i))) => info_rows(i),
                    // A PC-Link before 0.4.3: show what it does tell.
                    Some((_, Err(e))) => match known {
                        Some((_, p)) if e.contains("inconnue") => {
                            let mut v = info_rows(&Info { name: p.name.clone(), os: p.os.clone(), version: p.version.clone(), cpu: p.cpu, mem_used: p.mem_used, mem_total: p.mem_total, ..Default::default() });
                            v.push(row("Le reste", "disques, réseau, programmes : après la mise à jour de PC-Link sur ce PC".into()));
                            v
                        }
                        _ => vec![row("PC", pc.clone()), row("État", e.clone())],
                    },
                    None => vec![row("PC", if pc.is_empty() { host_name() } else { pc.clone() }), row("État", "mesure en cours…".into())],
                };
                if let Some((l, _)) = known {
                    v.insert(1.min(v.len()), row("Liaison", format!("{}, {} ms", l.route, l.ms)));
                }
                v
            }
            _ => vec![],
        }
    }

    fn online(&self) -> impl Iterator<Item = (&LinkInfo, &Pc)> {
        self.s.agent.links.iter().filter(|l| l.online).flat_map(|l| l.pcs.iter().map(move |p| (l, p)))
    }

    /// PCs that run an older PC-Link than the published one, and that this code may update.
    fn updates(&self) -> Vec<Item> {
        let to = self.latest.clone().unwrap_or(VERSION.into());
        self.online().filter(|(l, p)| l.updating.is_empty() && (p.terminal || p.admin) && update::behind(&p.version, self.latest.as_deref())).map(|(_, p)| it(format!("Mettre à jour PC-Link sur {}", p.name), format!("{} -> {to}", p.version), Do::AskUpdate(p.name.clone()))).collect()
    }

    fn items(&self) -> Vec<Item> {
        let mut v = vec![];
        match self.page {
            0 => {
                if let Some(u) = &self.update {
                    v.push(it("Mettre à jour PC-Link sur ce PC", format!("{VERSION} -> {}", u.version), Do::Update));
                }
                v.extend(self.updates());
                if self.s.agent.links.iter().any(|l| l.online && l.pcs.iter().any(|p| p.terminal)) {
                    v.push(it("Ouvrir le terminal", "sur le PC connecté", Do::Terminal(String::new())));
                }
                match &self.s.server {
                    Some(s) if !s.code.is_empty() => v.push(it("Copier le code de ce PC", "à donner à l'autre PC", Do::CopyCode)),
                    Some(_) => v.push(it("Voir le partage en cours", "le code arrive", Do::Page(1))),
                    None => v.push(it("Partager ce PC", "fichiers, terminal, ou les deux", Do::Page(1))),
                }
                v.push(it("Me connecter avec un code", "le PC est gardé et se reconnecte tout seul", Do::AddCode));
                v.push(it("Session temporaire", "connecté jusqu'à la fermeture de cette fenêtre", Do::AddTemp));
                v.push(it("Récupérer le code d'un PC du réseau", "par le Wi-Fi, sans rien recopier", Do::Page(3)));
                if !self.s.installed {
                    v.push(it("Installer PC-Link sur ce PC", "puis « pclink » marche partout", Do::Install));
                }
            }
            1 => {
                if let Some(s) = &self.s.server {
                    if !s.code.is_empty() {
                        v.push(it("Copier le code", "", Do::CopyCode));
                        v.push(it("Mettre le code dans un fichier TXT", "sur le Bureau ; supprime-le ensuite, il ouvre ce PC", Do::FileCode));
                        v.push(it(if self.show { "Cacher le code" } else { "Afficher le code" }, "", Do::ShowCode));
                        v.push(it("Changer le code", "l'ancien est refusé, même pour les PC du groupe", Do::NewCode));
                        if s.undo > 0 {
                            v.push(it("Remettre l'ancien code", format!("changé par erreur ? encore {} min", s.undo.div_ceil(60)), Do::OldCode));
                        }
                    }
                }
                v.push(it(format!("{} Terminal", onoff(self.cfg.terminal)), "l'autre PC peut lancer des commandes ici", Do::ToggleTerm));
                for (i, d) in self.cfg.shares.iter().enumerate() {
                    let max = self.cfg.limits.get(d).copied().unwrap_or(0.0);
                    let free = crate::quota::free_space(std::path::Path::new(d)).0;
                    let what = match max {
                        0.0 => format!("{} libres, sans limite", human_bytes(free)),
                        m if (m * (1u64 << 30) as f64) as u64 > free => format!("max {m} Go, mais il ne reste que {}", human_bytes(free)),
                        m => format!("max {m} Go sur {} libres", human_bytes(free)),
                    };
                    v.push(it(format!("[x] {}", cut_left(d, 34)), what, Do::Disk(i)));
                }
                v.push(it("[+] Ajouter un dossier ou un disque", "chacun devient un lecteur chez l'autre", Do::AddDisk));
                v.push(it("Connexion", self.route(), Do::Route));
                if self.cfg.route == "join" {
                    v.push(it("Code du groupe", if self.cfg.join.is_empty() { "à coller" } else { "à remplacer si le PC principal a changé le sien" }, Do::Group));
                }
                match (&self.s.server, self.changed()) {
                    (None, _) => v.push(it("Démarrer", "continue même si tu fermes cette fenêtre", Do::Start)),
                    (Some(_), true) => {
                        v.push(it("Appliquer les changements", if self.s.server.as_ref().is_some_and(|s| s.cfg.route == self.cfg.route && s.cfg.join == self.cfg.join) { "tout de suite, les terminaux restent ouverts" } else { "le partage redémarre" }, Do::Start));
                        v.push(it("Annuler les changements", "revenir à ce qui est actif", Do::Revert));
                    }
                    _ => {}
                }
                if self.s.server.is_some() {
                    v.push(it("Donner accès à d'autres personnes", "chacune son code, ses dossiers et ses droits", Do::Page(6)));
                    v.push(it("Arrêter le partage", "", Do::Stop));
                }
            }
            2 => {
                for l in &self.s.agent.links {
                    // Role, open terminals and drives of one PC.
                    let what = |p: &Pc| {
                        let d: Vec<String> = l.drives.iter().filter(|d| d.pc == p.name).map(|d| match d.letter { Some(c) => format!("{c}: {}", d.name), None => format!("{} ({})", d.name, d.error) }).collect();
                        let mut w = p.roles().to_string();
                        if !p.terms.is_empty() {
                            w += &format!(", {} ouvert(s)", p.terms.len());
                        }
                        if !d.is_empty() {
                            w += &format!("   {}", d.join("  "));
                        }
                        w
                    };
                    let detail = match (l.online, &l.pcs[..]) {
                        _ if !l.updating.is_empty() => format!("{} : {}", l.updating, l.message),
                        (true, [one]) => format!("{} ms   {}", l.ms, what(one)),
                        (true, _) => format!("{}, {} ms", l.message, l.ms),
                        _ => l.message.clone(),
                    };
                    v.push(it(format!("{} {}", dot(l.online), l.name), detail, Do::Link(l.id.clone())));
                    for (i, p) in l.pcs.iter().enumerate().filter(|_| l.online && l.pcs.len() > 1) {
                        v.push(it(format!("   {} {}", if i + 1 == l.pcs.len() { "└" } else { "├" }, p.name), what(p), if p.terminal { Do::Terminal(p.name.clone()) } else { Do::Link(l.id.clone()) }));
                    }
                }
                if let Some((name, code)) = self.forgotten.as_ref().filter(|f| !self.s.agent.links.iter().any(|l| l.code == f.1)) {
                    v.push(it(format!("Remettre {name}"), "oublié par erreur ?", Do::Connect(code.clone())));
                }
                v.push(it("[+] Ajouter un PC avec son code", "gardé, se reconnecte tout seul", Do::AddCode));
                v.push(it("[+] Session temporaire", "jusqu'à la fermeture de cette fenêtre", Do::AddTemp));
            }
            3 => {
                for f in self.found.iter().flatten() {
                    if let Some(a) = f.addr {
                        v.push(it(f.name.clone(), format!("{}   Entrée pour demander son code", a.ip()), Do::Pair(a, f.name.clone())));
                    }
                }
                v.push(it(if self.scanning { "Recherche en cours…" } else { "Chercher à nouveau" }, "l'autre PC doit être en train de partager", Do::Scan));
            }
            5 => {
                v.push(it("Installation", if self.s.installed { "installé : vérifier, réparer, désinstaller" } else { "version portable : vérifier, installer sur ce PC" }, Do::Installation));
                if cfg!(windows) {
                    v.push(it(format!("{} Démarrage automatique", onoff(self.s.auto)), "partage et connexions reviennent à l'ouverture de session", Do::Auto));
                    v.push(it("Optimiser Windows (admin)", "fichiers de plus de 50 Mo, pare-feu du réseau local", Do::Setup));
                }
                v.push(it("Affichage", format!("mode {} : simple, moyen ou avancé", self.mode.name()), Do::AskMode));
                v.push(it("Copier le prompt pour une IA", "lui explique PC-Link et tes PC : colle-le dans la conversation", Do::Prompt));
                v.push(it(format!("{} Claude Code en mode auto", onoff(self.s.claude)), if self.s.claude { "réglé : Entrée pour mettre à jour ou retirer" } else { "le régler pour qu'il puisse travailler sur tes PC" }, Do::Claude));
                match (&self.update, &self.latest) {
                    (Some(u), _) => v.push(it("Mettre à jour PC-Link sur ce PC", format!("{VERSION} -> {}", u.version), Do::Update)),
                    // Checked every hour by itself: a button only when that did not work.
                    (None, None) => v.push(it("Chercher une mise à jour", "", Do::CheckUpdate)),
                    _ => {}
                }
            }
            6 => {
                if let Some(s) = self.view() {
                    v.push(it("■ Code principal", describe(&s.cfg.main(), None), Do::Access(String::new())));
                    for a in &s.accesses {
                        v.push(it(format!("{} {}", dot(!a.access.paused), a.access.name), describe(&a.access, Some(a.connected)), Do::Access(a.access.id.clone())));
                    }
                    v.push(it("[+] Nouvel accès", "un code pour une autre personne, avec ses propres droits", Do::NewAccess));
                } else if self.target().is_none() {
                    v.push(it("Partager ce PC d'abord", "les accès se créent une fois le partage démarré", Do::Page(1)));
                }
                if self.target().is_some() {
                    v.push(it("< Revenir à ce PC", "", Do::Manage(None)));
                }
                for p in self.s.agent.links.iter().filter(|l| l.online).flat_map(|l| &l.pcs).filter(|p| p.admin && Some(&p.name) != self.target().as_ref()) {
                    v.push(it(format!("> Gérer {}", p.name), "ses accès et son code principal", Do::Manage(Some(p.name.clone()))));
                }
            }
            7 => {
                let on = self.look.lock().1.clone();
                v.push(it(format!("{} {}", dot(on.is_empty()), host_name()), "ce PC", Do::Look(String::new())));
                for (_, p) in self.online() {
                    v.push(it(format!("{} {}", dot(on == p.name), p.name), format!("processeur {:.0} %, mémoire {:.0} %", p.cpu, 100.0 * p.mem_used as f64 / p.mem_total.max(1) as f64), Do::Look(p.name.clone())));
                }
                v.extend(self.updates());
            }
            _ => {}
        }
        // A setting that is in use stays visible, whatever the mode.
        let special = self.page == 1 && self.cfg.route != "internet";
        v.retain(|i| since(&i.act) <= self.mode || (special && matches!(i.act, Do::Route | Do::Group)));
        v
    }

    // -------------------------------------------------------- actions

    /// Nothing that cuts, removes or gives rights happens on a single key.
    fn risk(&self, a: &Do) -> Option<Risk> {
        let risk = |title: &str, text: Vec<String>, yes: &str, typed: bool| Some(Risk { title: title.into(), text, yes: yes.into(), typed });
        let cut_off = || match self.s.server.as_ref().map(|s| &s.clients[..]) {
            None | Some([]) => "Personne n'est connecté en ce moment.".to_string(),
            Some(c) => format!("Connecté(s) en ce moment : {}.", c.join(", ")),
        };
        let link = |id: &String| self.s.agent.links.iter().find(|l| l.id == *id);
        match a {
            Do::NewCode => risk("Changer le code de ce PC ?", vec!["L'ancien code ne marchera plus : tous les PC qui l'utilisent sont coupés, et il faudra leur donner le nouveau.".into(), cut_off(), "Tu pourras remettre l'ancien pendant 10 minutes, sur ce PC.".into()], "", true),
            Do::OldCode => risk("Remettre l'ancien code ?", vec!["Le nouveau code ne marchera plus. Les PC qui ont l'ancien se reconnectent tout seuls.".into(), "Ne le fais pas si tu as changé le code parce que quelqu'un l'avait.".into()], "Remettre l'ancien code", false),
            Do::Stop => risk("Arrêter le partage ?", vec!["Les autres PC perdent les disques et les terminaux de ce PC, avec ce qui tourne dans les terminaux ouverts par PC-Link.".into(), cut_off(), "Si tu es à distance, tu ne pourras pas le redémarrer d'ici. Le code reste le même.".into()], "Arrêter", false),
            Do::Start if self.s.server.is_some() => {
                let (loss, all) = self.changes();
                if loss { risk("Appliquer ces changements ?", all, "Appliquer", false) } else { None }
            }
            Do::Disconnect(id) => {
                let l = link(id)?;
                let d: Vec<String> = l.drives.iter().filter_map(|d| d.letter).map(|c| format!("{c}:")).collect();
                risk(&format!("Déconnecter {} ?", l.name), vec![if d.is_empty() { "Ce PC ne sera plus accessible d'ici tant que tu ne le reconnectes pas.".into() } else { format!("Le(s) disque(s) {} disparaissent : enregistre d'abord les fichiers ouverts dessus.", d.join(" ")) }, "Son code est gardé : « Connecter » le fait revenir.".into()], "Déconnecter", false)
            }
            Do::Forget(id) => {
                let l = link(id)?;
                risk(&format!("Oublier {} ?", l.name), vec!["Son code est effacé de ce PC et ses disques sont retirés. Pour y revenir, il faudra de nouveau son code.".into(), "Si tu ne l'as pas ailleurs, copie-le d'abord.".into()], "", true)
            }
            Do::Order("rotate", id) => risk(&format!("Changer le code de « {} » ?", self.access(id)?.name), vec!["L'ancien est refusé tout de suite, et ne peut pas revenir : il faudra donner le nouveau à la personne.".into()], "", true),
            Do::Order("delete", id) => risk(&format!("Supprimer « {} » ?", self.access(id)?.name), vec!["Son code cesse de marcher et ses connexions sont coupées tout de suite. Ce code ne pourra pas revenir.".into(), "Pour couper seulement un moment : « Mettre en pause ».".into()], "", true),
            Do::Save(n) => {
                let o = if n.id.is_empty() && !n.name.is_empty() { return None } else { self.access(&n.id)? };
                let who = if n.id.is_empty() { "le code principal".to_string() } else { format!("« {} »", n.name) };
                let mut t = vec![];
                if o.terminal && !n.terminal {
                    t.push("Plus de terminal : plus de commandes ni de programmes lancés à distance avec ce code.".to_string());
                }
                if !o.terminal && n.terminal {
                    t.push("Terminal activé : ce code pourra lancer n'importe quelle commande avec ton compte Windows.".into());
                }
                if o.admin && !n.admin {
                    t.push("Plus de gestion : ce code ne pourra plus régler PC-Link à distance.".into());
                }
                if !o.paused && n.paused {
                    t.push("En pause : ses connexions sont coupées jusqu'à ce que tu le réactives.".into());
                }
                t.extend(o.shares.iter().filter(|d| !n.shares.contains(d)).map(|d| format!("Dossier retiré : {} (rien n'est effacé dedans).", cut_left(d, 40))));
                if t.is_empty() { None } else { risk(&format!("Modifier {who} ?"), t, "Oui, modifier", false) }
            }
            Do::Auto if self.s.auto => risk("Désactiver le démarrage automatique ?", vec!["Après un redémarrage de ce PC, il ne sera plus joignable et tes disques ne reviendront pas, tant que PC-Link n'est pas rouvert à la main.".into()], "Désactiver", false),
            Do::ClaudeOff => risk("Retirer le réglage de Claude ?", vec!["Claude te redemandera ton accord à chaque commande sur tes PC.".into()], "Retirer", false),
            Do::Quit => {
                let mut t = vec![];
                if !self.held.is_empty() {
                    t.push("Une session temporaire est ouverte : elle se ferme avec cette fenêtre, et ses disques sont retirés.".to_string());
                }
                if self.changed() {
                    t.push("Des changements du partage ne sont pas appliqués : ils seront perdus.".into());
                }
                if t.is_empty() { None } else { risk("Fermer PC-Link ?", t, "Fermer", false) }
            }
            _ => None,
        }
    }

    /// What « Appliquer » would do, and whether something is lost or opened by it.
    fn changes(&self) -> (bool, Vec<String>) {
        let Some(old) = self.s.server.as_ref().map(|s| &s.cfg) else { return (false, vec![]) };
        let (new, mut loss, mut v) = (&self.cfg, false, vec![]);
        if old.terminal != new.terminal {
            loss = true;
            v.push(if new.terminal { "Terminal ACTIVÉ : les autres PC pourront lancer n'importe quelle commande ici.".to_string() } else { "Terminal DÉSACTIVÉ : plus de commandes ni de terminaux sur ce PC à distance.".into() });
        }
        for d in old.shares.iter().filter(|d| !new.shares.contains(d)) {
            loss = true;
            v.push(format!("Dossier retiré : {} (rien n'est effacé dedans).", cut_left(d, 40)));
        }
        for d in new.shares.iter().filter(|d| !old.shares.contains(d)) {
            v.push(format!("Dossier ajouté : {}", cut_left(d, 40)));
        }
        if old.route != new.route || old.join != new.join {
            loss = true;
            v.push(format!("Connexion : {}. Le partage redémarre, les terminaux ouverts se ferment et les autres PC peuvent avoir besoin d'un nouveau code.", self.route()));
        }
        if self.s.server.as_ref().is_some_and(|s| s.version != VERSION) && !v.is_empty() {
            loss = true;
            v.push("Le partage passe à cette version de PC-Link : il redémarre, les terminaux ouverts se ferment.".into());
        }
        (loss, v)
    }

    fn act(&mut self, a: Do) -> bool {
        let Some(r) = self.risk(&a) else { return self.run(a) };
        // The key or the double click that brought this must not answer it (« OUI » is not typed by accident).
        self.guard = (!r.typed).then(Instant::now);
        self.pop = Some(if r.typed {
            Pop::Input { title: r.title, hint: format!("{}\n \nTape OUI pour confirmer, Échap pour annuler.", r.text.join("\n")), input: Input::default(), act: Do::Sure(Box::new(a)) }
        } else {
            Pop::Menu { title: r.title, text: r.text, items: vec![it("Annuler", "ne rien changer", Do::Close), it(r.yes, "", Do::Sure(Box::new(a)))], sel: 0 }
        });
        false
    }

    fn run(&mut self, a: Do) -> bool {
        match a {
            Do::Close => self.pop = None,
            Do::Sure(a) => {
                self.pop = None;
                return self.run(*a);
            }
            Do::Quit => return true,
            Do::Revert => {
                if let Some(s) = &self.s.server {
                    self.cfg = s.cfg.clone();
                    self.say("Rien n'a été changé", true);
                }
            }
            Do::OldCode => self.job("retour à l'ancien code", async {
                server::local(Head { op: "unrotate".into(), ..Default::default() }).await?;
                Ok("Ancien code remis : les PC qui l'avaient se reconnectent".into())
            }),
            Do::Page(p) => self.goto(p),
            Do::Terminal(p) => self.go = Some(p),
            Do::CopyCode => {
                let c = self.s.server.as_ref().map(|s| s.code.clone()).unwrap_or_default();
                if copy(&c) { self.say("Code copié. Colle-le sur l'autre PC : « Me connecter avec un code »", true) } else { self.file_code("Copie impossible. ") }
            }
            Do::FileCode => self.file_code(""),
            Do::CopyText(t) => {
                let ok = copy(&t);
                self.pop = None;
                self.say(if ok { "Code copié" } else { "Copie impossible" }, ok);
            }
            Do::ShowCode => self.show = !self.show,
            Do::NewCode => self.job("changement du code", async {
                let v = server::local(Head { op: "rotate".into(), ..Default::default() }).await?;
                let c = v["code"].as_str().unwrap_or("").to_string();
                let _ = std::fs::remove_file(manage::code_file()); // the old code in it is dead
                Ok(if copy(&c) { "Nouveau code actif et copié. Une erreur ? L'ancien peut revenir pendant 10 minutes" } else { "Nouveau code actif. Une erreur ? L'ancien peut revenir pendant 10 minutes" }.into())
            }),
            Do::ToggleTerm => self.cfg.terminal = !self.cfg.terminal,
            Do::Disk(i) => {
                if let Some(d) = self.cfg.shares.get(i).cloned() {
                    let (free, total) = crate::quota::free_space(std::path::Path::new(&d));
                    self.pop = Some(Pop::Menu {
                        title: cut_left(&d, 50),
                        text: vec![format!("{} libres sur {}", human_bytes(free), human_bytes(total)), "La limite est ce que les autres peuvent ajouter ici, en tout.".into()],
                        items: vec![it("Fixer une limite en Go", "", Do::Limit(i)), it("Sans limite", "", Do::NoLimit(i)), it("Ne plus partager ce dossier", "", Do::DropDisk(i)), it("Retour", "", Do::Close)],
                        sel: 0,
                    });
                }
            }
            Do::Limit(i) => self.pop = Some(Pop::Input { title: "Limite en Go".into(), hint: "Le plus que les autres peuvent ajouter dans ce dossier. S'il reste moins de place sur le disque, c'est la place réelle qui compte.".into(), input: Input::default(), act: Do::Limit(i) }),
            Do::NoLimit(i) => {
                self.pop = None;
                if let Some(d) = self.cfg.shares.get(i).cloned() {
                    self.cfg.set_limit(&d, 0.0);
                }
            }
            Do::DropDisk(i) => {
                self.pop = None;
                if i < self.cfg.shares.len() {
                    self.cfg.shares.remove(i);
                }
            }
            Do::AddDisk => {
                let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
                self.pop = Some(Pop::Input { title: "Dossier à partager".into(), hint: "Un dossier (D:\\projets), un disque entier (E:\\) ou un partage réseau (\\\\PC\\dossier).".into(), input: Input::new(&cwd), act: Do::AddDisk })
            }
            Do::Route => {
                self.cfg.route = match self.cfg.route.as_str() { "internet" => "lan", "lan" => "cloudflare", "cloudflare" => "join", _ => "internet" }.into();
            }
            Do::Start => {
                if self.cfg.route == "join" && Link::decode(&self.cfg.join).is_err() {
                    return self.act(Do::Group);
                }
                // Same way to connect: the running share takes the new settings without restarting.
                if self.s.server.as_ref().is_some_and(|s| s.cfg.route == self.cfg.route && s.cfg.join == self.cfg.join && s.version == VERSION) {
                    let cmd = serde_json::to_string(&Config { accesses: vec![], ..self.cfg.clone() }).unwrap_or_default();
                    self.job("enregistrement", async move {
                        server::local(Head { op: "configure".into(), cmd, ..Default::default() }).await?;
                        Ok("Changements appliqués".into())
                    });
                    return false;
                }
                let c = self.cfg.clone();
                self.job("démarrage du partage", async move { manage::start_server(c).await.map(|_| "Partage démarré. Tu peux fermer cette fenêtre".into()) });
            }
            Do::Group => {
                self.pop = Some(Pop::Input { title: "Rejoindre un groupe".into(), hint: "Colle le code du PC principal. Les deux PC seront ensuite accessibles avec ce seul code.".into(), input: Input::default(), act: Do::Start });
            }
            Do::Stop => self.job("arrêt", async {
                manage::stop_server().await;
                Ok("Partage arrêté".into())
            }),
            Do::AddCode => self.pop = Some(Pop::Input { title: "Me connecter".into(), hint: "Colle le code de l'autre PC (Ctrl+V). Plusieurs codes : sépare-les par un espace.".into(), input: Input::default(), act: Do::AddCode }),
            Do::AddTemp => self.pop = Some(Pop::Input { title: "Session temporaire".into(), hint: "Colle le code. Rien n'est enregistré : le PC et ses disques se déconnectent quand tu fermes cette fenêtre.".into(), input: Input::default(), act: Do::AddTemp }),
            Do::Keep(code) => {
                self.pop = None;
                self.agent("enregistrement", "PC gardé : il se reconnectera tout seul", true, Req { op: "add".into(), code, drives: true, ..Default::default() });
            }
            Do::Link(id) => {
                if let Some(l) = self.s.agent.links.iter().find(|l| l.id == id).cloned() {
                    self.link_menu(&l);
                }
            }
            Do::Connect(code) => {
                self.pop = None;
                self.forgotten.take_if(|f| f.1 == code);
                self.goto(2);
                self.agent("connexion", "Connexion lancée", true, Req { op: "add".into(), code, drives: true, ..Default::default() });
            }
            Do::Disconnect(id) => {
                self.pop = None;
                self.agent("déconnexion", "Déconnecté, ses disques sont retirés", false, Req { op: "remove".into(), pc: id, ..Default::default() });
            }
            Do::Forget(id) => {
                self.pop = None;
                self.forgotten = self.s.agent.links.iter().find(|l| l.id == id).map(|l| (l.name.clone(), l.code.clone()));
                self.agent("suppression", "PC oublié. Une erreur ? « Remettre » est dans Mes PC tant que cette fenêtre est ouverte", false, Req { op: "forget".into(), pc: id, ..Default::default() });
            }
            Do::AskUpdate(pc) => {
                let open = self.s.agent.links.iter().flat_map(|l| &l.pcs).find(|p| p.name == pc).map_or(0, |p| p.terms.iter().filter(|t| !t.foreign).count());
                let mut text = vec![format!("{pc} va chercher la nouvelle version et redémarrer PC-Link. Il est indisponible une à deux minutes, puis revient tout seul. Son code ne change pas.")];
                if open > 0 {
                    text.push(format!("Attention : {open} terminal(aux) ouvert(s) avec PC-Link là-bas vont se fermer, avec ce qui tourne dedans."));
                }
                self.pop = Some(Pop::Menu { title: "Mise à jour à distance".into(), text, items: vec![it("Mettre à jour maintenant", "", Do::UpdatePc(pc)), it("Annuler", "", Do::Close)], sel: usize::from(open > 0) });
            }
            Do::UpdatePc(pc) => {
                self.pop = None;
                self.job(&format!("mise à jour de {pc}"), async move {
                    let v = agent::call(Req { op: "update".into(), pc, ..Default::default() }).await?;
                    Ok(v["message"].as_str().unwrap_or("fait").to_string())
                });
            }
            Do::Explore(l) => {
                self.pop = None;
                mount::open_explorer(l);
            }
            Do::Scan => self.scan(),
            Do::Pair(addr, name) => {
                self.busy = Some(format!("demande à {name}"));
                self.note = None;
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    let (t2, n2) = (tx.clone(), name.clone());
                    let r = lan::request_code(addr, move |n| {
                        let _ = t2.send(Msg::Number(n2, n));
                    })
                    .await;
                    let _ = tx.send(Msg::Code(name, r.map_err(|e| format!("{e:#}"))));
                });
            }
            Do::Look(pc) => {
                self.pop = None;
                if self.look.lock().1 != pc {
                    self.looked = None;
                }
                self.look.lock().1 = pc;
                let sel = if self.page == 7 { self.sel } else { 0 };
                self.goto(7);
                self.sel = sel;
            }
            Do::AskMode => {
                let row = |m: Mode, d: &str| it(format!("{} Mode {}", if m == self.mode { "[x]" } else { "[ ]" }, m.name()), d, Do::SetMode(m));
                self.pop = Some(Pop::Menu {
                    title: "Affichage".into(),
                    text: vec!["Change seulement ce qui est montré. Tout ce qui est réglé continue de marcher.".into()],
                    items: vec![row(Mode::Simple, "partager, se connecter"), row(Mode::Medium, "+ accès, réseau, tableau de bord"), row(Mode::Advanced, "tout"), it("Retour", "", Do::Close)],
                    sel: self.mode as usize,
                });
            }
            Do::SetMode(m) => {
                self.pop = None;
                self.mode = m;
                save_json("panel.json", &m);
                if m == Mode::Simple {
                    self.dash = false;
                }
                self.goto(5);
                self.say(format!("Mode {}", m.name()), true);
            }
            Do::Manage(pc) => {
                self.pop = None;
                *self.manage.lock() = pc;
                self.s.far = None;
                self.goto(6);
            }
            Do::Access(id) => self.access_menu(&id),
            Do::NewAccess => self.pop = Some(Pop::Input { title: "Nouvel accès".into(), hint: "À qui donnes-tu ce code ? Par exemple : Paul, ou équipe build.".into(), input: Input::default(), act: Do::NewAccess }),
            Do::NewLevel(name, files, terminal, admin) => {
                let a = Access { name, terminal, admin, ..Default::default() };
                if files { return self.act(Do::NewFolder(Box::new(a))) }
                if admin { return self.act(Do::AskAdmin(Box::new(Access { admin: false, ..a }))) }
                self.save_access(a);
            }
            Do::NewFolder(a) | Do::AddFolder(a) => self.pop = Some(Pop::Input { title: format!("Dossier pour {}", if a.name.is_empty() { "le code principal" } else { &a.name }), hint: format!("Chemin sur {} : un dossier (D:\\projets) ou un disque entier (E:\\).", self.target().unwrap_or("ce PC".into())), input: Input::default(), act: Do::AddFolder(a) }),
            Do::Save(a) => self.save_access(*a),
            Do::AskAdmin(a) => {
                let yes = Box::new(Access { admin: true, ..(*a).clone() });
                self.pop = Some(Pop::Menu {
                    title: "Gestion complète".into(),
                    text: vec!["Ce code pourra créer, voir et couper tous les accès de ce PC, choisir les dossiers partagés, activer le terminal et mettre PC-Link à jour.".into(), String::new(), "Autant dire : le contrôle total. Réserve-le à toi-même.".into()],
                    items: vec![it("Donner la gestion complète", "", Do::Save(yes)), it("Annuler", "", if a.id.is_empty() && !a.name.is_empty() { Do::Close } else { Do::Access(a.id.clone()) })],
                    sel: 1,
                });
            }
            Do::Folder(a, i) => {
                let Some(d) = a.shares.get(i).cloned() else { return false };
                let mut without = (*a).clone();
                without.shares.remove(i);
                without.limits.remove(&d);
                let mut free = (*a).clone();
                free.set_limit(&d, 0.0);
                self.pop = Some(Pop::Menu {
                    title: cut_left(&d, 50),
                    text: vec!["La limite est ce que ce code peut ajouter ici, en tout.".into()],
                    items: vec![it("Fixer une limite en Go", "", Do::FolderLimit(a.clone(), i)), it("Sans limite", "", Do::Save(Box::new(free))), it("Retirer ce dossier", "", Do::Save(Box::new(without))), it("Retour", "", Do::Access(a.id.clone()))],
                    sel: 0,
                });
            }
            Do::FolderLimit(a, i) => self.pop = Some(Pop::Input { title: "Limite en Go".into(), hint: "Le plus que ce code peut ajouter dans ce dossier. S'il reste moins de place sur le disque, c'est la place réelle qui compte.".into(), input: Input::default(), act: Do::FolderLimit(a, i) }),
            Do::Order(what, id) => {
                self.pop = None;
                let name = self.access(&id).map(|a| a.name).unwrap_or_default();
                let cmd = serde_json::json!({ "do": what, "access": Access { id, ..Default::default() } }).to_string();
                self.order("enregistrement", "access", cmd, if what == "delete" { format!("Accès « {name} » supprimé") } else { format!("Nouveau code pour « {name} »") });
            }
            Do::Decide(id, yes) => {
                self.pop = None;
                self.job("réponse", async move {
                    server::local(Head { op: "decide".into(), id, cmd: if yes { "yes" } else { "no" }.into(), ..Default::default() }).await?;
                    Ok(if yes { "Code envoyé" } else { "Demande refusée" }.into())
                });
            }
            Do::Install => {
                self.pop = None;
                // Installed by hand: settle the network at the same time. Refusing it does not undo the rest.
                self.job("installation (Windows va demander une autorisation pour le réseau)", async {
                    tokio::task::spawn_blocking(|| {
                        let m = manage::install()?;
                        if manage::network() != manage::Network::Always {
                            if let Err(e) = manage::allow_network() {
                                return Ok(format!("PC-Link est installé. Réseau : {e:#}"));
                            }
                        }
                        Ok(m)
                    })
                    .await?
                });
            }
            Do::Installation => {
                let checks = manage::check();
                let mut text: Vec<String> = checks.iter().map(|c| format!("[{}] {} : {}", if c.ok { "x" } else { "!" }, c.name, c.info)).collect();
                let mut items = vec![];
                if checks.is_empty() {
                    text.push("Version portable : PC-Link marche depuis son fichier, rien n'est installé.".into());
                    text.push("Installer ajoute une icône sur le Bureau, une dans le menu Démarrer et la commande « pclink ».".into());
                    items.push(it("Installer sur ce PC", "", Do::Install));
                } else {
                    let net = checks.iter().any(|c| c.name == "Réseau" && !c.ok);
                    let ok = checks.iter().all(|c| c.ok || c.name == "Réseau");
                    text.push(String::new());
                    text.push(if ok { "Tout est en place." } else { "Il manque quelque chose : Réparer le remet." }.into());
                    if !ok {
                        items.push(it("Réparer", "", Do::Install));
                    }
                    if net {
                        items.push(it("Autoriser le réseau une fois pour toutes", "une confirmation de Windows, puis plus aucune", Do::AllowNetwork));
                    }
                }
                items.push(it("Vérifier à nouveau", "", Do::Installation));
                if !checks.is_empty() {
                    items.push(it("Désinstaller", "tes codes sont gardés", Do::AskUninstall));
                }
                items.push(it("Retour", "", Do::Close));
                self.pop = Some(Pop::Menu { title: "Installation".into(), text, items, sel: 0 });
            }
            Do::AllowNetwork => {
                self.pop = None;
                self.job("Windows va demander une autorisation", async { tokio::task::spawn_blocking(|| manage::allow_network().map(|_| "Réseau autorisé : Windows ne demandera plus".to_string())).await? });
            }
            Do::AskUninstall => {
                self.pop = Some(Pop::Menu {
                    title: "Désinstaller PC-Link ?".into(),
                    text: vec!["Le partage et les connexions s'arrêtent. L'icône et la commande « pclink » disparaissent. Tes codes sont gardés.".into()],
                    items: vec![it("Annuler", "", Do::Installation), it("Désinstaller", "", Do::Uninstall)],
                    sel: 0,
                });
            }
            Do::Uninstall => {
                self.pop = None;
                self.job("désinstallation", manage::uninstall());
            }
            Do::Auto => {
                let on = !self.s.auto;
                self.job("réglage", async move { manage::set_autostart(on).map(|_| if on { "Démarrage automatique activé" } else { "Démarrage automatique désactivé" }.into()) });
            }
            Do::Setup => self.job("Windows va demander une autorisation", async { tokio::task::spawn_blocking(|| mount::setup().map(|_| "Windows est optimisé".to_string())).await? }),
            Do::Prompt => {
                let ok = copy(&ai::prompt(&self.s.agent.links));
                self.say(if ok { "Prompt copié : colle-le dans la conversation avec ton IA" } else { "Copie impossible : tape « pclink ai » dans un terminal" }, ok);
            }
            Do::Claude => {
                let pcs = ai::names(&self.s.agent.links);
                if pcs.is_empty() && !self.s.claude {
                    self.say("Connecte d'abord un PC : le réglage doit le nommer", false);
                    return false;
                }
                let mut items = vec![];
                if !pcs.is_empty() {
                    items.push(it(if self.s.claude { "Mettre à jour le réglage" } else { "Oui, régler Claude Code" }, "", Do::ClaudeOn(pcs.clone())));
                }
                if self.s.claude {
                    items.push(it("Retirer le réglage", "", Do::ClaudeOff));
                }
                items.push(it("Annuler", "", Do::Close));
                self.pop = Some(Pop::Menu {
                    title: "Claude Code en mode auto".into(),
                    text: vec![
                        format!("Tu confirmes que ces PC sont à toi : {}.", pcs.join(", ")),
                        String::new(),
                        "Claude pourra y lancer des commandes, compiler, tester et lire les journaux sans te demander à chaque fois. Supprimer ou arrêter quelque chose là-bas demandera toujours ton accord.".into(),
                        String::new(),
                        format!("Modifie {} ; le reste du fichier ne change pas et une copie est gardée à côté.", cut_left(&ai::claude_file().display().to_string(), 50)),
                    ],
                    items,
                    sel: 0,
                });
            }
            // Exactly the PCs shown when the user said yes.
            Do::ClaudeOn(pcs) => {
                self.pop = None;
                self.job("réglage de Claude Code", async move { ai::claude_setup(&ai::claude_file(), &pcs) });
            }
            Do::ClaudeOff => {
                self.pop = None;
                self.job("réglage de Claude Code", async { ai::claude_remove(&ai::claude_file()) });
            }
            Do::CheckUpdate => {
                self.busy = Some("recherche de mise à jour".into());
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let _ = match update::check() {
                        Ok(r) => tx.send(Msg::Update(r, true)),
                        Err(e) => tx.send(Msg::Done(Err(format!("{e:#}")))),
                    };
                });
            }
            Do::Update => {
                if let Some(r) = self.update.clone() {
                    self.job("mise à jour", async move {
                        let m = tokio::task::spawn_blocking(move || update::apply(&r)).await??;
                        manage::refresh_agent().await;
                        Ok(m)
                    });
                }
            }
        }
        false
    }

    fn file_code(&mut self, before: &str) {
        let c = self.s.server.as_ref().map(|s| s.code.clone()).unwrap_or_default();
        match manage::write_code(&c) {
            Ok(m) => self.say(format!("{before}{m}"), true),
            Err(e) => self.say(format!("{e:#}"), false),
        }
    }

    /// Every code there is to give, whatever the page: this PC's, then the ones of the connected PCs.
    fn codes(&self) -> Vec<(String, String, bool)> {
        let mine = self.s.server.iter().filter(|s| !s.code.is_empty()).map(|s| (host_name(), s.code.clone(), true));
        mine.chain(self.s.agent.links.iter().filter(|l| !l.code.is_empty()).map(|l| (l.name.clone(), l.code.clone(), false))).collect()
    }

    /// The C key.
    fn copy_code(&mut self) {
        match &self.codes()[..] {
            [] => self.say("Aucun code à copier : partage ce PC ou connecte-toi à un autre", true),
            [(name, code, _)] => {
                let ok = copy(code);
                self.say(if ok { format!("Code de {name} copié") } else { "Copie impossible".into() }, ok);
            }
            all => {
                let items = all.iter().map(|(n, c, mine)| it(n.clone(), if *mine { "ce PC" } else { "" }, Do::CopyText(c.clone()))).chain([it("Retour", "", Do::Close)]).collect();
                self.pop = Some(Pop::Menu { title: "Copier quel code ?".into(), text: vec!["Il donne accès au PC : envoie-le seulement à quelqu'un de confiance.".into()], items, sel: 0 });
            }
        }
    }

    fn submit(&mut self, act: Do, v: String) {
        let v = v.trim().trim_matches('"').to_string();
        match act {
            Do::Sure(a) => {
                if v.eq_ignore_ascii_case("oui") {
                    self.run(*a);
                } else {
                    self.say("Rien n'a été changé", true);
                }
            }
            Do::AddDisk => {
                if std::path::Path::new(&v).is_dir() {
                    if !self.cfg.shares.contains(&v) {
                        self.cfg.shares.push(v);
                    }
                } else {
                    self.say(format!("Dossier introuvable : {v}"), false);
                }
            }
            Do::Limit(i) => match (v.trim_end_matches(|c: char| c.is_alphabetic() || c == ' ').replace(',', ".").parse::<f64>(), self.cfg.shares.get(i).cloned()) {
                (Ok(gb), Some(d)) if gb >= 0.0 => self.cfg.set_limit(&d, gb),
                _ => self.say("Écris un nombre de Go, par exemple 50", false),
            },
            Do::AddCode => {
                let codes: Vec<&str> = v.split_whitespace().collect();
                match codes.iter().map(|c| Link::decode(c)).collect::<Result<Vec<_>>>() {
                    Ok(l) if !l.is_empty() => {
                        self.goto(2);
                        self.job("connexion", async move {
                            agent::ensure().await?;
                            for l in l {
                                agent::call(Req { op: "add".into(), code: l.encode(), drives: true, ..Default::default() }).await?;
                            }
                            Ok("Connexion lancée : le PC apparaît dans la liste".into())
                        });
                    }
                    Ok(_) => {}
                    Err(e) => self.say(format!("{e:#}"), false),
                }
            }
            Do::NewAccess if !v.is_empty() => {
                let n = || v.clone();
                self.pop = Some(Pop::Menu {
                    title: format!("Que peut faire « {} » ?", cut(&v, 30)),
                    text: vec![],
                    items: vec![
                        it("Fichiers seulement", "un dossier de ton choix, rien d'autre", Do::NewLevel(n(), true, false, false)),
                        it("Fichiers + terminal", "personne de confiance", Do::NewLevel(n(), true, true, false)),
                        it("Terminal seulement", "personne de confiance", Do::NewLevel(n(), false, true, false)),
                        it("Gestion complète", "contrôle total, pour toi", Do::NewLevel(n(), false, true, true)),
                        it("Annuler", "", Do::Close),
                    ],
                    sel: 0,
                });
            }
            Do::AddFolder(mut a) if !v.is_empty() => {
                if self.target().is_none() && !std::path::Path::new(&v).is_dir() {
                    self.say(format!("Dossier introuvable : {v}"), false);
                } else {
                    if !a.shares.contains(&v) {
                        a.shares.push(v);
                    }
                    self.save_access(*a);
                }
            }
            Do::FolderLimit(mut a, i) => match (v.trim_end_matches(|c: char| c.is_alphabetic() || c == ' ').replace(',', ".").parse::<f64>(), a.shares.get(i).cloned()) {
                (Ok(gb), Some(d)) if gb >= 0.0 => {
                    a.set_limit(&d, gb);
                    self.save_access(*a);
                }
                _ => self.say("Écris un nombre de Go, par exemple 50", false),
            },
            Do::AddTemp => match Link::decode(&v) {
                Ok(l) => {
                    self.goto(0);
                    let tx = self.tx.clone();
                    self.job("connexion", async move {
                        let (_, h) = agent::temporary(&l.encode()).await?;
                        let _ = tx.send(Msg::Held(h));
                        Ok("Session temporaire ouverte : elle se ferme avec cette fenêtre".into())
                    });
                }
                Err(e) => self.say(format!("{e:#}"), false),
            },
            Do::Start => match Link::decode(&v) {
                Ok(l) => {
                    self.cfg.join = l.encode();
                    self.act(Do::Start);
                }
                Err(e) => self.say(format!("{e:#}"), false),
            },
            _ => {}
        }
    }

    fn link_menu(&mut self, l: &LinkInfo) {
        let mut items = vec![];
        if l.on {
            for p in l.pcs.iter().filter(|p| p.terminal && l.online) {
                items.push(it(format!("Terminal de {}", p.name), "", Do::Terminal(p.name.clone())));
            }
            for d in &l.drives {
                if let Some(c) = d.letter {
                    items.push(it(format!("Ouvrir {c}: dans l'Explorateur"), format!("{} ({})", d.name, d.pc), Do::Explore(c)));
                }
            }
            for p in l.pcs.iter().filter(|p| l.online && p.admin) {
                items.push(it(format!("Gérer PC-Link sur {}", p.name), "accès, dossiers, droits", Do::Manage(Some(p.name.clone()))));
            }
            for p in l.pcs.iter().filter(|_| l.online) {
                items.push(it(if l.pcs.len() > 1 { format!("Infos et ressources de {}", p.name) } else { "Infos et ressources".into() }, "", Do::Look(p.name.clone())));
            }
            items.extend(self.updates().into_iter().filter(|i| l.pcs.iter().any(|p| i.act == Do::AskUpdate(p.name.clone()))));
            if l.temp {
                items.push(it("Garder ce PC", "ne plus le déconnecter à la fermeture", Do::Keep(l.code.clone())));
            }
            items.push(it("Déconnecter", "retire ses disques", Do::Disconnect(l.id.clone())));
        } else {
            items.push(it("Connecter", "", Do::Connect(l.code.clone())));
        }
        items.push(it("Copier son code", "", Do::CopyText(l.code.clone())));
        items.retain(|i| since(&i.act) <= self.mode);
        items.push(it("Oublier ce PC", "", Do::Forget(l.id.clone())));
        items.push(it("Retour", "", Do::Close));
        self.pop = Some(Pop::Menu { title: l.name.clone(), text: vec![l.message.clone()], items, sel: 0 });
    }

    fn scan(&mut self) {
        if !self.scanning {
            self.scanning = true;
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                let _ = tx.send(Msg::Found(lan::scan().await));
            });
        }
    }

    fn goto(&mut self, p: usize) {
        self.page = p;
        self.sel = 0;
        self.scroll = 0;
        self.look.lock().0 = p == 7;
        if p == 3 {
            self.scan();
        }
    }

    fn on(&mut self, m: Msg) -> bool {
        match m {
            Msg::Snap(s) => {
                let (rx, tx) = (s.agent.down + s.server.as_ref().map_or(0, |v| v.rx), s.agent.up + s.server.as_ref().map_or(0, |v| v.tx));
                let mut moving = false;
                if let Some((t, r0, t0)) = self.last {
                    let dt = t.elapsed().as_secs_f64().max(0.05);
                    self.hist.push_back(((rx.saturating_sub(r0) as f64 / dt) as u64, (tx.saturating_sub(t0) as f64 / dt) as u64));
                    if self.hist.len() > 240 {
                        self.hist.pop_front();
                    }
                    moving = self.page == 0 && self.dash;
                }
                self.last = Some((Instant::now(), rx, tx));
                let first = !self.ready;
                self.ready = true;
                // Follow the settings of the running share, unless some are being edited here.
                if let Some(sv) = &s.server {
                    if first || self.seen_cfg.as_ref().is_some_and(|c| *c == self.cfg) {
                        self.cfg = sv.cfg.clone();
                    }
                    if first || self.seen_cfg.is_some() || self.cfg == sv.cfg {
                        self.seen_cfg = Some(sv.cfg.clone());
                    }
                }
                if *s == self.s && !first {
                    return moving;
                }
                self.s = *s;
                if self.busy.is_none() && self.pop.is_none() && self.page == 6 {
                    if let Some(id) = self.again.take() {
                        self.access_menu(&id);
                    }
                }
                // Someone on the network asks for the code: show it whatever the page.
                if let Some(a) = self.s.server.as_ref().and_then(|s| s.pending.iter().find(|a| !self.seen.contains(&a.id))).cloned() {
                    self.seen.push(a.id);
                    self.guard = Some(Instant::now());
                    self.pop = Some(Pop::Menu {
                        title: "Demande de code".into(),
                        text: vec![format!("{} demande le code de ce PC.", a.name), String::new(), format!("Nombre :  {}", spaced(&a.number)), String::new(), "Vérifie que l'autre écran affiche le même nombre.".into()],
                        items: vec![it("C'est le même : envoyer le code", "", Do::Decide(a.id, true)), it("Refuser", "", Do::Decide(a.id, false))],
                        // Sending a code by accident is worse than refusing it by accident.
                        sel: 1,
                    });
                }
            }
            Msg::Done(r) => {
                self.busy = None;
                match r {
                    Ok(m) => self.say(m, true),
                    Err(e) => self.say(e, false),
                }
            }
            Msg::Held(h) => self.held.push(h),
            Msg::Info(pc, r) => {
                if self.look.lock().1 != pc {
                    return false;
                }
                self.looked = Some((pc, r));
                return self.page == 7;
            }
            Msg::Access(r) => {
                self.busy = None;
                match r {
                    Ok((m, Some(code))) => {
                        let ok = copy(&code);
                        self.say(format!("{m}{}", if ok { ", son code est copié" } else { "" }), true);
                    }
                    Ok((m, None)) => self.say(m, true),
                    Err(e) => {
                        self.again = None;
                        self.say(e, false);
                    }
                }
            }
            Msg::Found(f) => {
                self.scanning = false;
                self.found = Some(f);
            }
            Msg::Number(name, number) => self.pop = Some(Pop::Number { name, number }),
            Msg::Code(name, r) => {
                self.busy = None;
                match r {
                    Ok(code) => {
                        let ok = copy(&code);
                        self.pop = Some(Pop::Menu {
                            title: format!("Code de {name}"),
                            text: vec![if ok { "Le code est copié : tu peux l'envoyer ou le coller.".into() } else { code.clone() }],
                            items: vec![it("Me connecter à ce PC", "", Do::Connect(code.clone())), it("Copier encore le code", "", Do::CopyText(code)), it("Terminé", "", Do::Close)],
                            sel: 0,
                        });
                    }
                    Err(e) => {
                        self.pop = None;
                        self.say(e, false);
                    }
                }
            }
            Msg::Update(r, asked) => {
                if asked {
                    self.busy = None;
                    if r.is_none() {
                        self.say(format!("PC-Link {VERSION} est à jour"), true);
                    }
                }
                self.update = r;
                self.latest = update::latest();
            }
        }
        true
    }

    fn key(&mut self, k: KeyEvent) -> bool {
        if k.code == KeyCode::Char('c') && k.modifiers == KeyModifiers::CONTROL {
            return true;
        }
        // A key held down, or pressed again while a slow console catches up, counts once.
        if k.code == KeyCode::Enter {
            if self.enter.replace(Instant::now()).is_some_and(|t| t.elapsed() < Duration::from_millis(250)) {
                return false;
            }
        }
        if self.pop.is_some() && self.guard.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return false;
        }
        match self.pop.take() {
            Some(Pop::Menu { title, text, items, mut sel }) => {
                match k.code {
                    KeyCode::Esc | KeyCode::Left => {
                        // Leaving a pairing request means no.
                        if let Some(Do::Decide(id, _)) = items.first().map(|i| i.act.clone()) {
                            return self.act(Do::Decide(id, false));
                        }
                        return false;
                    }
                    KeyCode::Enter => {
                        let a = items[sel].act.clone();
                        return self.act(a);
                    }
                    // Never instead of an answer to a PC that asks to connect.
                    KeyCode::Char('c' | 'C') if !matches!(items.first().map(|i| &i.act), Some(Do::Decide(..))) => {
                        self.copy_code();
                        if self.pop.is_some() {
                            return false;
                        }
                    }
                    KeyCode::Up => sel = (sel + items.len() - 1) % items.len(),
                    KeyCode::Down | KeyCode::Tab => sel = (sel + 1) % items.len(),
                    _ => {}
                }
                self.pop = Some(Pop::Menu { title, text, items, sel });
                return false;
            }
            Some(Pop::Input { title, hint, mut input, act }) => {
                match k.code {
                    KeyCode::Esc => {}
                    KeyCode::Enter => self.submit(act, input.value),
                    _ => {
                        input.key(k);
                        self.pop = Some(Pop::Input { title, hint, input, act });
                    }
                }
                return false;
            }
            Some(Pop::Number { name, number }) => {
                if k.code != KeyCode::Esc {
                    self.pop = Some(Pop::Number { name, number });
                }
                return false;
            }
            None => {}
        }
        let n = self.items().len();
        // French keyboards type &é"'(- on the 1–6 keys.
        let code = match k.code {
            KeyCode::Char(c) => KeyCode::Char("&é\"'(-è_".chars().position(|x| x == c).map_or(c, |i| (b'1' + i as u8) as char)),
            c => c,
        };
        let shown = self.mode.pages();
        let turn = |p: usize, d: usize| shown[(shown.iter().position(|x| *x == p).unwrap_or(0) + d) % shown.len()];
        match code {
            KeyCode::Char('q') => return self.act(Do::Quit),
            KeyCode::Char('c' | 'C') => self.copy_code(),
            KeyCode::F(2) if self.mode > Mode::Simple => {
                self.dash = self.page != 0 || !self.dash;
                self.goto(0);
            }
            KeyCode::Esc if self.page == 0 && self.dash => self.dash = false,
            KeyCode::Esc if self.page == 0 => return self.act(Do::Quit),
            KeyCode::Esc => self.goto(0),
            KeyCode::Left | KeyCode::BackTab => self.goto(turn(self.page, shown.len() - 1)),
            KeyCode::Right | KeyCode::Tab => self.goto(turn(self.page, 1)),
            KeyCode::Char(c @ '1'..='8') => {
                if let Some(p) = shown.get(c as usize - '1' as usize) {
                    self.goto(*p);
                }
            }
            KeyCode::PageUp => self.scroll += 10,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Up if n > 0 => self.sel = (self.sel + n - 1) % n,
            KeyCode::Down if n > 0 => self.sel = (self.sel + 1) % n,
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(i) = self.items().get(self.sel) {
                    return self.act(i.act.clone());
                }
            }
            _ => {}
        }
        false
    }

    fn click(&mut self, x: u16, y: u16) -> bool {
        if self.pop.is_some() && self.guard.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return false;
        }
        let Some((_, side, i)) = self.hits.iter().rev().find(|(r, _, _)| r.contains((x, y).into())).copied() else { return false };
        if let Some(Pop::Menu { items, .. }) = &self.pop {
            let a = items.get(i).map(|i| i.act.clone());
            self.pop = None;
            return a.is_some_and(|a| self.act(a));
        }
        if side {
            self.goto(i);
            return false;
        }
        self.sel = i;
        self.items().get(i).map(|i| i.act.clone()).is_some_and(|a| self.act(a))
    }

    // -------------------------------------------------------- drawing

    fn draw(&mut self, f: &mut Frame) {
        let a = f.area();
        self.hits.clear();
        f.render_widget(Block::new().style(st(MID)), a);
        if a.width < 40 || a.height < 12 {
            text(f, a, "Agrandis la fenêtre");
            return;
        }
        // Title bar, inverted.
        let host = host_name();
        let left = format!(" PC-LINK {VERSION}");
        let right = format!("{host} ");
        let pad = (a.width as usize).saturating_sub(left.chars().count() + right.chars().count());
        text(f, a, Span::styled(format!("{left}{}{right}", " ".repeat(pad)), sel().add_modifier(Modifier::BOLD)));

        // Pages in a row; short numbers when there is no room for names.
        let shown = self.mode.pages();
        let full: usize = shown.iter().map(|p| PAGES[*p]).map(|p| p.chars().count() + 5).sum::<usize>() + 8;
        let mut x = a.x;
        for (n, i) in shown.iter().copied().enumerate() {
            let p = if i == 0 && self.dash { "Tableau de bord" } else { PAGES[i] };
            let on = i == self.page;
            let l = if on || full <= a.width as usize { format!(" {} {p} ", n + 1) } else { format!(" {} ", n + 1) };
            let w = l.chars().count() as u16;
            let r = Rect { x, y: a.y + 1, width: w, height: 1 };
            text(f, r, Span::styled(l, if on { sel().add_modifier(Modifier::BOLD) } else { st(MID) }));
            self.hits.push((r, true, i));
            x += w + if full <= a.width as usize { 1 } else { 0 };
        }
        let body = Rect { y: a.y + 2, height: a.height - 4, ..a };
        if self.page == 0 && self.dash && a.width >= 90 && a.height >= 24 {
            self.draw_dash(f, body);
        } else {
            let b = frame(PAGES[self.page], true);
            let r = b.inner(body);
            f.render_widget(b, body);
            let r = Rect { x: r.x + 1, width: r.width.saturating_sub(2), ..r };
            if self.page == 4 { self.draw_logs(f, r) } else { self.draw_page(f, r) }
        }

        let note = Rect { y: a.bottom() - 2, height: 1, ..a };
        if let Some(b) = &self.busy {
            text(f, note, Span::styled(format!(" … {b}"), bold()));
        } else if let Some((_, m, ok)) = self.note.as_ref().filter(|n| n.0.elapsed() < Duration::from_secs(12)) {
            text(f, note, Span::styled(format!(" {}{m}", if *ok { "" } else { "Erreur : " }), bold()));
        }
        let foot = Rect { y: a.bottom() - 1, height: 1, ..a };
        match &self.pop {
            Some(Pop::Input { .. }) => keys(f, foot, &[("Entrée", "valider"), ("Ctrl+V", "coller"), ("Échap", "annuler")]),
            Some(Pop::Number { .. }) => keys(f, foot, &[("Échap", "cacher")]),
            _ if self.mode == Mode::Simple => keys(f, foot, &[("Gauche/Droite", "page"), ("Haut/Bas", "choisir"), ("Entrée", "valider"), ("C", "copier le code"), ("Q", "fermer")]),
            _ => keys(f, foot, &[("F2", if self.dash && self.page == 0 { "accueil" } else { "tableau de bord" }), ("Gauche/Droite", "page"), ("Haut/Bas", "choisir"), ("Entrée", "valider"), ("C", "copier le code"), ("Échap", "retour"), ("Q", "fermer")]),
        }
        self.draw_pop(f);
    }

    /// Everything at a glance: this PC, the others, the traffic, and what can be done.
    fn draw_dash(&mut self, f: &mut Frame, r: Rect) {
        let items = self.items();
        self.sel = self.sel.min(items.len().saturating_sub(1));
        let low = (items.len() as u16 + 2).min(r.height / 3).max(4);
        let traffic = if r.height >= 26 { 6 } else { 4 };
        let top = r.height - low - traffic;
        let half = r.width / 2;
        let boxed = |f: &mut Frame, r: Rect, t: &str| {
            let b = frame(t, false);
            let i = b.inner(r);
            f.render_widget(b, r);
            Rect { x: i.x + 1, width: i.width.saturating_sub(2), ..i }
        };
        let put = |f: &mut Frame, r: Rect, y: &mut u16, l: Vec<Span<'static>>| {
            if *y < r.bottom() {
                text(f, Rect { y: *y, height: 1, ..r }, Line::from(l));
                *y += 1;
            }
        };
        let kv = |k: &str, v: String| vec![Span::styled(format!("{k:<10}"), st(DIM)), Span::styled(v, st(FG))];

        // ---- this PC
        let l = boxed(f, Rect { width: half, height: top, ..r }, &format!("CE PC : {}", host_name()));
        let (mut y, w) = (l.y, l.width as usize);
        match &self.s.server {
            Some(s) => {
                put(f, l, &mut y, vec![Span::styled(format!("{} ", dot(s.online)), bold()), Span::styled(cut(&s.message, w - 2), bold())]);
                if !s.code.is_empty() {
                    put(f, l, &mut y, kv("Code", if self.show { cut(&s.code, w - 10) } else { format!("{}{}", &s.code[..10], "*".repeat(12)) }));
                }
                put(f, l, &mut y, kv("Partage", format!("{}, depuis {}", s.cfg.roles(), human_time(now().saturating_sub(s.started)))));
                put(f, l, &mut y, kv("Connectés", if s.clients.is_empty() { "personne".into() } else { cut(&s.clients.join(", "), w - 10) }));
                if let Some(p) = s.pcs.first() {
                    put(f, l, &mut y, load(p, w));
                    for d in &p.shares {
                        put(f, l, &mut y, disk(&d.name, d, w));
                    }
                }
                for p in s.pcs.iter().skip(1) {
                    put(f, l, &mut y, kv("Groupe", format!("{} : {}", p.name, p.roles())));
                }
            }
            None => {
                put(f, l, &mut y, vec![Span::styled("□ ", bold()), Span::styled("rien n'est partagé", bold())]);
                y += 1;
                put(f, l, &mut y, vec![Span::styled("Partage ce PC pour qu'un autre y accède :", st(DIM))]);
                put(f, l, &mut y, vec![Span::styled("ses dossiers, son terminal, ou les deux.", st(DIM))]);
            }
        }

        // ---- the others
        let l = boxed(f, Rect { x: r.x + half, width: r.width - half, height: top, ..r }, "MES PC");
        let (mut y, w) = (l.y, l.width as usize);
        if self.s.agent.links.is_empty() {
            put(f, l, &mut y, vec![Span::styled("□ ", bold()), Span::styled("aucun PC pour l'instant", bold())]);
            y += 1;
            put(f, l, &mut y, vec![Span::styled("Connecte-toi avec un code, ou récupère-le", st(DIM))]);
            put(f, l, &mut y, vec![Span::styled("par le Wi-Fi.", st(DIM))]);
        }
        for k in self.s.agent.links.iter().filter(|k| k.on).chain(self.s.agent.links.iter().filter(|k| !k.on)) {
            let state = if !k.updating.is_empty() { format!("{} : {}", k.updating, k.message) } else if k.online { format!("{}{}, {} ms", if k.temp { "temporaire, " } else { "" }, k.route, k.ms) } else { k.message.clone() };
            put(f, l, &mut y, vec![Span::styled(format!("{} {:<16} ", dot(k.online), cut(&k.name, 16)), bold()), Span::styled(cut(&state, w.saturating_sub(19)), st(MID))]);
            for p in k.pcs.iter().filter(|_| k.online) {
                if k.pcs.len() > 1 {
                    put(f, l, &mut y, vec![Span::styled(format!("  {} : {}", p.name, p.roles()), st(MID))]);
                }
                put(f, l, &mut y, load(p, w));
                for (i, d) in p.shares.iter().enumerate() {
                    let letter = k.drives.iter().find(|x| x.pc == p.name && x.share == i).and_then(|x| x.letter);
                    let name = match letter { Some(c) => format!("{c}: {}", d.name), None => d.name.clone() };
                    put(f, l, &mut y, disk(&name, d, w));
                }
                if !p.terms.is_empty() {
                    let t: Vec<String> = p.terms.iter().map(|t| t.title.clone()).collect();
                    put(f, l, &mut y, kv("Terminaux", cut(&t.join(", "), w.saturating_sub(10))));
                }
            }
        }

        // ---- traffic, last minutes
        let (rx, tx) = self.hist.back().copied().unwrap_or_default();
        let peak = self.hist.iter().map(|h| h.0 + h.1).max().unwrap_or(0).max(10 * 1024);
        let l = boxed(f, Rect { y: r.y + top, height: traffic, ..r }, &format!("TRAFIC   reçu {}/s   envoyé {}/s", human_bytes(rx), human_bytes(tx)));
        let (gw, gh) = (l.width as usize, l.height as u64);
        let from = self.hist.len().saturating_sub(gw);
        for (i, h) in self.hist.iter().skip(from).enumerate() {
            // Two levels per character cell.
            let mut v = (h.0 + h.1) * gh * 2 / peak;
            if v == 0 && h.0 + h.1 > 2048 {
                v = 1;
            }
            let x = l.x + (gw - (self.hist.len() - from) + i) as u16;
            for k in 0..gh {
                let c = if v >= k * 2 + 2 { "█" } else if v == k * 2 + 1 { "▄" } else { continue };
                f.buffer_mut()[(x, l.bottom() - 1 - k as u16)].set_symbol(c).set_fg(FG);
            }
        }

        // ---- actions
        let b = frame("QUE FAIRE ?", true);
        let area = Rect { y: r.y + top + traffic, height: low, ..r };
        let l = b.inner(area);
        f.render_widget(b, area);
        let w = l.width as usize;
        let skip = (self.sel + 1).saturating_sub(l.height as usize);
        for (i, x) in items.iter().enumerate().skip(skip).take(l.height as usize) {
            let row = Rect { y: l.y + (i - skip) as u16, height: 1, ..l };
            let on = i == self.sel;
            let label = format!(" {:<38}", cut(&x.label, 37));
            let detail = format!("{:<n$}", cut(&x.detail, w.saturating_sub(39)), n = w.saturating_sub(39));
            text(f, row, Line::from(vec![Span::styled(label, if on { sel().add_modifier(Modifier::BOLD) } else { st(FG) }), Span::styled(detail, if on { sel() } else { st(DIM) })]));
            self.hits.push((row, false, i));
        }
    }

    fn draw_page(&mut self, f: &mut Frame, r: Rect) {
        let mut y = r.y;
        let w = r.width as usize;
        if self.page == 0 && r.height >= 18 {
            y += 1;
            for l in ["█▀█ █▀▀   █   █ █▄ █ █▄▀", "█▀▀ █▄▄   █▄▄ █ █ ▀█ █ █"] {
                text(f, Rect { y, ..r }, Span::styled(l, st(FG)));
                y += 1;
            }
            text(f, Rect { y: y + 1, ..r }, Span::styled("tes autres PC, comme s'ils étaient branchés à celui-ci", st(DIM)));
            y += 2;
        }
        y += 1;
        // Small window: the actions matter more than the details above them.
        let keep = r.bottom().saturating_sub(self.items().len().min(4) as u16 + 1);
        'info: for (k, v) in self.info() {
            let kw = 18.min(w / 3);
            // Wrapping drops repeated spaces: a line that fits keeps its columns.
            let lines = if v.chars().count() <= w.saturating_sub(kw) { vec![v] } else { wrap(&v, w.saturating_sub(kw)) };
            for (i, l) in lines.into_iter().enumerate() {
                if y >= keep {
                    break 'info;
                }
                // A code has no spaces: show it on as many lines as needed.
                let c: Vec<char> = l.chars().collect();
                for (j, part) in c.chunks((w - kw).max(1)).enumerate() {
                    if y >= r.bottom() {
                        break 'info;
                    }
                    if i + j == 0 {
                        text(f, Rect { y, ..r }, Span::styled(cut(&k, kw - 1), st(DIM)));
                    }
                    text(f, Rect { x: r.x + kw as u16, y, width: r.width - kw as u16, height: 1 }, Span::styled(part.iter().collect::<String>(), st(FG)));
                    y += 1;
                }
            }
        }
        y = (y + 1).min(r.bottom().saturating_sub(1));
        if self.page == 3 && self.found.as_ref().is_some_and(|v| v.is_empty()) && !self.scanning {
            for l in wrap("Aucun PC trouvé. Sur l'autre PC : ouvre PC-Link, « Partager ce PC », « Démarrer », et accepte la question du pare-feu Windows.", w) {
                text(f, Rect { y, ..r }, l);
                y += 1;
            }
            y += 1;
        }
        let items = self.items();
        self.sel = self.sel.min(items.len().saturating_sub(1));
        let room = r.bottom().saturating_sub(y) as usize;
        let step = if items.len() * 2 <= room { 2 } else { 1 };
        let skip = (self.sel + 1).saturating_sub(room / step);
        let lw = items.iter().map(|i| i.label.chars().count()).max().unwrap_or(0).clamp(10, 44) + 2;
        for (i, item) in items.iter().enumerate().skip(skip) {
            let row = Rect { y: y + ((i - skip) * step) as u16, height: 1, ..r };
            if row.y >= r.bottom() {
                break;
            }
            let on = i == self.sel;
            let label = format!(" {:<lw$}", cut(&item.label, lw));
            let detail = cut(&item.detail, w.saturating_sub(lw + 1));
            let fill = " ".repeat(w.saturating_sub(label.chars().count() + detail.chars().count()));
            text(f, row, Line::from(vec![Span::styled(label, if on { sel().add_modifier(Modifier::BOLD) } else { st(FG) }), Span::styled(format!("{detail}{fill}"), if on { sel() } else { st(DIM) })]));
            self.hits.push((row, false, i));
        }
    }

    fn draw_logs(&mut self, f: &mut Frame, r: Rect) {
        let h = r.height as usize;
        let n = self.s.logs.len();
        self.scroll = self.scroll.min(n.saturating_sub(h));
        if n == 0 {
            text(f, Rect { y: r.y + 1, ..r }, "Rien pour l'instant.");
        }
        let end = n - self.scroll;
        for (i, (who, l)) in self.s.logs[end.saturating_sub(h)..end].iter().enumerate() {
            let warn = l.get(20..24) == Some("WARN");
            let l = format!("{} {} {:<8}{}", l.get(11..19).unwrap_or(""), if warn { "!" } else { " " }, who, l.get(26..).unwrap_or(""));
            text(f, Rect { y: r.y + i as u16, ..r }, Span::styled(cut(&l, r.width as usize), if warn { bold() } else { st(MID) }));
        }
    }

    fn draw_pop(&mut self, f: &mut Frame) {
        match &self.pop {
            None => {}
            Some(Pop::Input { title, hint, input, .. }) => {
                let w = 76.min(f.area().width);
                let h: Vec<String> = hint.lines().flat_map(|l| wrap(l, w as usize - 4)).collect();
                let r = window(f, w, h.len() as u16 + 6, title);
                for (i, l) in h.iter().enumerate() {
                    text(f, Rect { y: r.y + 1 + i as u16, ..r }, l.clone());
                }
                input.draw(f, Rect { y: r.y + 2 + h.len() as u16, ..r });
            }
            Some(Pop::Number { name, number }) => {
                let r = window(f, 60, 11, "Presque fini");
                text(f, Rect { y: r.y + 1, ..r }, cut(&format!("Va sur {name} : il affiche une demande."), r.width as usize));
                text(f, Rect { y: r.y + 3, ..r }, Span::styled(format!("   {}   ", spaced(number)), sel().add_modifier(Modifier::BOLD)));
                text(f, Rect { y: r.y + 5, ..r }, "Si le nombre est le même, valide là-bas.");
                text(f, Rect { y: r.y + 6, ..r }, "Le code arrivera ici tout seul.");
            }
            Some(Pop::Menu { title, text: t, items, sel: s }) => {
                let w = 64.min(f.area().width);
                let lines: Vec<String> = t.iter().flat_map(|l| wrap(l, w as usize - 4)).collect();
                let r = window(f, w, (lines.len() + items.len()) as u16 + 4, title);
                self.hits.clear();
                for (i, l) in lines.iter().enumerate() {
                    text(f, Rect { y: r.y + i as u16, ..r }, Span::styled(l.clone(), st(FG)));
                }
                let room = (r.height as usize).saturating_sub(lines.len() + 1).max(1);
                let skip = (*s + 1).saturating_sub(room);
                for (i, x) in items.iter().enumerate().skip(skip).take(room) {
                    let row = Rect { y: r.y + (lines.len() + 1 + i - skip) as u16, height: 1, ..r };
                    let l = format!("{:<w$}", cut(&format!(" {}   {}", x.label, x.detail), r.width as usize), w = r.width as usize);
                    text(f, row, Span::styled(l, if i == *s { sel() } else { st(MID) }));
                    self.hits.push((row, false, i));
                }
            }
        }
    }
}

fn bar(part: f64, w: usize) -> String {
    let n = (part.clamp(0.0, 1.0) * w as f64).round() as usize;
    format!("{}{}", "█".repeat(n), "░".repeat(w - n))
}

/// The state of a PC, one line per subject.
pub fn info_rows(i: &Info) -> Vec<(String, String)> {
    let part = |a: u64, b: u64| if b > 0 { a as f64 / b as f64 } else { 0.0 };
    let mut v = vec![("PC".to_string(), format!("{}, {}{}", i.name, i.os, if i.uptime > 0 { format!(", allumé depuis {}", human_time(i.uptime)) } else { String::new() }))];
    let mut add = |k: &str, t: String| v.push((k.to_string(), t));
    if !i.processor.is_empty() {
        add("Matériel", format!("{}, {} coeurs logiques{}", i.processor, i.cores, i.graphics.iter().map(|g| format!(", {g}")).collect::<String>()));
    }
    add("Processeur", format!("{} {:>3.0} %", bar(i.cpu as f64 / 100.0, 16), i.cpu));
    let m = part(i.mem_used, i.mem_total);
    add("Mémoire", format!("{} {:>3.0} %  {} sur {}", bar(m, 16), m * 100.0, human_bytes(i.mem_used), human_bytes(i.mem_total)));
    for d in &i.disks {
        let f = 1.0 - part(d.free, d.total);
        add(&format!("Disque {}", d.name), format!("{} {:>3.0} %  {} libres sur {}", bar(f, 16), f * 100.0, human_bytes(d.free), human_bytes(d.total)));
    }
    if !i.partial && !i.top.is_empty() {
        add("Réseau", format!("reçoit {}/s, envoie {}/s", human_bytes(i.down), human_bytes(i.up)));
    }
    for (n, p) in i.top.iter().enumerate() {
        add(if n == 0 { "Programmes" } else { "" }, format!("{:<22} {:>3.0} %  {}", cut(&p.name, 22), p.cpu, human_bytes(p.mem)));
    }
    if i.partial {
        add("Le reste", "ce code ne donne accès qu'aux fichiers : disques et programmes restent privés".into());
    }
    add("PC-Link", i.version.clone());
    v
}

/// "CPU ███░░ 34%   RAM ████░ 6.1 Go"
fn load(p: &Pc, w: usize) -> Vec<Span<'static>> {
    let g = (w.saturating_sub(34) / 2).clamp(4, 14);
    let ram = if p.mem_total > 0 { p.mem_used as f64 / p.mem_total as f64 } else { 0.0 };
    vec![
        Span::styled("CPU ", st(DIM)),
        Span::styled(bar(p.cpu as f64 / 100.0, g), st(MID)),
        Span::styled(format!(" {:>3.0}%   ", p.cpu), st(FG)),
        Span::styled("RAM ", st(DIM)),
        Span::styled(bar(ram, g), st(MID)),
        Span::styled(format!(" {}", human_bytes(p.mem_used)), st(FG)),
    ]
}

/// "Z: mc ████░░░ 51 Go libres (max 50 Go)": how full it is for those who use it.
fn disk(name: &str, d: &Share, w: usize) -> Vec<Span<'static>> {
    let mut s = format!(" {} libres", human_bytes(d.free));
    if d.limit > 0 {
        s += &format!(" (max {})", human_bytes(d.limit));
    }
    let g = w.saturating_sub(15 + s.chars().count()).clamp(4, 22);
    let full = if d.total > 0 { 1.0 - d.free as f64 / d.total as f64 } else { 0.0 };
    vec![Span::styled(format!("{:<14} ", cut(name, 14)), st(FG)), Span::styled(bar(full, g), st(MID)), Span::styled(s, st(FG))]
}

/// "fichiers : mc (max 50 Go), docs · 1 connecté"
fn describe(a: &Access, connected: Option<usize>) -> String {
    let d: Vec<String> = a.shares.iter().map(|d| {
        let n = d.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or(d).to_string();
        match a.limits.get(d) { Some(m) => format!("{n} (max {m} Go)"), None => n }
    }).collect();
    let mut s = a.level().to_string();
    if !d.is_empty() {
        s += &format!(" : {}", d.join(", "));
    }
    match connected {
        _ if a.paused => s += ", en pause",
        Some(n) if n > 0 => s += &format!(", {n} connecté(s)"),
        _ => {}
    }
    s
}

fn spaced(n: &str) -> String {
    n.chars().map(|c| c.to_string()).collect::<Vec<_>>().join(" ")
}

async fn snap(manage: Option<String>) -> Snap {
    let far = async {
        let pc = manage?;
        let r = async {
            let v = tokio::time::timeout(Duration::from_secs(10), async { crate::transport::ask(agent::open(&pc, Head { op: "status".into(), ..Default::default() }).await?).await }).await??;
            anyhow::Ok(serde_json::from_value::<Status>(v)?)
        };
        Some(r.await.map_err(|e| format!("{e:#}")))
    };
    let (server, agent, far) = tokio::join!(server::status(), agent::state(), far);
    let (logs, installed, auto, claude) = tokio::task::spawn_blocking(|| (read_logs(400), manage::installed(), manage::autostart(), ai::claude_ready(&ai::claude_file()))).await.unwrap_or_default();
    Snap { server, agent, logs, installed, auto, claude, far }
}

/// Measures the PC on screen every second, apart from the rest: a slow link must not freeze the panel.
fn look(rt: &Handle, tx: Sender<Msg>, on: std::sync::Arc<parking_lot::Mutex<(bool, String)>>) {
    rt.spawn(async move {
        let me = std::sync::Arc::new(parking_lot::Mutex::new(Meter::default()));
        let mut last = String::new();
        let mut at: Option<std::time::Instant> = None;
        loop {
            let (open, pc) = on.lock().clone();
            // At once when another PC is chosen, else every second.
            if !open || (pc == last && at.is_some_and(|t| t.elapsed() < Duration::from_secs(1))) {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            let r = if pc.is_empty() {
                let me = me.clone();
                tokio::task::spawn_blocking(move || me.lock().read(&host_name(), true)).await.map_err(|e| e.to_string())
            } else {
                let far = async { anyhow::Ok(serde_json::from_value::<Info>(crate::transport::ask(agent::open(&pc, Head { op: "info".into(), ..Default::default() }).await?).await?)?) };
                far.await.map_err(|e| format!("{e:#}"))
            };
            (last, at) = (pc.clone(), Some(std::time::Instant::now()));
            if tx.send(Msg::Info(pc, r)).is_err() {
                return;
            }
        }
    });
}

fn feed(rt: &Handle, tx: Sender<Msg>, manage: std::sync::Arc<parking_lot::Mutex<Option<String>>>) -> tokio::task::JoinHandle<()> {
    rt.spawn(async move {
        while tx.send(Msg::Snap(Box::new({
            let pc = manage.lock().clone();
            snap(pc).await
        }))).is_ok() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
}

pub fn run(rt: &Handle, page: usize, temp: Option<String>) -> Result<()> {
    let mut tui = Tui::enter()?;
    let (tx, rx): (Sender<Msg>, Receiver<Msg>) = channel();
    let mut app = App::new(rt.clone(), tx.clone());
    app.goto(page);
    // A background program left by an older version would answer "unknown" to what is new here.
    app.rt.spawn(async {
        if agent::call(Req { op: "state".into(), ..Default::default() }).await.is_ok() {
            let _ = agent::ensure().await;
        }
    });
    if let Some(c) = temp {
        app.submit(Do::AddTemp, c);
    }
    let mut poll = feed(rt, tx.clone(), app.manage.clone());
    look(rt, tx.clone(), app.look.clone());
    std::thread::spawn(move || {
        loop {
            let r = update::check_quietly().filter(|_| !update::DONE.load(std::sync::atomic::Ordering::Relaxed));
            if tx.send(Msg::Update(r, false)).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_secs(60));
        }
    });
    let mut dirty = true;
    let mut drawn = Instant::now();
    loop {
        while let Ok(m) = rx.try_recv() {
            dirty |= app.on(m);
        }
        if let Some(pc) = app.go.take() {
            poll.abort();
            app.pop = None;
            if let Err(e) = super::shell::run(rt, &mut tui, &pc, None) {
                app.say(format!("{e:#}"), false);
            }
            tui.t.clear()?;
            poll = feed(rt, app.tx.clone(), app.manage.clone());
            dirty = true;
        }
        // Redraw only when something changed: the old Windows console is slow, and idle must cost nothing.
        dirty |= tui.resized().is_some();
        if dirty || (app.note.is_some() && drawn.elapsed() > Duration::from_secs(3)) {
            tui.t.draw(|f| app.draw(f))?;
            (dirty, drawn) = (false, Instant::now());
        }
        if !event::poll(Duration::from_millis(40))? {
            continue;
        }
        // Handle everything already typed before drawing: a slow console must never lag behind the keys.
        while event::poll(Duration::ZERO)? {
            let quit = match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    dirty = true;
                    app.key(k)
                }
                Event::Paste(s) => {
                    if let Some(Pop::Input { input, .. }) = &mut app.pop {
                        input.insert(s.trim());
                    }
                    dirty = true;
                    false
                }
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        dirty = true;
                        app.click(m.column, m.row)
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        dirty = true;
                        app.scroll = if m.kind == MouseEventKind::ScrollUp { app.scroll + 3 } else { app.scroll.saturating_sub(3) };
                        false
                    }
                    _ => false,
                },
                _ => false,
            };
            if quit {
                poll.abort();
                return Ok(());
            }
            if app.go.is_some() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn app() -> (tokio::runtime::Runtime, App) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut a = App::new(rt.handle().clone(), channel().0);
        a.mode = Mode::Advanced;
        a.latest = Some(VERSION.into());
        (rt, a)
    }
    fn render(a: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        let b = t.backend().buffer();
        for c in b.content() {
            assert!([Color::Black, Color::White, Color::Gray, Color::DarkGray].contains(&c.fg) && [Color::Black, Color::White].contains(&c.bg), "black and white only");
        }
        (0..h).map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect()).collect()
    }
    fn press(a: &mut App, k: KeyCode) -> bool {
        a.key(KeyEvent::new(k, KeyModifiers::NONE))
    }

    fn sample() -> Snap {
        let pc = |n: &str, t: bool, s: &[&str]| Pc { name: n.into(), terminal: t, shares: s.iter().map(|s| Share { name: s.to_string(), ..Default::default() }).collect(), ..Default::default() };
        Snap {
            agent: agent::State {
                links: vec![LinkInfo {
                    id: "x".into(),
                    name: "WIN7".into(),
                    on: true,
                    online: true,
                    message: "en ligne (Internet)".into(),
                    ms: 42,
                    pcs: vec![pc("WIN7", true, &[]), pc("NAS", false, &["mc"])],
                    drives: vec![agent::Drive { pc: "NAS".into(), name: "mc".into(), letter: Some('Z'), ..Default::default() }],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn every_page_fits_every_size() {
        let (_rt, mut a) = app();
        a.on(Msg::Snap(Box::new(sample())));
        a.cfg.shares = vec!["D:\\un\\dossier\\vraiment\\tres\\long\\pour\\tester\\la\\coupe".into(); 9];
        for m in [Mode::Simple, Mode::Medium, Mode::Advanced] {
        a.mode = m;
        for (w, h) in [(120, 30), (80, 25), (60, 20), (40, 12), (20, 5), (200, 60)] {
            for p in [0, 1, 2, 4, 5, 6, 7] {
                a.goto(p);
                for _ in 0..a.items().len().max(1) {
                    let s = render(&mut a, w, h);
                    if w >= 40 && p != 4 {
                        // the selected row is always visible
                        let label: String = a.items()[a.sel].label.chars().take(8).collect();
                        assert!(s.iter().any(|l| l.contains(label.trim())), "{w}x{h} page {p}: {label}\n{}", s.join("\n"));
                    }
                    press(&mut a, KeyCode::Down);
                }
            }
        }
        }
    }

    #[test]
    fn arrows_reach_everything() {
        let (_rt, mut a) = app();
        a.on(Msg::Snap(Box::new(sample())));
        press(&mut a, KeyCode::Right);
        press(&mut a, KeyCode::Right);
        assert_eq!(a.page, 2);
        let s = render(&mut a, 120, 30).join("\n");
        assert!(s.contains("WIN7") && s.contains("Z: mc") && s.contains("42 ms"), "{s}");
        press(&mut a, KeyCode::Enter);
        assert!(render(&mut a, 120, 30).join("\n").contains("Oublier ce PC"));
        a.enter = None;
        press(&mut a, KeyCode::Enter);
        assert_eq!(a.go.as_deref(), Some("WIN7"));
        a.pop = None;
        assert!(!press(&mut a, KeyCode::Esc));
        assert!(a.page == 0 && press(&mut a, KeyCode::Esc), "Esc on the dashboard closes the panel");
    }

    #[test]
    fn update_buttons_only_where_they_are_useful() {
        let (_rt, mut a) = app();
        let mut s = sample();
        for p in &mut s.agent.links[0].pcs {
            p.version = VERSION.into();
        }
        a.on(Msg::Snap(Box::new(s.clone())));
        assert!(a.updates().is_empty() && !render(&mut a, 120, 32).join("\n").contains("Mettre à jour"));
        a.goto(5);
        let t = render(&mut a, 120, 32).join("\n");
        assert!(t.contains("à jour") && !t.contains("Mettre à jour") && !t.contains("Chercher"), "{t}");
        // One of the two is behind; the other shares files only and cannot be updated from here.
        for p in &mut s.agent.links[0].pcs {
            p.version = "0.1.0".into();
        }
        a.on(Msg::Snap(Box::new(s.clone())));
        a.goto(0);
        let t = render(&mut a, 120, 32).join("\n");
        assert!(t.contains("Mettre à jour PC-Link sur WIN7") && t.contains("0.1.0 -> ") && !t.contains("sur NAS"), "{t}");
        s.agent.links[0].updating = "mise à jour".into();
        a.on(Msg::Snap(Box::new(s)));
        assert!(a.updates().is_empty(), "already under way");
    }

    #[test]
    fn info_page_shows_the_chosen_pc() {
        let (_rt, mut a) = app();
        a.on(Msg::Snap(Box::new(sample())));
        a.act(Do::Look("WIN7".into()));
        assert!(a.look.lock().0, "measured while open");
        let i = Info { name: "WIN7".into(), os: "Windows 7".into(), processor: "Core i5".into(), cores: 4, cpu: 37.0, mem_used: 3 << 30, mem_total: 8 << 30, disks: vec![crate::info::Volume { name: "C:".into(), free: 1 << 30, total: 4 << 30 }], top: vec![crate::info::Program { name: "java".into(), cpu: 30.0, mem: 2 << 30 }], ..Default::default() };
        a.on(Msg::Info("AUTRE".into(), Ok(Info::default())));
        assert!(a.looked.is_none(), "late answer of another PC");
        a.on(Msg::Info("WIN7".into(), Ok(i)));
        let t = render(&mut a, 110, 32).join("\n");
        assert!(t.contains("java                    30 %") && t.contains("37 %") && t.contains("Disque C:") && t.contains("java") && t.contains("42 ms"), "{t}");
        // An older PC-Link does not know the question.
        a.on(Msg::Info("WIN7".into(), Err("opération inconnue (info) : mets PC-Link à jour".into())));
        assert!(render(&mut a, 110, 32).join("\n").contains("après la mise à jour"));
        a.goto(0);
        assert!(!a.look.lock().0, "nothing is measured any more");
    }

    #[test]
    fn simple_mode_shows_the_essentials_only() {
        let (_rt, mut a) = app();
        a.on(Msg::Snap(Box::new(sample())));
        a.mode = Mode::Simple;
        let t = render(&mut a, 110, 32).join("\n");
        assert!(t.contains("Partager ce PC") && t.contains("Mes PC") && !t.contains("Journal") && !t.contains("Accès") && !t.contains("temporaire") && !t.contains("F2"), "{t}");
        press(&mut a, KeyCode::F(2));
        assert!(!a.dash);
        for _ in 0..4 {
            press(&mut a, KeyCode::Right);
            assert!(a.mode.pages().contains(&a.page));
        }
        assert_eq!(a.page, 0, "four pages, then back to the first");
        a.goto(5);
        assert!(a.items().iter().any(|i| i.act == Do::AskMode) && !a.items().iter().any(|i| i.act == Do::Claude));
        // A less common way to connect stays visible when it is the one in use.
        a.goto(1);
        assert!(!a.items().iter().any(|i| i.act == Do::Route));
        a.cfg.route = "lan".into();
        assert!(a.items().iter().any(|i| i.act == Do::Route));
    }

    #[test]
    fn pairing_request_pops_up() {
        let (_rt, mut a) = app();
        let mut s = sample();
        s.server = Some(Status { pending: vec![server::Ask { id: 1, name: "WIN10".into(), number: "482193".into() }], ..Default::default() });
        a.on(Msg::Snap(Box::new(s)));
        let t = render(&mut a, 100, 30).join("\n");
        assert!(t.contains("WIN10 demande le code") && t.contains("4 8 2 1 9 3"), "{t}");
        press(&mut a, KeyCode::Enter);
        assert!(a.pop.is_some(), "a stray Enter must not send the code");
    }

    #[test]
    fn dashboard_shows_the_state_and_survives_mashing() {
        let (_rt, mut a) = app();
        let mut s = sample();
        s.agent.links[0].pcs[1].shares[0] = Share { name: "mc".into(), free: 30 << 30, total: 50 << 30, limit: 50 << 30, ..Default::default() };
        a.on(Msg::Snap(Box::new(s)));
        for i in 0..30u64 {
            a.hist.push_back((i * 40_000, 5_000));
        }
        assert!(render(&mut a, 110, 32).join("\n").contains("tes autres PC"), "home first");
        press(&mut a, KeyCode::F(2));
        let t = render(&mut a, 110, 32).join("\n");
        assert!(t.contains("MES PC") && t.contains("30.0 Go libres (max 50.0 Go)") && t.contains("TRAFIC") && t.contains("QUE FAIRE"), "{t}");
        // Any keys, very fast, never crash nor start two jobs.
        a.busy = Some("démarrage".into());
        for i in 0..600 {
            let k = [KeyCode::Enter, KeyCode::Down, KeyCode::Right, KeyCode::Up, KeyCode::Left, KeyCode::Tab, KeyCode::PageUp, KeyCode::Char('3')][i * 7 % 8];
            if a.go.take().is_some() || k == KeyCode::Enter {
                continue;
            }
            press(&mut a, k);
            render(&mut a, 80 + (i % 40) as u16, 20 + (i % 15) as u16);
        }
        assert_eq!(a.busy.as_deref(), Some("démarrage"));
    }

    /// Never copies here: the real clipboard belongs to the user.
    #[test]
    fn codes_can_be_copied_from_every_page_and_mode() {
        let (_rt, mut a) = app();
        press(&mut a, KeyCode::Char('c'));
        assert!(a.pop.is_none() && a.note.as_ref().unwrap().1.contains("Aucun code"));
        for n in ["A", "B"] {
            a.s.agent.links.push(LinkInfo { name: n.into(), code: format!("pcl2_{n}"), ..Default::default() });
        }
        // Sharing is starting, its code is not there yet: none of these is this PC's.
        a.s.server = Some(server::Status::default());
        assert!(a.codes().iter().all(|c| !c.2));
        a.s.server.as_mut().unwrap().code = "pcl2_moi".into();
        assert!(a.codes()[0].2 && a.codes()[0].1 == "pcl2_moi" && !a.codes()[1].2);
        a.s.server = None;
        for m in [Mode::Simple, Mode::Medium, Mode::Advanced] {
            a.mode = m;
            for p in m.pages() {
                a.goto(*p);
                press(&mut a, KeyCode::Char('C'));
                let Some(Pop::Menu { items, .. }) = a.pop.take() else { panic!("page {p}") };
                assert_eq!(items[1].act, Do::CopyText("pcl2_B".into()));
            }
        }
        // Someone asks to connect: the key must not take that question away.
        a.pop = Some(Pop::Menu { title: "".into(), text: vec![], items: vec![it("Oui", "", Do::Decide(1, true))], sel: 0 });
        a.guard = None;
        press(&mut a, KeyCode::Char('c'));
        assert!(matches!(&a.pop, Some(Pop::Menu { items, .. }) if items[0].act == Do::Decide(1, true)));
        // Typed in a field, it is a letter.
        a.pop = Some(Pop::Input { title: "".into(), hint: "".into(), input: Input::default(), act: Do::AddCode });
        press(&mut a, KeyCode::Char('c'));
        assert!(matches!(&a.pop, Some(Pop::Input { input, .. }) if input.value == "c"));
    }

    /// One key pressed by mistake, or a few, never cuts, removes or opens anything.
    #[test]
    fn risky_actions_ask_first() {
        let (_rt, mut a) = app();
        a.on(Msg::Snap(Box::new(sample())));
        a.s.agent.links[0].code = "pcl2_x".into();
        let acc = |id: &str, t: bool| Access { id: id.into(), name: if id.is_empty() { "".into() } else { "Paul".into() }, terminal: t, shares: vec!["D:\\a".into()], ..Default::default() };
        a.s.server = Some(Status {
            code: "pcl2_moi".into(),
            version: VERSION.into(),
            clients: vec!["BUREAU".into()],
            cfg: Config { terminal: true, shares: vec!["D:\\a".into()], ..Default::default() },
            accesses: vec![server::AccessInfo { access: acc("1", true), ..Default::default() }],
            ..Default::default()
        });
        a.s.auto = true;
        a.cfg = a.s.server.as_ref().unwrap().cfg.clone();
        a.cfg.terminal = false; // the terminal switched off by mistake
        let l = || "x".to_string();
        let save = |x: Access| Do::Save(Box::new(x));
        let risky = [
            Do::NewCode, Do::OldCode, Do::Stop, Do::Start, Do::Disconnect(l()), Do::Forget(l()), Do::Auto, Do::ClaudeOff, Do::Quit,
            Do::Order("rotate", "1".into()), Do::Order("delete", "1".into()),
            save(acc("1", false)), save(Access { paused: true, ..acc("1", true) }), save(Access { shares: vec![], ..acc("1", true) }), save(acc("", false)),
        ];
        for d in risky {
            for (w, h) in [(120, 32), (80, 25), (60, 20)] {
                assert!(!a.act(d.clone()) && a.busy.is_none(), "{d:?} done at once");
                let s = render(&mut a, w, h).join("\n");
                assert!(s.contains("Annuler") || s.contains("OUI"), "{d:?} {w}x{h}\n{s}");
                // The same key again, held down or tapped: nothing.
                for _ in 0..4 {
                    a.enter = None;
                    assert!(!press(&mut a, KeyCode::Enter) && a.busy.is_none(), "{d:?}");
                }
                a.guard = None;
                a.enter = None;
                assert!(!press(&mut a, KeyCode::Enter) && a.busy.is_none() && a.pop.is_none(), "{d:?}: the first answer must be no");
            }
        }
        // A wrong word is a no, « oui » in any case is a yes.
        for (word, yes) in [("non", false), ("o", false), ("Oui", true)] {
            a.act(Do::Forget(l()));
            word.chars().for_each(|c| { press(&mut a, KeyCode::Char(c)); });
            a.enter = None;
            press(&mut a, KeyCode::Enter);
            assert_eq!(a.forgotten.is_some(), yes, "{word}");
        }
        // Forgotten by mistake after all: it can come back.
        a.busy = None;
        a.s.agent.links.clear();
        a.goto(2);
        assert!(a.items().iter().any(|i| i.label == "Remettre WIN7" && i.act == Do::Connect("pcl2_x".into())));
        // What « Appliquer » will do is spelled out, and can be dropped.
        a.act(Do::Start);
        assert!(render(&mut a, 120, 32).join("\n").contains("Terminal DÉSACTIVÉ"));
        a.pop = None;
        a.goto(1);
        assert!(a.items().iter().any(|i| i.act == Do::Revert));
        a.act(Do::Revert);
        assert!(a.cfg.terminal && !a.changed());
        // Adding a folder loses nothing: no question. Neither does closing the window then.
        a.cfg.shares.push("D:\\b".into());
        assert!(a.risk(&Do::Start).is_none());
        a.act(Do::Revert);
        assert!(a.act(Do::Quit));
        // An access is created without asking, and the code changed a moment ago can come back.
        assert!(a.risk(&save(Access { id: "".into(), ..acc("1", true) })).is_none());
        assert!(!a.items().iter().any(|i| i.act == Do::OldCode));
        a.s.server.as_mut().unwrap().undo = 61;
        assert!(a.items().iter().any(|i| i.act == Do::OldCode && i.detail.contains("2 min")));
    }
}
