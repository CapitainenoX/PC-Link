//! PC-Link — use remote computers as if they were plugged into this one.
//!
//!   pclink                 the panel
//!   pclink terminal        terminals of the connected PCs
//!   pclink <command>       run it on the connected PC (scripts, AI agents)

mod agent;
mod ai;
mod cli;
mod common;
mod console;
mod info;
mod lan;
mod manage;
mod mount;
mod p2p;
mod proxy;
mod pty;
mod quota;
mod server;
mod transport;
mod tunnel;
mod ui;
mod update;

use anyhow::{Context, Result, bail};
use common::*;
use server::Config;
use std::io::IsTerminal;
use std::time::{Duration, Instant};

const HELP: &str = r#"PC-LINK : tes autres PC, comme s'ils étaient branchés à celui-ci.

  pclink                          ouvre le panel (flèches + Entrée)
  pclink terminal [PC]            terminaux du PC connecté, avec onglets
  pclink <commande>               exécute la commande sur le PC connecté

EXÉCUTER (scripts, agents IA)
  pclink cargo build              sortie en direct, vrai code de retour
  pclink "Get-Process | select -First 5"      PowerShell : mets la ligne entre guillemets
  pclink exec [options] -- <commande>         si la commande porte le nom d'une commande pclink
      --pc NOM       choisir le PC            --cmd          utiliser CMD au lieu de PowerShell
      --cwd DOSSIER  dossier là-bas           --timeout N    arrêter après N secondes (code 124)
  pclink open Z:\projet\start.bat            l'exécute sur le PC du disque, dans un terminal
      (dans l'explorateur : clic droit, « Exécuter avec PC-Link »)
  Depuis un disque monté (Z:\projet), la commande s'exécute dans le même dossier là-bas.
  Code 255 = PC-Link n'a pas pu exécuter la commande.

TERMINAUX OUVERTS (y compris ceux ouverts là-bas par quelqu'un d'autre)
  pclink terminals                liste, ex. « w4242  PC  Minecraft server »
  pclink screen w4242             affiche son écran
  pclink type w4242 say bonjour   y tape une ligne, puis affiche l'écran

AGENTS IA
  pclink ai                       prompt à donner à une IA pour qu'elle sache s'en servir
  pclink ai --settings            réglage pour le mode auto de Claude Code (le panel le pose tout seul)

FICHIERS
  pclink put FICHIER [DEST]       envoyer      pclink get FICHIER [DEST]    recevoir
  Les dossiers partagés sont aussi montés en disques (Z:, Y:...).

SE CONNECTER
  pclink connect CODE [CODE...]   connecte et monte les disques (reste actif en arrière-plan)
  pclink temp CODE                session temporaire : déconnecté à la fermeture de la fenêtre
  pclink disconnect [PC]          pclink status [--json]
  pclink info [PC] [--json]       matériel, processeur, mémoire, disques, programmes
  pclink find                     PC du réseau local ; pclink find NOM = récupérer son code

PARTAGER CE PC
  pclink share [DOSSIER...]       partage le terminal et ces dossiers, puis affiche le code
      --files        fichiers seulement       --terminal     terminal seulement
      --cloudflare   passer par Cloudflare (secours)
      --max GO       place maximum que les autres peuvent utiliser par dossier
      --lan          réseau local seulement   --join CODE    ajouter ce PC au groupe d'un autre
  pclink code [--new] [--file]    afficher le code / le changer / le mettre dans un TXT (Bureau)
  pclink code --undo              remettre l'ancien code, dans les 10 minutes après un changement
  pclink stop                     arrêter le partage

PLUSIEURS CODES (chacun ses dossiers et ses droits ; --pc NOM pour un PC que tu gères)
  pclink access                   liste
  pclink access add NOM [DOSSIER...] [--terminal] [--admin] [--max GO]     affiche le code
  pclink access code NOM [--new]  pclink access pause|resume|remove NOM

PC-LINK
  pclink install [--check] | uninstall      pclink autostart on|off
  pclink update [PC]              met à jour ce PC, ou un PC connecté (son code ne change pas)
  pclink setup                    pclink logs [N]             pclink version

  PCLINK_CODE=... ou --code CODE : utiliser un code sans l'enregistrer.
"#;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[allow(deprecated)] // ring builds for Windows 7; the traffic itself is protected by Noise
    let _ = rustls::crypto::ring::default_provider().install_default();
    // One-shot commands need no thread pool: they start faster without it.
    let heavy = matches!(args.first().map(|s| s.as_str()), None | Some("serve" | "agent" | "terminal" | "panel" | "t" | "open"));
    let mut b = if heavy { tokio::runtime::Builder::new_multi_thread() } else { tokio::runtime::Builder::new_current_thread() };
    let rt = b.enable_all().build().expect("runtime");
    let code = match run(&rt, args) {
        Ok(c) => c,
        Err(e) => {
            // It may quote another PC.
            eprintln!("pclink : {}", format!("{e:#}").replace(|c: char| c.is_control() && c != '\n', ""));
            common::log("client", "WARN", &format!("{e:#}"));
            hold_window();
            255
        }
    };
    rt.shutdown_background();
    std::process::exit(code);
}

