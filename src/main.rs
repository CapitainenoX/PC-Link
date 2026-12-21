//! PC-Link — use a remote computer as if it were a drive plugged next to you.
//!
//!   pclink serve [DIR]        share DIR (default: current dir) through a Cloudflare tunnel
//!   pclink connect <CODE>     mount it as a drive + open remote terminals
//!   pclink exec -- <cmd>      run one command remotely (for scripts and AI agents)
//!   pclink shell              raw remote shell in the current console

mod common;
mod mount;
mod proxy;
mod remote;
mod server;
mod tunnel;
mod ui;

use anyhow::{Context, Result, bail};
use common::{Link, Session};
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

const HELP: &str = "\
\x1b[1;38;2;255;181;46m◆ PC-LINK\x1b[0m  ton PC, ailleurs — comme un disque branché à côté

\x1b[1mSur la machine à partager\x1b[0m
  pclink serve [DOSSIER]           partage le dossier (défaut : dossier courant)
      --no-tunnel                  pas de Cloudflare (test local)      --lan   écoute sur le réseau local
      --port N   --shell \"bash\"    --headless (sans interface, pour un service)

\x1b[1mSur ton PC\x1b[0m
  pclink connect <CODE>            monte le disque + terminaux distants
      --drive Z                    lettre voulue      --no-mount   terminaux seulement      --headless
  pclink exec [--cwd D] -- <cmd>   lance une commande là-bas (code retour conservé) — idéal pour les agents IA
  pclink shell [ID]                shell distant brut ici (ID = rejoindre un terminal existant)
  pclink sessions | kill ID        terminaux vivants sur le serveur (partagés, persistants)
  pclink status | disconnect       session active / démonter
  pclink setup                     (Windows, une fois, admin) gros fichiers > 50 Mo + WebClient auto

  Le code peut aussi venir de --code CODE ou de la variable PCLINK_CODE.
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime");
    let code = match run(&rt, args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("\x1b[38;2;255;120;112m✕\x1b[0m {e:#}");
            1
        }
    };
    rt.shutdown_timeout(Duration::from_millis(300));
    std::process::exit(code);
}

struct Args {
    pos: Vec<String>,
    flags: Vec<(String, Option<String>)>,
    rest: Vec<String>,
}

const VALUED: [&str; 6] = ["--port", "--shell", "--drive", "--code", "--cwd", "--root"];

fn parse(args: Vec<String>) -> Args {
    let mut a = Args { pos: vec![], flags: vec![], rest: vec![] };
    let mut it = args.into_iter();
    while let Some(x) = it.next() {
        if x == "--" {
            a.rest = it.collect();
            break;
        } else if let Some((k, v)) = x.split_once('=').filter(|_| x.starts_with("--")) {
            a.flags.push((k.into(), Some(v.into())));
        } else if VALUED.contains(&x.as_str()) {
            a.flags.push((x, it.next()));
        } else if x.starts_with("--") || (x.starts_with('-') && x.len() == 2) {
            a.flags.push((x, None));
        } else {
            a.pos.push(x);
        }
    }
    a
}

impl Args {
    fn has(&self, f: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == f)
    }
    fn val(&self, f: &str) -> Option<String> {
        self.flags.iter().find(|(k, _)| k == f).and_then(|(_, v)| v.clone())
    }
}

fn run(rt: &tokio::runtime::Runtime, args: Vec<String>) -> Result<i32> {
    let mut a = parse(args);
    if a.pos.is_empty() && a.rest.is_empty() && !a.has("-h") && !a.has("--help") && std::io::stdin().is_terminal() {
        return menu(rt);
    }
    if a.pos.is_empty() {
        print!("{HELP}");
        return Ok(0);
    }
    let cmd = a.pos.remove(0);
    let link_from = |a: &Args, p: Option<String>| -> Result<Link> {
        let l = link_from(a, p)?;
        rt.block_on(common::prepare_dns(&l));
        Ok(l)
    };
    match cmd.as_str() {
        "serve" | "server" | "share" => serve(rt, &a),
        "connect" | "c" => {
            let link = link_from(&a, a.pos.first().cloned())?;
            connect(rt, link, &a)
        }
        "exec" | "x" => {
            let link = link_from(&a, None)?;
            let mut cmdline = a.rest.clone();
            if cmdline.is_empty() {
                cmdline = a.pos.clone();
            }
            if cmdline.is_empty() {
                bail!("usage : pclink exec -- <commande>");
            }
            let cwd = a.val("--cwd").unwrap_or_else(|| Session::load().map(|s| remote::remote_cwd(&s)).unwrap_or_default());
            rt.block_on(remote::exec(link, cmdline.join(" "), cwd))
        }
        "shell" | "sh" | "attach" => {
            let link = link_from(&a, None)?;
            let cwd = Session::load().map(|s| remote::remote_cwd(&s)).unwrap_or_default();
            let attach = a.pos.first().and_then(|x| x.trim_start_matches('#').parse().ok());
            shell(rt, link, attach, cwd)
        }
        "sessions" | "ls" | "terminals" => {
            let link = link_from(&a, None)?;
            let l = rt.block_on(remote::list_sessions(&common::http_client(), &link))?;
            if l.is_empty() {
                println!("aucun terminal ouvert sur le serveur");
            }
            for s in l {
                println!("#{:<4} {:<12} {:>3}x{:<3}  {} client(s)  depuis {} s", s.id, s.title, s.cols, s.rows, s.viewers, s.age);
            }
            Ok(0)
        }
        "kill" => {
            let link = link_from(&a, None)?;
            let id: u64 = a.pos.first().and_then(|x| x.trim_start_matches('#').parse().ok()).context("usage : pclink kill <id>")?;
            rt.block_on(remote::kill_session(&common::http_client(), &link, id))?;
            Ok(0)
        }
        "status" => {
            match Session::load() {
                Some(s) => {
                    let info = rt.block_on(common::fetch_info(&common::http_client(), &s.link));
                    println!("session : {} → lecteur {}", s.link.base, s.drive.as_deref().unwrap_or("(aucun)"));
                    match info {
                        Ok(i) => println!("distant : {} ({}) racine {}", i.host, i.os, i.root),
                        Err(e) => println!("distant : injoignable ({e})"),
                    }
                }
                None => println!("aucune session active"),
            }
            Ok(0)
        }
        "disconnect" => {
            if let Some(s) = Session::load() {
                if let Some(d) = s.drive.as_ref().and_then(|d| d.chars().next()) {
                    mount::unmount(d);
                }
                Session::clear();
                println!("déconnecté");
            }
            Ok(0)
        }
        "setup" => {
            mount::setup()?;
            println!("WebClient configuré (fichiers jusqu'à 4 Go, démarrage auto).");
            Ok(0)
        }
        "help" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(0)
        }
        "version" | "--version" | "-V" => {
            println!("pclink {}", common::VERSION);
            Ok(0)
        }
        other => bail!("commande inconnue « {other} » — pclink help"),
    }
}

