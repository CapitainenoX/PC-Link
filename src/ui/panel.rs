//! The panel: a menu on the left, one page on the right. Everything runs in background processes,
//! so opening it is immediate and closing it changes nothing.

use super::*;
use crate::agent::{self, LinkInfo, Req};
use crate::common::*;
use crate::server::{self, Config, Status};
use crate::{lan, manage, mount, update};
use anyhow::Result;
use crossterm::event::{self, Event, KeyEventKind, MouseButton, MouseEventKind};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

const PAGES: [&str; 6] = ["Accueil", "Partager ce PC", "Mes PC", "PC du réseau", "Journal", "Réglages"];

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
    DropDisk(usize),
    Route,
    Group,
    Start,
    Stop,
    // remote PCs
    AddCode,
    Link(String),
    Connect(String),
    Disconnect(String),
    Forget(String),
    CopyText(String),
    Explore(char),
    // local network
    Scan,
    Pair(std::net::SocketAddr, String),
    // settings
    Install,
    Uninstall,
    Auto,
    Setup,
    Claude,
    CheckUpdate,
    Update,
    // answers
    Decide(u64, bool),
    Close,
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
}

enum Msg {
    Snap(Box<Snap>),
    Done(Result<String, String>),
    Found(Vec<lan::Found>),
    Number(String, String),
    Code(String, Result<String, String>),
    Update(Option<update::Release>, bool),
}

struct App {
    rt: Handle,
    tx: Sender<Msg>,
    s: Snap,
    ready: bool,
    page: usize,
    inside: bool, // focus: false = menu, true = page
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
            inside: false,
            sel: 0,
            cfg: Config::load().unwrap_or_default(),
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

    fn changed(&self) -> bool {
        self.s.server.as_ref().is_some_and(|s| Config { active: true, ..s.cfg.clone() } != Config { active: true, ..self.cfg.clone() })
    }