/// Asked only of a person: a script says what it wants. `--yes` skips it.
fn sure(args: &[String], what: &str) -> bool {
    if args.iter().any(|a| a == "--yes") || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return true;
    }
    eprint!("{what}\nTape OUI pour confirmer : ");
    let mut l = String::new();
    let _ = std::io::stdin().read_line(&mut l);
    let yes = l.trim().eq_ignore_ascii_case("oui");
    if !yes {
        eprintln!("Rien n'a été changé.");
    }
    yes
}

/// An old copy left somewhere must not show an old PC-Link: run the version this PC uses, right here.
fn hand_over(args: &[String]) -> Result<Option<i32>> {
    let Some(exe) = manage::newer_copy() else { return Ok(None) };
    match std::process::Command::new(&exe).args(args).env("PCLINK_HANDED", "1").status() {
        Ok(s) => Ok(Some(s.code().unwrap_or(1))),
        Err(e) => {
            common::log("client", "WARN", &format!("{} ne démarre pas ({e}), je continue avec {VERSION}", exe.display()));
            Ok(None)
        }
    }
}

/// Opened by double-click: keep the window open long enough to read the error.
fn hold_window() {
    #[cfg(windows)]
    {
        let mut p = [0u32; 2];
        let alone = unsafe { windows_sys::Win32::System::Console::GetConsoleProcessList(p.as_mut_ptr(), 2) } == 1;
        if alone && std::io::stdin().is_terminal() {
            eprintln!("\nEntrée pour fermer.");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
    }
}

/// Options before the first plain word; the rest is left exactly as typed.
struct Opts {
    flags: Vec<(String, String)>,
    rest: Vec<String>,
}
impl Opts {
    fn parse(args: &[String], valued: &[&str], stop_at_word: bool) -> Result<Opts> {
        let mut o = Opts { flags: vec![], rest: vec![] };
        let mut i = args.iter();
        while let Some(a) = i.next() {
            if a == "--" {
                o.rest.extend(i.cloned());
                break;
            }
            if let Some(f) = a.strip_prefix("--") {
                let (k, v) = f.split_once('=').map(|(k, v)| (k, Some(v.to_string()))).unwrap_or((f, None));
                let v = match v {
                    Some(v) => v,
                    None if valued.contains(&k) => i.next().cloned().with_context(|| format!("--{k} attend une valeur"))?,
                    None => String::new(),
                };
                o.flags.push((k.into(), v));
            } else {
                o.rest.push(a.clone());
                if stop_at_word {
                    o.rest.extend(i.cloned());
                    break;
                }
            }
        }
        Ok(o)
    }
    fn has(&self, k: &str) -> bool {
        self.flags.iter().any(|f| f.0 == k)
    }
    fn get(&self, k: &str) -> String {
        self.flags.iter().find(|f| f.0 == k).map(|f| f.1.clone()).unwrap_or_default()
    }
    fn code(&self) -> String {
        if self.has("code") { self.get("code") } else { std::env::var("PCLINK_CODE").unwrap_or_default() }
    }
}

/// Rebuild the command line: one argument is taken as is, several keep their spaces quoted.
fn command_line(v: &[String]) -> String {
    if let [one] = v {
        return one.clone();
    }
    v.iter().map(|a| if a.is_empty() || (a.contains(char::is_whitespace) && !a.contains('"')) { format!("\"{a}\"") } else { a.clone() }).collect::<Vec<_>>().join(" ")
}

const VALUED: [&str; 7] = ["max", "pc", "host", "code", "cwd", "timeout", "join"];

fn exec(rt: &tokio::runtime::Runtime, args: &[String]) -> Result<i32> {
    let o = Opts::parse(args, &VALUED, true)?;
    let known = ["pc", "host", "code", "cwd", "timeout", "cmd"];
    if let Some(f) = o.flags.iter().find(|f| !known.contains(&f.0.as_str())) {
        bail!("option inconnue : --{} (voir pclink help)", f.0);
    }
    if o.rest.is_empty() {
        bail!("quelle commande ? exemple : pclink exec -- hostname");
    }
    let pc = if o.has("host") { o.get("host") } else { o.get("pc") };
    let h = Head { op: "exec".into(), cmd: command_line(&o.rest), cwd: o.get("cwd"), shell: if o.has("cmd") { "cmd".into() } else { String::new() }, ..Default::default() };
    rt.block_on(cli::exec(&o.code(), &pc, h, o.get("timeout").parse().unwrap_or(0)))
}

fn run(rt: &tokio::runtime::Runtime, args: Vec<String>) -> Result<i32> {
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let Some(cmd) = args.first().cloned() else {
        if tty {
            if let Some(c) = hand_over(&args)? {
                return Ok(c);
            }
            manage::repair();
            ui::panel::run(rt.handle(), 0, None)?;
        } else {
            print!("{HELP}");
        }
        return Ok(0);
    };
    let rest = &args[1..];
    if matches!(cmd.as_str(), "panel" | "dashboard" | "terminal" | "t" | "open") && let Some(c) = hand_over(&args)? {
        return Ok(c);
    }
    match cmd.as_str() {
        "help" | "--help" | "-h" | "/?" => print!("{HELP}"),
        "version" | "--version" | "-V" => println!("pclink {VERSION}"),
        "panel" | "dashboard" => {
            manage::repair();
            ui::panel::run(rt.handle(), 0, None)?
        }
        "terminal" | "t" => {
            if !tty {
                bail!("le terminal s'ouvre dans une vraie console. Pour un script : pclink <commande>");
            }
            let mut t = ui::Tui::enter()?;
            ui::shell::run(rt.handle(), &mut t, rest.first().map(|s| s.as_str()).unwrap_or(""), None)?;
        }
        "open" => {
            if !tty {
                bail!("« open » s'ouvre dans une vraie console. Pour un script : pclink <commande>");
            }
            let s = rt.block_on(cli::start(rest.first().context("usage : pclink open FICHIER (sur un disque PC-Link)")?))?;
            // Not on the drive: it could not be taken away while this window is open.
            let _ = std::env::set_current_dir(common::state_dir());
            let mut t = ui::Tui::enter()?;
            ui::shell::run(rt.handle(), &mut t, &s.pc.clone(), Some(s))?;
        }
        "exec" | "run" => return exec(rt, rest),
        "put" | "get" => {
            let o = Opts::parse(rest, &VALUED, false)?;
            let src = o.rest.first().with_context(|| format!("usage : pclink {cmd} FICHIER [DESTINATION]"))?.clone();
            let base = src.rsplit(['\\', '/']).next().unwrap_or(&src).to_string();
            let m = if cmd == "put" {
                let dst = o.rest.get(1).cloned().unwrap_or(base.clone());
                let dst = if dst.ends_with(['\\', '/']) { format!("{dst}{base}") } else { dst };
                rt.block_on(cli::upload(&o.code(), &o.get("pc"), &src, &dst))?
            } else {
                rt.block_on(cli::download(&o.code(), &o.get("pc"), &src, o.rest.get(1).map(|s| s.as_str()).unwrap_or(".")))?
            };
            println!("{m}");
        }
        "watch-console" => console::watch(rest.first().and_then(|p| p.parse().ok()).context("PID ?")?)?,
        "terminals" | "screen" | "type" => {
            let o = Opts::parse(rest, &VALUED, true)?;
            // The two that only look never take a code: allowed without a check for an AI, they must
            // not be able to reach a PC the user did not connect.
            let (code, pc) = (if cmd == "type" { o.code() } else { String::new() }, o.get("pc"));
            if cmd == "terminals" {
                for (p, t) in rt.block_on(cli::terminals(&code))? {
                    println!("{:<8} {:<16} {}{}", term_name(t.id), p, t.title, if t.foreign { "  (déjà ouvert là-bas)" } else { "" });
                }
                return Ok(0);
            }
            let id = o.rest.first().and_then(|s| term_id(s)).with_context(|| format!("usage : pclink {cmd} NUMÉRO (voir pclink terminals)"))?;
            let line = (cmd == "type").then(|| command_line(&o.rest[1..]));
            println!("{}", rt.block_on(cli::screen(&code, &pc, id, line))?);
        }
        "ai" => {
            let links = rt.block_on(agent::state()).links;
            if rest.iter().any(|a| a == "--settings") { println!("{}", ai::claude_settings(&ai::names(&links))) } else { println!("{}", ai::prompt(&links)) }
        }
        "access" => return rt.block_on(access(&Opts::parse(rest, &VALUED, false)?)),
        #[cfg(debug_assertions)] // tests: what the panel sends when settings are applied
        "__configure" => println!("{}", rt.block_on(server::local(Head { op: "configure".into(), cmd: std::fs::read_to_string(&rest[0])?, ..Default::default() }))?),
        "temp" => {
            let code = rest.first().context("usage : pclink temp CODE")?;
            Link::decode(code)?;
            if tty {
                ui::panel::run(rt.handle(), 0, Some(code.clone()))?;
            } else {
                // From a script: connected until this command is stopped or its input closes.
                let (_, _held) = rt.block_on(agent::temporary(code))?;
                println!("connecté, jusqu'à l'arrêt de cette commande");
                let _ = std::io::stdin().read_line(&mut String::new());
            }
        }
        "connect" | "c" => return rt.block_on(connect(&Opts::parse(rest, &VALUED, false)?)),
        "disconnect" => {
            let pc = rest.first().cloned().unwrap_or_default();
            rt.block_on(async {
                agent::ensure().await?;
                agent::call(agent::Req { op: "remove".into(), pc: pc.clone(), ..Default::default() }).await?;
                if pc.is_empty() {
                    agent::call(agent::Req { op: "stop".into(), ..Default::default() }).await?;
                }
                anyhow::Ok(())
            })?;
            println!("déconnecté");
        }
        "info" => return rt.block_on(info(&Opts::parse(rest, &VALUED, false)?)),
        "status" => rt.block_on(status(rest.iter().any(|a| a == "--json")))?,
        "find" => return rt.block_on(find(rest.first().map(|s| s.as_str()))),
        "share" => return rt.block_on(share(&Opts::parse(rest, &VALUED, false)?)),
        "serve" => rt.block_on(server::run(Config::load().unwrap_or_default()))?,
        "agent" => {
            manage::repair();
            rt.block_on(agent::run())?
        }
        "up" => rt.block_on(manage::up())?,
        "stop" if !sure(rest, "Arrêter le partage ? Les PC connectés perdent leurs disques et leurs terminaux.") => {}
        "stop" => println!("{}", if rt.block_on(manage::stop_server()) { "partage arrêté" } else { "aucun partage en cours" }),
        "code" if rest.iter().any(|a| a == "--undo") => {
            println!("{}", rt.block_on(server::local(Head { op: "unrotate".into(), ..Default::default() }))?["code"].as_str().unwrap_or(""));
        }
        "code" if rest.iter().any(|a| a == "--new") && !sure(rest, "Changer le code ? L'ancien ne marchera plus : tous les PC qui l'utilisent sont coupés.") => {}
        "code" => {
            let new = rest.iter().any(|a| a == "--new");
            let c = rt.block_on(async {
                if new {
                    let v = server::local(Head { op: "rotate".into(), ..Default::default() }).await?;
                    return Ok(v["code"].as_str().unwrap_or("").to_string());
                }
                let s = server::status().await.context("aucun partage en cours sur ce PC (pclink share)")?;
                if s.code.is_empty() {
                    bail!("{} : le code n'est pas encore prêt", s.message);
                }
                Ok(s.code)
            })?;
            println!("{c}");
            if rest.iter().any(|a| a == "--file") {
                eprintln!("{}", manage::write_code(&c)?);
            }
            if tty && ui::copy(&c) {
                eprintln!("(copié)");
            }
        }
        "install" if rest.iter().any(|a| a == "--check") => {
            let c = manage::check();
            if c.is_empty() {
                println!("version portable : rien n'est installé (pclink install pour installer)");
            }
            for c in &c {
                println!("[{}] {:<15}{}", if c.ok { "x" } else { "!" }, c.name, c.info);
            }
            return Ok(i32::from(c.is_empty() || c.iter().any(|c| !c.ok && c.name != "Réseau")));
        }
        "install" => println!("{}", manage::install()?),
        "uninstall" if !sure(rest, "Désinstaller PC-Link ? Le partage et les connexions s'arrêtent.") => {}
        "uninstall" => println!("{}", rt.block_on(manage::uninstall())?),
        "autostart" => {
            match rest.first().map(|s| s.as_str()) {
                Some("on") => manage::set_autostart(true)?,
                Some("off") => manage::set_autostart(false)?,
                _ => {}
            }
            println!("démarrage automatique : {}", if manage::autostart() { "activé" } else { "désactivé" });
        }
        "setup" => {
            mount::setup()?;
            println!("Windows est optimisé");
        }
        "next-code" => println!("{}", manage::next_code()?),
        "restart-soon" => manage::spawn_background(&["restart"])?,
        "restart" => rt.block_on(manage::restart())?,
        "update" if !rest.is_empty() => {
            let o = Opts::parse(rest, &VALUED, false)?;
            let pc = if o.has("pc") { o.get("pc") } else { o.rest.first().cloned().unwrap_or_default() };
            eprintln!("mise à jour de {pc}… (1 à 2 minutes)");
            let v = rt.block_on(async {
                agent::ensure().await?;
                cli::terminals("").await?; // waits until the PCs are connected
                agent::call(agent::Req { op: "update".into(), pc: pc.clone(), ..Default::default() }).await
            })?;
            println!("{}", v["message"].as_str().unwrap_or(""));
        }
        "update" => match update::check()? {
            Some(r) => {
                println!("{}", update::apply(&r)?);
                rt.block_on(manage::refresh_agent());
            }
            None => println!("PC-Link {VERSION} est à jour"),
        },
        "logs" => {
            for (who, l) in read_logs(rest.first().and_then(|n| n.parse().ok()).unwrap_or(40)) {
                println!("{who:<8} {l}");
            }
        }
        _ => return exec(rt, &args),
    }
    Ok(0)
}

async fn connect(o: &Opts) -> Result<i32> {
    let mut codes = o.rest.clone();
    if codes.is_empty() {
        codes.extend(Some(o.code()).filter(|c| !c.is_empty()));
    }
    if codes.is_empty() {
        bail!("usage : pclink connect CODE");
    }
    for c in &codes {
        Link::decode(c)?;
    }
    agent::ensure().await?;
    let mut ids = vec![];
    for c in &codes {
        let v = agent::call(agent::Req { op: "add".into(), code: c.clone(), drives: !o.has("no-drive"), ..Default::default() }).await?;
        ids.push(v["id"].as_str().unwrap_or("").to_string());
    }
    // Wait until every PC is online and its drives are there.
    let t = Instant::now();
    let mut said = String::new();
    loop {
        let s = agent::state().await;
        let l: Vec<_> = s.links.iter().filter(|l| ids.contains(&l.id)).collect();
        let done = |l: &agent::LinkInfo| l.message.contains("refusé") || (l.online && (o.has("no-drive") || l.drives.len() >= l.pcs.iter().map(|p| p.shares.len()).sum()));
        if (l.len() == ids.len() && l.iter().all(|l| done(l))) || t.elapsed() > Duration::from_secs(600) {
            let mut ok = true;
            for l in l {
                if !l.online {
                    ok = false;
                    eprintln!("{} : {}", l.name, l.message);
                    continue;
                }
                for p in &l.pcs {
                    println!("{} : {} ({})", p.name, p.roles(), l.route);
                    for d in l.drives.iter().filter(|d| d.pc == p.name) {
                        match d.letter {
                            Some(c) => println!("  {c}: = {}", d.name),
                            None => println!("  {} : {}", d.name, d.error),
                        }
                    }
                }
            }
            return Ok(if ok { 0 } else { 1 });
        }
        if let Some(m) = l.iter().find(|l| !l.online).map(|l| l.message.clone()).filter(|m| *m != said) {
            eprintln!("{m}…");
            said = m;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
}

/// Codes for other people, on this PC or (`--pc`) on one we manage.
async fn access(o: &Opts) -> Result<i32> {
    let pc = o.get("pc");
    let send = async |op: &str, cmd: String| -> Result<serde_json::Value> {
        let h = Head { op: op.into(), cmd, ..Default::default() };
        if pc.is_empty() { server::local(h).await } else { transport::ask(agent::open(&pc, h).await?).await }
    };
    let s: server::Status = serde_json::from_value(send("status", String::new()).await?)?;
    let (what, name) = (o.rest.first().map_or("list", |s| s.as_str()), o.rest.get(1).cloned().unwrap_or_default());
    let find = || s.accesses.iter().find(|a| a.access.name.eq_ignore_ascii_case(&name)).with_context(|| format!("aucun accès « {name} »"));
    let order = |what: &str, a: &server::Access| serde_json::json!({ "do": what, "access": a }).to_string();
    match what {
        "list" => {
            println!("{:<20} {}", "(code principal)", s.cfg.main().level());
            for a in &s.accesses {
                println!("{:<20} {} : {}{}", a.access.name, a.access.level(), a.access.shares.join(", "), if a.access.paused { " (en pause)" } else { "" });
            }
        }
        "add" => {
            if name.is_empty() || s.accesses.iter().any(|a| a.access.name.eq_ignore_ascii_case(&name)) {
                bail!("donne un nom qui n'est pas déjà pris : pclink access add NOM [DOSSIER...] [--terminal] [--admin] [--max GO]");
            }
            let mut a = server::Access { name, terminal: o.has("terminal") || o.has("admin"), admin: o.has("admin"), shares: o.rest[2..].to_vec(), ..Default::default() };
            if pc.is_empty() {
                for d in a.shares.iter_mut() {
                    *d = server::strip_verbatim(&std::path::Path::new(d.as_str()).canonicalize().with_context(|| format!("dossier introuvable : {d}"))?);
                }
            }
            if o.has("max") {
                let gb: f64 = o.get("max").replace(',', ".").parse().ok().context("--max attend un nombre de Go")?;
                for d in a.shares.clone() {
                    a.set_limit(&d, gb);
                }
            }
            println!("{}", send("access", order("save", &a)).await?["code"].as_str().unwrap_or(""));
        }
        "code" => {
            let a = find()?;
            if o.has("new") { println!("{}", send("access", order("rotate", &a.access)).await?["code"].as_str().unwrap_or("")) } else { println!("{}", a.code) }
        }
        "pause" | "resume" => {
            send("access", order("save", &server::Access { paused: what == "pause", ..find()?.access.clone() })).await?;
            println!("fait");
        }
        "remove" => {
            send("access", order("delete", &find()?.access)).await?;
            println!("supprimé, connexions coupées");
        }
        _ => bail!("pclink access [list | add | code | pause | resume | remove] (voir pclink help)"),
    }
    Ok(0)
}

/// What a PC is made of and how busy it is: this one, or one we are connected to.
async fn info(o: &Opts) -> Result<i32> {
    let pc = if o.has("pc") { o.get("pc") } else { o.rest.first().cloned().unwrap_or_default() };
    let i = if pc.is_empty() {
        tokio::task::spawn_blocking(|| info::Meter::default().read(&host_name(), true)).await?
    } else {
        serde_json::from_value(transport::ask(agent::open(&pc, Head { op: "info".into(), ..Default::default() }).await?).await?)?
    };
    if o.has("json") {
        println!("{}", serde_json::to_string_pretty(&i)?);
        return Ok(0);
    }
    for (k, v) in ui::panel::info_rows(&i) {
        println!("{k:<14}{v}");
    }
    Ok(0)
}

async fn status(json: bool) -> Result<()> {
    let (sv, ag) = tokio::join!(server::status(), agent::state());
    if json {
        let mut v = serde_json::json!({ "share": sv, "links": ag.links });
        // Codes are secrets: this output ends up in logs and AI conversations.
        for l in v["links"].as_array_mut().into_iter().flatten() {
            l.as_object_mut().map(|o| o.remove("code"));
        }
        if let Some(s) = v["share"].as_object_mut() {
            s.remove("code");
            s.get_mut("cfg").and_then(|c| c.as_object_mut()).map(|c| c.remove("join"));
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    match &sv {
        Some(s) => println!("Ce PC : {} ({}), {} PC connecté(s)", s.message, s.cfg.roles(), s.clients.len()),
        None => println!("Ce PC : rien n'est partagé"),
    }
    for l in &ag.links {
        println!("{} {} : {}{}", if l.online { "■" } else { "□" }, l.name, l.message, if l.online { format!(", {} ms", l.ms) } else { String::new() });
        for p in l.pcs.iter().filter(|_| l.online) {
            let d: Vec<String> = l.drives.iter().filter(|d| d.pc == p.name).filter_map(|d| Some(format!("{}: {}", d.letter?, d.name))).collect();
            println!("    {} : {}  {}", p.name, p.roles(), d.join("  "));
        }
    }
    Ok(())
}

async fn find(name: Option<&str>) -> Result<i32> {
    let v = lan::scan().await;
    let Some(name) = name else {
        if v.is_empty() {
            println!("aucun PC trouvé (il doit être en train de partager, pare-feu accepté)");
        }
        for f in v {
            println!("{}  {}", f.name, f.addr.map(|a| a.ip().to_string()).unwrap_or_default());
        }
        return Ok(0);
    };
    let f = v.into_iter().find(|f| f.name.eq_ignore_ascii_case(name)).with_context(|| format!("{name} n'est pas sur le réseau"))?;
    let code = lan::request_code(f.addr.context("adresse")?, |n| eprintln!("Va sur {} et valide si son écran affiche : {n}", f.name)).await?;
    println!("{code}");
    Ok(0)
}

async fn share(o: &Opts) -> Result<i32> {
    let mut c = Config::load().unwrap_or_default();
    if !o.rest.is_empty() || !o.flags.is_empty() {
        let mut dirs = vec![];
        for d in &o.rest {
            dirs.push(server::strip_verbatim(&std::path::Path::new(d).canonicalize().with_context(|| format!("dossier introuvable : {d}"))?));
        }
        if dirs.is_empty() && !o.has("terminal") {
            dirs = if c.shares.is_empty() { vec![std::env::current_dir()?.display().to_string()] } else { c.shares.clone() };
        }
        c.shares = dirs;
        c.terminal = !o.has("files");
        if o.has("max") {
            let gb: f64 = o.get("max").trim_end_matches(|c: char| c.is_alphabetic() || c == ' ').replace(',', ".").parse().ok().filter(|g| *g >= 0.0).context("--max attend un nombre de Go")?;
            for d in &c.shares.clone() {
                c.set_limit(d, gb);
            }
        }
        c.route = if o.has("join") { "join" } else if o.has("lan") { "lan" } else if o.has("cloudflare") { "cloudflare" } else { "internet" }.into();
        c.join = o.get("join");
        if o.has("join") {
            Link::decode(&c.join)?;
        }
    } else if c.shares.is_empty() {
        c.shares = vec![std::env::current_dir()?.display().to_string()];
    }
    let mut s = manage::start_server(c).await?;
    let t = Instant::now();
    let mut said = String::new();
    while !s.online && t.elapsed() < Duration::from_secs(150) {
        if s.message != said {
            eprintln!("{}…", s.message);
            said = s.message.clone();
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        s = server::status().await.context("le partage s'est arrêté (voir pclink logs)")?;
    }
    if !s.online {
        bail!("{}", s.message);
    }
    eprintln!("{}. Le partage continue en arrière-plan (pclink stop pour l'arrêter).", s.message);
    if !s.code.is_empty() {
        println!("{}", s.code);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn command_is_kept_as_typed() {
        assert_eq!(command_line(&v(&["Get-Date; ls"])), "Get-Date; ls");
        assert_eq!(command_line(&v(&["git", "commit", "-m", "a b"])), "git commit -m \"a b\"");
        let o = Opts::parse(&v(&["--pc", "A", "cargo", "test", "--release", "--", "x"]), &VALUED, true).unwrap();
        assert_eq!((o.get("pc").as_str(), o.rest.len()), ("A", 5));
    }
}