/// Double-click friendly: ask what to do.
fn menu(rt: &tokio::runtime::Runtime) -> Result<i32> {
    print!("\x1b[1;38;2;255;181;46m◆ PC-LINK\x1b[0m\n\n  \x1b[1m1\x1b[0m  partager ce PC (serveur)\n  \x1b[1m2\x1b[0m  me connecter à un PC (code)\n\n  choix > ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    let empty = parse(vec![]);
    match s.trim() {
        "1" => serve(rt, &empty),
        "2" => {
            print!("  colle le code > ");
            std::io::stdout().flush()?;
            let mut c = String::new();
            std::io::stdin().read_line(&mut c)?;
            let l = Link::decode(&c)?;
            rt.block_on(common::prepare_dns(&l));
            connect(rt, l, &empty)
        }
        _ => {
            print!("{HELP}");
            Ok(0)
        }
    }
}

fn link_from(a: &Args, positional: Option<String>) -> Result<Link> {
    if let Some(c) = positional.or_else(|| a.val("--code")).or_else(|| std::env::var("PCLINK_CODE").ok()) {
        return Link::decode(&c);
    }
    if let Some(s) = Session::load() {
        return Ok(s.link);
    }
    // On the server machine itself: reuse the code it published.
    if let Ok(c) = std::fs::read_to_string(common::state_dir().join("server-code.txt")) {
        return Link::decode(&c);
    }
    bail!("pas de session active : lance `pclink connect <code>` ou passe --code")
}

// ------------------------------------------------------------------ serve

fn serve(rt: &tokio::runtime::Runtime, a: &Args) -> Result<i32> {
    let root = a.pos.first().cloned().or_else(|| a.val("--root")).map(std::path::PathBuf::from).unwrap_or(std::env::current_dir()?);
    std::fs::create_dir_all(&root).ok();
    let root = root.canonicalize().context("dossier introuvable")?;
    let root = std::path::PathBuf::from(server::strip_verbatim(&root));
    let shell = a.val("--shell").map(|s| s.split_whitespace().map(String::from).collect()).unwrap_or_else(server::default_shell);
    let port: u16 = a.val("--port").and_then(|p| p.parse().ok()).unwrap_or(0);
    let lan = a.has("--lan");
    let no_tunnel = a.has("--no-tunnel") || lan;
    let headless = a.has("--headless") || !std::io::stdout().is_terminal();

    let state = server::ServerState::new(root.clone(), common::new_key(), shell);
    let listener = rt.block_on(server::bind(port, lan))?;
    let port = listener.local_addr()?.port();
    rt.spawn(server::serve(listener, state.clone()));
    state.log(server::Lvl::Info, format!("partage de {}", root.display()));

    let (ttx, trx) = tokio::sync::watch::channel(tunnel::TunnelState::Starting("démarrage…".into()));
    let mut _child = None;
    let local_base = if no_tunnel {
        let ip = if lan { lan_ip().unwrap_or("127.0.0.1".into()) } else { "127.0.0.1".into() };
        format!("http://{ip}:{port}")
    } else {
        let ttx2 = ttx.clone();
        match rt.block_on(tunnel::start(port, ttx2)) {
            Ok(c) => _child = Some(c),
            Err(e) => {
                let _ = ttx.send(tunnel::TunnelState::Failed(format!("{e:#}")));
            }
        }
        String::new()
    };

    if headless {
        let mut rx = trx.clone();
        let key = state.key.lock().clone();
        if !local_base.is_empty() {
            println!("{}", Link { base: local_base.clone(), key }.encode());
        } else {
            rt.block_on(async {
                loop {
                    let s = rx.borrow().clone();
                    match s {
                        tunnel::TunnelState::Online(u) => {
                            let code = Link { base: u, key: key.clone() }.encode();
                            let _ = std::fs::write(common::state_dir().join("server-code.txt"), &code);
                            println!("{code}");
                            break;
                        }
                        tunnel::TunnelState::Failed(m) => {
                            eprintln!("tunnel : {m}");
                            break;
                        }
                        _ => {}
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            });
        }
        std::io::stdout().flush()?;
        rt.block_on(async { tokio::signal::ctrl_c().await.ok() });
    } else {
        ui::server_ui::run(state, trx, local_base)?;
    }
    if let Some(mut c) = _child {
        let _ = c.start_kill();
    }
    Ok(0)
}

fn lan_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("1.1.1.1:80").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

// ------------------------------------------------------------------ connect

fn connect(rt: &tokio::runtime::Runtime, link: Link, a: &Args) -> Result<i32> {
    let headless = a.has("--headless") || !std::io::stdout().is_terminal();
    eprint!("\x1b[38;2;255;181;46m◆\x1b[0m connexion à {} … ", link.base);
    let client = common::http_client();
    // A fresh quick tunnel can take a few seconds to resolve: retry briefly.
    let mut info = Err(anyhow::anyhow!("?"));
    for i in 0..8 {
        info = rt.block_on(common::fetch_info(&client, &link));
        match &info {
            Ok(_) => break,
            Err(e) if e.to_string().contains("refusé") => break,
            _ => std::thread::sleep(Duration::from_millis(500 * (i + 1))),
        }
    }
    let info = info?;
    eprintln!("ok — {} ({})", info.host, info.os);

    let proxy = rt.block_on(proxy::start(link.clone()))?;
    let shared = ui::client_ui::Shared::new(info.clone());

    // Live machine stats + latency.
    {
        let (link, shared) = (link.clone(), shared.clone());
        rt.spawn(async move {
            let c = common::http_client();
            loop {
                let t = std::time::Instant::now();
                let r = common::fetch_info(&c, &link).await;
                let ms = t.elapsed().as_millis() as u64;
                {
                    let mut s = shared.lock();
                    s.online = r.is_ok();
                    if let Ok(i) = r {
                        s.info = i;
                        if s.ping.len() >= 240 {
                            s.ping.pop_front();
                        }
                        s.ping.push_back(ms);
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
    }

    // Mount in the background so the workspace opens instantly.
    let no_mount = a.has("--no-mount");
    let want = a.val("--drive");
    let letter = if no_mount { None } else { mount::free_letter(want.as_deref()).ok() };
    {
        let shared = shared.clone();
        let unc = proxy.unc();
        let label = format!("PC-Link · {}", info.host);
        std::thread::spawn(move || {
            let st = match letter {
                None if no_mount => ui::client_ui::MountState::Failed("montage désactivé (--no-mount)".into()),
                None => ui::client_ui::MountState::Failed(mount::free_letter(want.as_deref()).err().map(|e| e.to_string()).unwrap_or_default()),
                Some(l) => match mount::mount(l, &unc, &label) {
                    Ok(()) => ui::client_ui::MountState::Mounted(l),
                    Err(e) => ui::client_ui::MountState::Failed(format!("{e:#}")),
                },
            };
            shared.lock().mount = st;
        });
    }
    let session = Session { link: link.clone(), drive: letter.map(|l| l.to_string()), remote_root: info.root.clone(), pid: std::process::id() };
    session.save()?;

    let r = if headless {
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let s = shared.lock();
            match &s.mount {
                ui::client_ui::MountState::Pending => continue,
                ui::client_ui::MountState::Mounted(l) => println!("monté : {l}:\\  ({}) — Ctrl+C pour démonter", proxy.unc()),
                ui::client_ui::MountState::Failed(e) => println!("disque : {e}  · WebDAV local : http://127.0.0.1:{}{}/", proxy.port, proxy.prefix),
            }
            break;
        }
        std::io::stdout().flush()?;
        rt.block_on(async { tokio::signal::ctrl_c().await.ok() });
        Ok(())
    } else {
        ui::client_ui::run(rt.handle().clone(), link, proxy, shared.clone())
    };

    if let ui::client_ui::MountState::Mounted(l) = shared.lock().mount {
        mount::unmount(l);
    }
    Session::clear();
    r.map(|_| 0)
}

// ------------------------------------------------------------------ shell

/// Raw passthrough: the remote shell takes over this console until it exits.
fn shell(rt: &tokio::runtime::Runtime, link: Link, attach: Option<u64>, cwd: String) -> Result<i32> {
    use crossterm::event::{Event, KeyEventKind};
    let (cols, rows) = crossterm::terminal::size().unwrap_or((120, 30));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let parser = Arc::new(parking_lot::Mutex::new(ui::term::new_parser(rows, cols)));
    let p2 = parser.clone();
    let dsr_tx = tx.clone();
    crossterm::terminal::enable_raw_mode()?;
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste);
    let task = rt.spawn(remote::pty(link, attach, cols, rows, cwd, rx, move |o| {
        let remote::PtyOut::Data(b) = o else { return };
        let mut p = p2.lock();
        p.process(&b);
        if let Some(r) = ui::term::dsr_reply(&b, p.screen()) {
            let _ = dsr_tx.send(remote::PtyIn::Data(r));
        }
        drop(p);
        let mut o = std::io::stdout();
        let _ = o.write_all(&b);
        let _ = o.flush();
    }));
    while !task.is_finished() {
        if !crossterm::event::poll(Duration::from_millis(50))? {
            continue;
        }
        match crossterm::event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                let ac = parser.lock().screen().application_cursor();
                if let Some(b) = ui::term::key_bytes(k, ac) {
                    let _ = tx.send(remote::PtyIn::Data(b));
                }
            }
            Event::Paste(s) => {
                let br = parser.lock().screen().bracketed_paste();
                let _ = tx.send(remote::PtyIn::Data(ui::term::paste_bytes(&s, br)));
            }
            Event::Resize(c, r) => {
                parser.lock().screen_mut().set_size(ui::term::nz(r), ui::term::nz(c));
                let _ = tx.send(remote::PtyIn::Resize(c, r));
            }
            _ => {}
        }
    }
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
    crossterm::terminal::disable_raw_mode()?;
    let r = rt.block_on(task)?;
    r.map(|_| 0)
}