    fn route(&self) -> &'static str {
        match self.cfg.route.as_str() {
            "lan" => "réseau local seulement",
            "join" => "groupe d'un autre PC",
            _ => "Internet (partout dans le monde)",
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
            3 => vec![row("À quoi ça sert", "voir les PC de ton Wi-Fi qui ont PC-Link ouvert, et récupérer leur code sans rien recopier.".into())],
            5 => {
                let i = if self.s.installed { format!("■ installé dans {}", manage::install_dir().display()) } else { "□ pas installé : tu l'utilises depuis son fichier".into() };
                vec![row("Version", format!("PC-Link {VERSION}")), row("Installation", i), row("Démarrage auto", format!("{} {}", dot(self.s.auto), if self.s.auto { "activé" } else { "désactivé" }))]
            }
            _ => vec![],
        }
    }

    fn items(&self) -> Vec<Item> {
        let mut v = vec![];
        match self.page {
            0 => {
                if let Some(u) = &self.update {
                    v.push(it(format!("Mettre à jour vers {}", u.version), "télécharge, vérifie et installe", Do::Update));
                }
                if self.s.agent.links.iter().any(|l| l.online && l.pcs.iter().any(|p| p.terminal)) {
                    v.push(it("Ouvrir le terminal", "sur le PC connecté", Do::Terminal(String::new())));
                }
                match &self.s.server {
                    Some(s) if !s.code.is_empty() => v.push(it("Copier le code de ce PC", "à donner à l'autre PC", Do::CopyCode)),
                    Some(_) => v.push(it("Voir le partage en cours", "le code arrive", Do::Page(1))),
                    None => v.push(it("Partager ce PC", "fichiers, terminal, ou les deux", Do::Page(1))),
                }
                v.push(it("Me connecter avec un code", "ajoute un PC distant", Do::AddCode));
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
                    }
                }
                v.push(it(format!("{} Terminal", onoff(self.cfg.terminal)), "l'autre PC peut lancer des commandes ici", Do::ToggleTerm));
                for (i, d) in self.cfg.shares.iter().enumerate() {
                    v.push(it(format!("[x] {}", cut_left(d, 34)), "Entrée pour ne plus le partager", Do::DropDisk(i)));
                }
                v.push(it("[+] Ajouter un dossier ou un disque", "chacun devient un lecteur chez l'autre", Do::AddDisk));
                v.push(it("Accès", self.route(), Do::Route));
                if self.cfg.route == "join" {
                    v.push(it("Code du groupe", if self.cfg.join.is_empty() { "à coller" } else { "à remplacer si le PC principal a changé le sien" }, Do::Group));
                }
                match (&self.s.server, self.changed()) {
                    (None, _) => v.push(it("Démarrer", "continue même si tu fermes cette fenêtre", Do::Start)),
                    (Some(_), true) => v.push(it("Appliquer les changements", "redémarre le partage", Do::Start)),
                    _ => {}
                }
                if self.s.server.is_some() {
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
                        (true, [one]) => format!("{} ms   {}", l.ms, what(one)),
                        (true, _) => format!("{}, {} ms", l.message, l.ms),
                        _ => l.message.clone(),
                    };
                    v.push(it(format!("{} {}", dot(l.online), l.name), detail, Do::Link(l.id.clone())));
                    for (i, p) in l.pcs.iter().enumerate().filter(|_| l.online && l.pcs.len() > 1) {
                        v.push(it(format!("   {} {}", if i + 1 == l.pcs.len() { "└" } else { "├" }, p.name), what(p), if p.terminal { Do::Terminal(p.name.clone()) } else { Do::Link(l.id.clone()) }));
                    }
                }
                v.push(it("[+] Ajouter un PC avec son code", "", Do::AddCode));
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
                v.push(if self.s.installed { it("Désinstaller PC-Link", "tes codes sont gardés", Do::Uninstall) } else { it("Installer PC-Link sur ce PC", "menu Démarrer + commande « pclink »", Do::Install) });
                if cfg!(windows) {
                    v.push(it(format!("{} Démarrage automatique", onoff(self.s.auto)), "partage et connexions reviennent à l'ouverture de session", Do::Auto));
                    v.push(it("Optimiser Windows (admin)", "fichiers de plus de 50 Mo, pare-feu du réseau local", Do::Setup));
                }
                v.push(it("Claude Code : mode auto", "copie le réglage qui lui dit que ces PC sont à toi", Do::Claude));
                v.push(match &self.update {
                    Some(u) => it(format!("Mettre à jour vers {}", u.version), "", Do::Update),
                    None => it("Chercher une mise à jour", "", Do::CheckUpdate),
                });
            }
            _ => {}
        }
        v
    }

    // -------------------------------------------------------- actions

    fn act(&mut self, a: Do) -> bool {
        match a {
            Do::Close => self.pop = None,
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
                if manage::code_file().exists() {
                    let _ = manage::write_code(&c); // never leave a dead code on the Desktop
                }
                Ok(if copy(&c) { "Nouveau code actif et copié. L'ancien ne marche plus" } else { "Nouveau code actif. L'ancien ne marche plus" }.into())
            }),
            Do::ToggleTerm => self.cfg.terminal = !self.cfg.terminal,
            Do::DropDisk(i) => {
                if i < self.cfg.shares.len() {
                    self.cfg.shares.remove(i);
                }
            }
            Do::AddDisk => {
                let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
                self.pop = Some(Pop::Input { title: "Dossier à partager".into(), hint: "Un dossier (D:\\projets), un disque entier (E:\\) ou un partage réseau (\\\\PC\\dossier).".into(), input: Input::new(&cwd), act: Do::AddDisk })
            }
            Do::Route => {
                self.cfg.route = match self.cfg.route.as_str() { "internet" => "lan", "lan" => "join", _ => "internet" }.into();
            }
            Do::Start => {
                if self.cfg.route == "join" && Link::decode(&self.cfg.join).is_err() {
                    return self.act(Do::Group);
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
            Do::Link(id) => {
                if let Some(l) = self.s.agent.links.iter().find(|l| l.id == id).cloned() {
                    self.link_menu(&l);
                }
            }
            Do::Connect(code) => {
                self.pop = None;
                self.goto(2);
                self.agent("connexion", "Connexion lancée", true, Req { op: "add".into(), code, drives: true, ..Default::default() });
            }
            Do::Disconnect(id) => {
                self.pop = None;
                self.agent("déconnexion", "Déconnecté, ses disques sont retirés", false, Req { op: "remove".into(), pc: id, ..Default::default() });
            }
            Do::Forget(id) => {
                self.pop = None;
                self.agent("suppression", "PC oublié", false, Req { op: "forget".into(), pc: id, ..Default::default() });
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
            Do::Decide(id, yes) => {
                self.pop = None;
                self.job("réponse", async move {
                    server::local(Head { op: "decide".into(), id, cmd: if yes { "yes" } else { "no" }.into(), ..Default::default() }).await?;
                    Ok(if yes { "Code envoyé" } else { "Demande refusée" }.into())
                });
            }
            Do::Install => self.job("installation", async { tokio::task::spawn_blocking(manage::install).await? }),
            Do::Uninstall => self.job("désinstallation", manage::uninstall()),
            Do::Auto => {
                let on = !self.s.auto;
                self.job("réglage", async move { manage::set_autostart(on).map(|_| if on { "Démarrage automatique activé" } else { "Démarrage automatique désactivé" }.into()) });
            }
            Do::Setup => self.job("Windows va demander une autorisation", async { tokio::task::spawn_blocking(|| mount::setup().map(|_| "Windows est optimisé".to_string())).await? }),
            Do::Claude => {
                let pcs: Vec<String> = self.s.agent.links.iter().flat_map(|l| if l.pcs.is_empty() { vec![l.name.clone()] } else { l.pcs.iter().map(|p| p.name.clone()).collect() }).collect();
                let ok = copy(&crate::cli::claude_settings(&pcs));
                self.pop = Some(Pop::Menu {
                    title: "Mode auto de Claude Code".into(),
                    text: vec![
                        if ok { "Le réglage est copié." } else { "Copie impossible : tape « pclink ai --settings »." }.into(),
                        String::new(),
                        "Colle-le dans le fichier .claude\\settings.json de ton profil. S'il contient déjà autoMode ou permissions, ajoute seulement les lignes nouvelles.".into(),
                        String::new(),
                        "Il dit à Claude que ces PC sont à toi : il peut y lancer ses tests sans passer en « ignorer les permissions ». Supprimer ou arrêter quelque chose là-bas demande toujours ton accord.".into(),
                    ],
                    items: vec![it("Compris", "", Do::Close)],
                    sel: 0,
                });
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

    fn submit(&mut self, act: Do, v: String) {
        let v = v.trim().trim_matches('"').to_string();
        match act {
            Do::AddDisk => {
                if std::path::Path::new(&v).is_dir() {
                    if !self.cfg.shares.contains(&v) {
                        self.cfg.shares.push(v);
                    }
                } else {
                    self.say(format!("Dossier introuvable : {v}"), false);
                }
            }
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
            items.push(it("Déconnecter", "retire ses disques", Do::Disconnect(l.id.clone())));
        } else {
            items.push(it("Connecter", "", Do::Connect(l.code.clone())));
        }
        items.push(it("Copier son code", "", Do::CopyText(l.code.clone())));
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
        self.inside = p != 4;
        if p == 3 {
            self.scan();
        }
    }

    fn on(&mut self, m: Msg) -> bool {
        match m {
            Msg::Snap(s) => {
                let first = !self.ready;
                self.ready = true;
                if first && let Some(sv) = &s.server {
                    self.cfg = sv.cfg.clone();
                }
                if *s == self.s && !first {
                    return false;
                }
                self.s = *s;
                // Someone on the network asks for the code: show it whatever the page.
                if let Some(a) = self.s.server.as_ref().and_then(|s| s.pending.iter().find(|a| !self.seen.contains(&a.id))).cloned() {
                    self.seen.push(a.id);
                    self.guard = Some(Instant::now());
                    self.pop = Some(Pop::Menu {
                        title: "Demande de code".into(),
                        text: vec![format!("{} demande le code de ce PC.", a.name), String::new(), format!("Nombre :  {}", spaced(&a.number)), String::new(), "Vérifie que l'autre écran affiche le même nombre.".into()],
                        items: vec![it("C'est le même : envoyer le code", "", Do::Decide(a.id, true)), it("Refuser", "", Do::Decide(a.id, false))],
                        sel: 0,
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
            }
        }
        true
    }

    fn key(&mut self, k: KeyEvent) -> bool {
        if k.code == KeyCode::Char('c') && k.modifiers == KeyModifiers::CONTROL {
            return true;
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
            KeyCode::Char(c) => KeyCode::Char("&é\"'(-".chars().position(|x| x == c).map_or(c, |i| (b'1' + i as u8) as char)),
            c => c,
        };
        match (code, self.inside) {
            (KeyCode::Char('q'), _) => return true,
            (KeyCode::Esc | KeyCode::Left, true) => self.inside = false,
            (KeyCode::Esc, false) => return true,
            (KeyCode::Char(c @ '1'..='6'), _) => self.goto(c as usize - '1' as usize),
            (KeyCode::PageUp, _) => self.scroll += 10,
            (KeyCode::PageDown, _) => self.scroll = self.scroll.saturating_sub(10),
            (KeyCode::Up, false) => self.peek((self.page + PAGES.len() - 1) % PAGES.len()),
            (KeyCode::Down, false) => self.peek((self.page + 1) % PAGES.len()),
            (KeyCode::Enter | KeyCode::Right | KeyCode::Tab, false) => self.inside = n > 0,
            (KeyCode::Tab | KeyCode::BackTab, true) => self.inside = false,
            (KeyCode::Up, true) if n > 0 => self.sel = (self.sel + n - 1) % n,
            (KeyCode::Down, true) if n > 0 => self.sel = (self.sel + 1) % n,
            (KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right, true) => {
                if let Some(i) = self.items().get(self.sel) {
                    return self.act(i.act.clone());
                }
            }
            _ => {}
        }
        false
    }

    /// Show a page while moving in the menu, without entering it.
    fn peek(&mut self, p: usize) {
        self.goto(p);
        self.inside = false;
    }

    fn click(&mut self, x: u16, y: u16) -> bool {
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
        self.inside = true;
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
        let wide = a.width >= 80;
        // Title bar, inverted.
        let host = host_name();
        let left = format!(" PC-LINK {VERSION}");
        let right = format!("{host} ");
        let pad = (a.width as usize).saturating_sub(left.chars().count() + right.chars().count());
        text(f, a, Span::styled(format!("{left}{}{right}", " ".repeat(pad)), sel().add_modifier(Modifier::BOLD)));

        // Menu: a column when there is room, a line otherwise.
        let body = if wide {
            for (i, p) in PAGES.iter().enumerate() {
                let r = Rect { x: a.x + 1, y: a.y + 2 + i as u16 * 2, width: 22, height: 1 };
                let on = i == self.page;
                let l = format!("{:<22}", format!(" {} {p}", i + 1));
                text(f, r, Span::styled(l, if on && !self.inside { sel() } else if on { bold() } else { st(MID) }));
                if on && self.inside {
                    text(f, Rect { x: r.x, width: 1, ..r }, Span::styled("█", st(FG)));
                }
                self.hits.push((r, true, i));
            }
            Rect { x: a.x + 24, y: a.y + 1, width: a.width - 24, height: a.height - 3 }
        } else {
            let mut x = a.x;
            for (i, p) in PAGES.iter().enumerate() {
                let l = if i == self.page { format!(" {} {p} ", i + 1) } else { format!(" {} ", i + 1) };
                let w = l.chars().count() as u16;
                let r = Rect { x, y: a.y + 1, width: w, height: 1 };
                text(f, r, Span::styled(l, if i == self.page && !self.inside { sel() } else if i == self.page { bold() } else { st(MID) }));
                self.hits.push((r, true, i));
                x += w;
            }
            Rect { x: a.x, y: a.y + 2, width: a.width, height: a.height - 4 }
        };
        let b = frame(PAGES[self.page], self.inside);
        let r = b.inner(body);
        f.render_widget(b, body);
        let r = Rect { x: r.x + 1, width: r.width.saturating_sub(2), ..r };
        if self.page == 4 { self.draw_logs(f, r) } else { self.draw_page(f, r) }

        let note = Rect { y: a.bottom() - 2, height: 1, ..a };
        if let Some(b) = &self.busy {
            text(f, note, Span::styled(format!(" … {b}"), bold()));
        } else if let Some((_, m, ok)) = self.note.as_ref().filter(|n| n.0.elapsed() < Duration::from_secs(12)) {
            text(f, note, Span::styled(format!(" {}{m}", if *ok { "" } else { "Erreur : " }), bold()));
        }
        let foot = Rect { y: a.bottom() - 1, height: 1, ..a };
        match (&self.pop, self.inside) {
            (Some(Pop::Input { .. }), _) => keys(f, foot, &[("Entrée", "valider"), ("Ctrl+V", "coller"), ("Échap", "annuler")]),
            (Some(Pop::Number { .. }), _) => keys(f, foot, &[("Échap", "cacher")]),
            (_, true) => keys(f, foot, &[("Haut/Bas", "choisir"), ("Entrée", "valider"), ("Gauche", "menu"), ("Q", "fermer")]),
            (_, false) => keys(f, foot, &[("Haut/Bas", "choisir"), ("Entrée", "ouvrir la page"), ("Q", "fermer")]),
        }
        self.draw_pop(f);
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
            for (i, l) in wrap(&v, w.saturating_sub(kw)).into_iter().enumerate() {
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
            let on = i == self.sel && self.inside;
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
                let h = wrap(hint, w as usize - 4);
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
                for (i, x) in items.iter().enumerate() {
                    let row = Rect { y: r.y + (lines.len() + 1 + i) as u16, height: 1, ..r };
                    let l = format!("{:<w$}", cut(&format!(" {}   {}", x.label, x.detail), r.width as usize), w = r.width as usize);
                    text(f, row, Span::styled(l, if i == *s { sel() } else { st(MID) }));
                    self.hits.push((row, false, i));
                }
            }
        }
    }
}

fn spaced(n: &str) -> String {
    n.chars().map(|c| c.to_string()).collect::<Vec<_>>().join(" ")
}

async fn snap() -> Snap {
    let (server, agent) = tokio::join!(server::status(), agent::state());
    let (logs, installed, auto) = tokio::task::spawn_blocking(|| (read_logs(400), manage::installed(), manage::autostart())).await.unwrap_or_default();
    Snap { server, agent, logs, installed, auto }
}

fn feed(rt: &Handle, tx: Sender<Msg>) -> tokio::task::JoinHandle<()> {
    rt.spawn(async move {
        while tx.send(Msg::Snap(Box::new(snap().await))).is_ok() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
}

pub fn run(rt: &Handle, page: usize) -> Result<()> {
    let mut tui = Tui::enter()?;
    let (tx, rx): (Sender<Msg>, Receiver<Msg>) = channel();
    let mut app = App::new(rt.clone(), tx.clone());
    app.goto(page);
    let mut poll = feed(rt, tx.clone());
    std::thread::spawn(move || {
        if let Some(r) = update::check_quietly() {
            let _ = tx.send(Msg::Update(Some(r), false));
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
            if let Err(e) = super::shell::run(rt, &mut tui, &pc) {
                app.say(format!("{e:#}"), false);
            }
            tui.t.clear()?;
            poll = feed(rt, app.tx.clone());
            dirty = true;
        }
        // Redraw only when something changed: the old Windows console is slow, and idle must cost nothing.
        dirty |= tui.resized().is_some();
        if dirty || (app.note.is_some() && drawn.elapsed() > Duration::from_secs(3)) {
            tui.t.draw(|f| app.draw(f))?;
            (dirty, drawn) = (false, Instant::now());
        }
        if event::poll(Duration::from_millis(40))? {
            dirty = true;
            let quit = match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => app.key(k),
                Event::Paste(s) => {
                    if let Some(Pop::Input { input, .. }) = &mut app.pop {
                        input.insert(s.trim());
                    }
                    false
                }
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => app.click(m.column, m.row),
                    MouseEventKind::ScrollUp => {
                        app.scroll += 3;
                        false
                    }
                    MouseEventKind::ScrollDown => {
                        app.scroll = app.scroll.saturating_sub(3);
                        false
                    }
                    _ => {
                        dirty = false;
                        false
                    }
                },
                _ => false,
            };
            if quit {
                poll.abort();
                return Ok(());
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
        let a = App::new(rt.handle().clone(), channel().0);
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
        for (w, h) in [(120, 30), (80, 25), (60, 20), (40, 12), (20, 5), (200, 60)] {
            for p in [0, 1, 2, 4, 5] {
                a.peek(p);
                a.inside = true;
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

    #[test]
    fn arrows_reach_everything() {
        let (_rt, mut a) = app();
        a.on(Msg::Snap(Box::new(sample())));
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Down);
        assert_eq!(a.page, 2);
        press(&mut a, KeyCode::Enter);
        let s = render(&mut a, 120, 30).join("\n");
        assert!(s.contains("WIN7") && s.contains("Z: mc") && s.contains("42 ms"), "{s}");
        press(&mut a, KeyCode::Enter);
        assert!(render(&mut a, 120, 30).join("\n").contains("Oublier ce PC"));
        press(&mut a, KeyCode::Enter);
        assert_eq!(a.go.as_deref(), Some("WIN7"));
        a.pop = None;
        press(&mut a, KeyCode::Left);
        assert!(press(&mut a, KeyCode::Esc), "Esc on the menu closes the panel");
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
}
