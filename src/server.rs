//! Remote side: WebDAV file access, PTY terminals and command exec, all behind one
//! bearer key, served on localhost and exposed to the world by a Cloudflare tunnel.

use crate::common::{self, Info, TAG_STDERR, TAG_STDOUT};
use anyhow::Result;
use axum::{
    Router,
    body::Body,
    extract::{Query, Request, State, ws::{Message, WebSocket, WebSocketUpgrade}},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use dav_server::{DavHandler, fakels::FakeLs, localfs::LocalFs};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::Instant,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lvl {
    Info,
    Ok,
    Warn,
    Write,
}

pub struct ServerState {
    pub key: Mutex<String>,
    pub root: PathBuf,
    pub shell: Vec<String>,
    dav: DavHandler,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub requests: AtomicU64,
    pub sessions: AtomicUsize,
    pub log: Mutex<VecDeque<(Instant, Lvl, String)>>,
    pub clients: Mutex<HashMap<String, Instant>>,
    sys: Mutex<sysinfo::System>,
    next_id: AtomicU64,
    pub ptys: Mutex<HashMap<u64, Arc<PtySession>>>,
}

impl ServerState {
    pub fn new(root: PathBuf, key: String, shell: Vec<String>) -> Arc<Self> {
        let dav = DavHandler::builder()
            .filesystem(LocalFs::new(&root, false, cfg!(windows), false))
            .locksystem(FakeLs::new())
            .strip_prefix("/dav")
            .build_handler();
        Arc::new(Self {
            key: Mutex::new(key),
            root,
            shell,
            dav,
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            sessions: AtomicUsize::new(0),
            log: Mutex::new(VecDeque::with_capacity(256)),
            clients: Mutex::new(HashMap::new()),
            sys: Mutex::new(sysinfo::System::new()),
            next_id: AtomicU64::new(1),
            ptys: Mutex::new(HashMap::new()),
        })
    }

    pub fn log(&self, lvl: Lvl, msg: impl Into<String>) {
        let mut l = self.log.lock();
        if l.len() >= 200 {
            l.pop_front();
        }
        l.push_back((Instant::now(), lvl, msg.into()));
    }

    pub fn active_clients(&self) -> usize {
        let mut c = self.clients.lock();
        c.retain(|_, t| t.elapsed().as_secs() < 30);
        c.len()
    }

    /// Resolve a client-supplied relative path inside the served root; refuses escapes.
    fn resolve(&self, rel: &str) -> Option<PathBuf> {
        let rel = rel.replace('\\', "/");
        let mut out = self.root.clone();
        for c in Path::new(rel.trim_start_matches('/')).components() {
            match c {
                Component::Normal(p) => out.push(p),
                Component::CurDir => {}
                _ => return None,
            }
        }
        Some(out)
    }

    pub fn info(&self) -> Info {
        let mut sys = self.sys.lock();
        sys.refresh_memory();
        sys.refresh_cpu_usage();
        let disks = sysinfo::Disks::new_with_refreshed_list();
        let root = self.root.canonicalize().unwrap_or(self.root.clone());
        let root_s = strip_verbatim(&root);
        let disk = disks
            .list()
            .iter()
            .filter(|d| {
                let mp = d.mount_point().to_string_lossy().to_lowercase();
                root_s.to_lowercase().starts_with(&mp)
            })
            .max_by_key(|d| d.mount_point().as_os_str().len());
        Info {
            host: sysinfo::System::host_name().unwrap_or_else(|| "?".into()),
            os: sysinfo::System::long_os_version().unwrap_or_else(|| std::env::consts::OS.into()),
            root: root_s,
            version: common::VERSION.into(),
            cpu: sys.global_cpu_usage(),
            cores: sys.cpus().len(),
            mem_used: sys.used_memory(),
            mem_total: sys.total_memory(),
            disk_free: disk.map(|d| d.available_space()).unwrap_or(0),
            disk_total: disk.map(|d| d.total_space()).unwrap_or(0),
            sessions: self.sessions.load(Relaxed),
        }
    }
}

pub fn strip_verbatim(p: &Path) -> String {
    let s = p.to_string_lossy().to_string();
    s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
}

/// Shell used for interactive terminals.
pub fn default_shell() -> Vec<String> {
    if cfg!(windows) {
        let pwsh = which("pwsh.exe").is_some();
        vec![if pwsh { "pwsh.exe" } else { "powershell.exe" }.into(), "-NoLogo".into()]
    } else {
        let sh = std::env::var("SHELL").ok().filter(|s| Path::new(s).exists());
        vec![sh.unwrap_or_else(|| if Path::new("/bin/bash").exists() { "/bin/bash".into() } else { "/bin/sh".into() })]
    }
}

pub fn which(exe: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(exe)).find(|f| f.is_file()))
}

pub fn router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/api/ping", get(|| async { "pong" }))
        .route("/api/info", get(info))
        .route("/api/pty", get(pty_ws))
        .route("/api/sessions", get(sessions))
        .route("/api/sessions/{id}", axum::routing::delete(kill_session))
        .route("/api/exec", get(exec_ws))
        .route("/api/upload", put(upload))
        .fallback(dav)
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

async fn auth(State(st): State<Arc<ServerState>>, req: Request, next: Next) -> Response {
    let ok = {
        let key = st.key.lock();
        common::check_auth(req.headers().get("authorization").and_then(|v| v.to_str().ok()), &key)
    };
    if !ok {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let who = req
        .headers()
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("local")
        .to_string();
    st.clients.lock().insert(who, Instant::now());
    st.requests.fetch_add(1, Relaxed);
    if let Some(n) = content_len(req.headers()) {
        st.bytes_in.fetch_add(n, Relaxed);
    }
    let res = next.run(req).await;
    if let Some(n) = content_len(res.headers()) {
        st.bytes_out.fetch_add(n, Relaxed);
    }
    res
}

fn content_len(h: &HeaderMap) -> Option<u64> {
    h.get("content-length")?.to_str().ok()?.parse().ok()
}

async fn info(State(st): State<Arc<ServerState>>) -> impl IntoResponse {
    let st2 = st.clone();
    let i = tokio::task::spawn_blocking(move || st2.info()).await.unwrap_or_default();
    axum::Json(i)
}

async fn dav(State(st): State<Arc<ServerState>>, req: Request) -> Response {
    let path = req.uri().path();
    if !(path == "/dav" || path.starts_with("/dav/")) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let m = req.method().as_str();
    if matches!(m, "PUT" | "DELETE" | "MOVE" | "COPY" | "MKCOL") {
        let p = percent_encoding::percent_decode_str(&path[4..]).decode_utf8_lossy().to_string();
        st.log(Lvl::Write, format!("{m:<6} {p}"));
    }
    let res = st.dav.handle(req).await;
    res.map(Body::new)
}

#[derive(Deserialize)]
struct UploadQ {
    path: String,
    offset: u64,
    #[serde(default)]
    done: u8,
}

/// Chunked upload for files bigger than the edge's per-request body limit.
/// Chunks land in `<file>.pclink-part`, renamed over the target on the last one.
async fn upload(State(st): State<Arc<ServerState>>, Query(q): Query<UploadQ>, body: Body) -> Response {
    let Some(target) = st.resolve(&q.path) else { return StatusCode::BAD_REQUEST.into_response() };
    let part = PathBuf::from(format!("{}.pclink-part", target.display()));
    let r: Result<()> = async {
        let mut f = tokio::fs::OpenOptions::new().create(true).write(true).truncate(q.offset == 0).open(&part).await?;
        f.seek(std::io::SeekFrom::Start(q.offset)).await?;
        let mut s = body.into_data_stream();
        while let Some(c) = s.next().await {
            let c = c?;
            st.bytes_in.fetch_add(c.len() as u64, Relaxed);
            f.write_all(&c).await?;
        }
        f.flush().await?;
        drop(f);
        if q.done == 1 {
            tokio::fs::rename(&part, &target).await?;
            st.log(Lvl::Write, format!("PUT    /{} (gros fichier)", q.path.trim_start_matches('/')));
        }
        Ok(())
    }
    .await;
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------- PTY (persistent, shared)
//
// Terminals live on the server, not in the socket: they survive disconnects (a game
// server keeps running), every client attached to one sees the same screen, and any
// client can list and join them. Output is fanned out with a broadcast channel; the
// last 512 KB are kept so a client joining late gets the screen back.

const HIST_MAX: usize = 512 * 1024;

pub struct PtySession {
    pub id: u64,
    pub title: String,
    pub created: Instant,
    pub viewers: AtomicUsize,
    done: std::sync::atomic::AtomicBool,
    input: std::sync::mpsc::Sender<Vec<u8>>,
    master: Mutex<Box<dyn portable_pty::MasterPty + Send>>,
    child: Mutex<Box<dyn portable_pty::Child + Send + Sync>>,
    hist: Mutex<VecDeque<u8>>,
    out: tokio::sync::broadcast::Sender<bytes::Bytes>, // empty Bytes = session ended
    pub size: Mutex<(u16, u16)>,
}

impl PtySession {
    /// End of the terminal: tell every viewer once and forget it.
    fn finish(&self, st: &ServerState) {
        if self.done.swap(true, Relaxed) {
            return;
        }
        let _ = self.out.send(bytes::Bytes::new());
        st.ptys.lock().remove(&self.id);
        st.log(Lvl::Info, format!("terminal #{} terminé", self.id));
    }

    pub fn kill(&self) {
        let _ = self.child.lock().kill();
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct SessionInfo {
    pub id: u64,
    pub title: String,
    pub cols: u16,
    pub rows: u16,
    pub viewers: usize,
    pub age: u64,
}

impl ServerState {
    pub fn session_list(&self) -> Vec<SessionInfo> {
        let mut v: Vec<SessionInfo> = self
            .ptys
            .lock()
            .values()
            .map(|s| {
                let (cols, rows) = *s.size.lock();
                SessionInfo { id: s.id, title: s.title.clone(), cols, rows, viewers: s.viewers.load(Relaxed), age: s.created.elapsed().as_secs() }
            })
            .collect();
        v.sort_by_key(|s| s.id);
        v
    }

    pub fn spawn_pty(self: &Arc<Self>, cols: u16, rows: u16, cwd: &str) -> Result<Arc<PtySession>> {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        let size = PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 };
        let pair = native_pty_system().openpty(size)?;
        let mut cmd = CommandBuilder::new(&self.shell[0]);
        cmd.args(&self.shell[1..]);
        cmd.cwd(self.resolve(cwd).filter(|p| p.is_dir()).unwrap_or(self.root.clone()));
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("PCLINK", "1");
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let (out, _) = tokio::sync::broadcast::channel(1024);
        let id = self.next_id.fetch_add(1, Relaxed);
        let title = Path::new(&self.shell[0]).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or("shell".into());
        let sess = Arc::new(PtySession {
            id,
            title,
            created: Instant::now(),
            viewers: AtomicUsize::new(0),
            done: std::sync::atomic::AtomicBool::new(false),
            input: in_tx,
            master: Mutex::new(pair.master),
            child: Mutex::new(child),
            hist: Mutex::new(VecDeque::with_capacity(64 * 1024)),
            out,
            size: Mutex::new((size.cols, size.rows)),
        });
        std::thread::spawn(move || {
            while let Ok(b) = in_rx.recv() {
                if std::io::Write::write_all(&mut writer, &b).is_err() {
                    break;
                }
                let _ = std::io::Write::flush(&mut writer);
            }
        });
        let (s2, st) = (sess.clone(), self.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 32 * 1024];
            let mut answered_dsr = false;
            loop {
                match std::io::Read::read(&mut reader, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(mut n) => {
                        // ConPTY asks for the cursor position (ESC[6n) at startup and blocks until
                        // answered. Answer it here, so a terminal starts even with nobody attached.
                        if !answered_dsr {
                            if let Some(i) = buf[..n].windows(4).position(|w| w == b"\x1b[6n") {
                                answered_dsr = true;
                                let _ = s2.input.send(b"\x1b[1;1R".to_vec());
                                buf.copy_within(i + 4..n, i);
                                n -= 4;
                                if n == 0 {
                                    continue;
                                }
                            }
                        }
                        // Push to history and broadcast under one lock: joiners never miss or duplicate bytes.
                        let mut h = s2.hist.lock();
                        h.extend(&buf[..n]);
                        let over = h.len().saturating_sub(HIST_MAX);
                        h.drain(..over);
                        st.bytes_out.fetch_add(n as u64 * s2.viewers.load(Relaxed).max(1) as u64, Relaxed);
                        let _ = s2.out.send(bytes::Bytes::copy_from_slice(&buf[..n]));
                    }
                }
            }
            s2.finish(&st);
        });
        // ConPTY keeps its output pipe open after the shell exits: watch the process too.
        let (s3, st3) = (sess.clone(), self.clone());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(400));
                if s3.done.load(Relaxed) {
                    return;
                }
                if !matches!(s3.child.lock().try_wait(), Ok(None)) {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(150)); // let the last output flush
            s3.finish(&st3);
        });
        self.ptys.lock().insert(id, sess.clone());
        self.log(Lvl::Ok, format!("terminal #{id} créé ({})", sess.title));
        Ok(sess)
    }
}

#[derive(Deserialize)]
struct PtyQ {
    #[serde(default = "d_cols")]
    cols: u16,
    #[serde(default = "d_rows")]
    rows: u16,
    #[serde(default)]
    cwd: String,
    /// Attach to this existing terminal; absent = create a new one.
    id: Option<u64>,
}
fn d_cols() -> u16 {
    120
}
fn d_rows() -> u16 {
    32
}

async fn sessions(State(st): State<Arc<ServerState>>) -> impl IntoResponse {
    axum::Json(st.session_list())
}

async fn kill_session(State(st): State<Arc<ServerState>>, axum::extract::Path(id): axum::extract::Path<u64>) -> StatusCode {
    let s = st.ptys.lock().get(&id).cloned();
    match s {
        Some(s) => {
            s.kill();
            st.log(Lvl::Warn, format!("terminal #{id} fermé par un client"));
            StatusCode::NO_CONTENT
        }
        None => StatusCode::NOT_FOUND,
    }
}

async fn pty_ws(State(st): State<Arc<ServerState>>, Query(q): Query<PtyQ>, ws: WebSocketUpgrade) -> Response {
    let sess = match q.id {
        Some(id) => match st.ptys.lock().get(&id).cloned() {
            Some(s) => s,
            None => return (StatusCode::NOT_FOUND, "terminal introuvable").into_response(),
        },
        None => match st.spawn_pty(q.cols, q.rows, &q.cwd) {
            Ok(s) => s,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        },
    };
    ws.on_upgrade(move |s| async move {
        sess.viewers.fetch_add(1, Relaxed);
        st.sessions.fetch_add(1, Relaxed);
        let _ = attach(&st, &sess, s, q.id.is_none()).await;
        sess.viewers.fetch_sub(1, Relaxed);
        st.sessions.fetch_sub(1, Relaxed);
    })
}

async fn attach(st: &Arc<ServerState>, sess: &Arc<PtySession>, ws: WebSocket, _created: bool) -> Result<()> {
    use portable_pty::PtySize;
    let (mut tx, mut rx) = ws.split();
    let (backlog, mut sub) = {
        let h = sess.hist.lock();
        (h.iter().copied().collect::<Vec<u8>>(), sess.out.subscribe())
    };
    let (cols, rows) = *sess.size.lock();
    tx.send(Message::Text(format!("{{\"session\":{},\"title\":\"{}\",\"cols\":{cols},\"rows\":{rows}}}", sess.id, sess.title).into())).await?;
    if !backlog.is_empty() {
        tx.send(Message::Binary(backlog.into())).await?;
    }
    let mut ping = tokio::time::interval(std::time::Duration::from_secs(20));
    loop {
        tokio::select! {
            o = sub.recv() => match o {
                Ok(b) if b.is_empty() => break,
                Ok(mut b) => {
                    // Coalesce bursts into one frame: fewer round trips through the tunnel.
                    let mut more = Vec::new();
                    while more.len() < 256 * 1024 {
                        match sub.try_recv() { Ok(x) if !x.is_empty() => more.extend_from_slice(&x), _ => break }
                    }
                    if !more.is_empty() { let mut v = b.to_vec(); v.extend_from_slice(&more); b = v.into(); }
                    if tx.send(Message::Binary(b)).await.is_err() { break }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            },
            m = rx.next() => match m {
                Some(Ok(Message::Binary(b))) => { st.bytes_in.fetch_add(b.len() as u64, Relaxed); let _ = sess.input.send(b.to_vec()); }
                Some(Ok(Message::Text(t))) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                        if let Some(r) = v.get("resize").and_then(|r| r.as_array()) {
                            let c = r.first().and_then(|x| x.as_u64()).unwrap_or(80).clamp(10, 1000) as u16;
                            let rw = r.get(1).and_then(|x| x.as_u64()).unwrap_or(24).clamp(2, 500) as u16;
                            let mut sz = sess.size.lock();
                            if *sz != (c, rw) {
                                *sz = (c, rw);
                                let _ = sess.master.lock().resize(PtySize { rows: rw, cols: c, pixel_width: 0, pixel_height: 0 });
                            }
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
            _ = ping.tick() => { if tx.send(Message::Ping(Default::default())).await.is_err() { break } }
        }
    }
    let _ = tx.send(Message::Close(None)).await;
    Ok(())
}

// ---------------------------------------------------------------- EXEC

#[derive(Deserialize)]
struct ExecReq {
    cmd: String,
    #[serde(default)]
    cwd: String,
}

async fn exec_ws(State(st): State<Arc<ServerState>>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |s| async move {
        st.sessions.fetch_add(1, Relaxed);
        if let Err(e) = run_exec(&st, s).await {
            st.log(Lvl::Warn, format!("exec: {e}"));
        }
        st.sessions.fetch_sub(1, Relaxed);
    })
}

/// Wrap a command line for the remote OS shell, keeping the real exit code.
fn exec_argv(cmd: &str) -> Vec<String> {
    if cfg!(windows) {
        let ps = if which("pwsh.exe").is_some() { "pwsh.exe" } else { "powershell.exe" };
        // The user command runs from $env:PCLINK_CMD so error messages quote it, not this wrapper.
        let _ = cmd;
        let script = "[Console]::OutputEncoding=[Text.Encoding]::UTF8;$OutputEncoding=[Text.Encoding]::UTF8;$global:LASTEXITCODE=0;$__e=$Error.Count;. ([scriptblock]::Create($env:PCLINK_CMD)) | Out-Host;$__ok=($Error.Count -eq $__e);if($LASTEXITCODE){exit $LASTEXITCODE};if(-not $__ok){exit 1};exit 0".to_string();
        vec![ps.into(), "-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script]
    } else {
        vec!["/bin/sh".into(), "-c".into(), cmd.into()]
    }
}

async fn run_exec(st: &Arc<ServerState>, ws: WebSocket) -> Result<()> {
    let (mut tx, mut rx) = ws.split();
    let req: ExecReq = match rx.next().await {
        Some(Ok(Message::Text(t))) => serde_json::from_str(&t)?,
        _ => anyhow::bail!("requête exec invalide"),
    };
    st.log(Lvl::Info, format!("exec   {}", req.cmd.chars().take(80).collect::<String>()));
    let argv = exec_argv(&req.cmd);
    let mut child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(st.resolve(&req.cwd).filter(|p| p.is_dir()).unwrap_or(st.root.clone()))
        .env("PCLINK", "1")
        .env("PCLINK_CMD", &req.cmd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take();
    let (otx, mut orx) = tokio::sync::mpsc::channel::<(u8, Vec<u8>)>(64);
    for (tag, mut pipe) in [
        (TAG_STDOUT, Box::new(child.stdout.take().unwrap()) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        (TAG_STDERR, Box::new(child.stderr.take().unwrap())),
    ] {
        let otx = otx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 32 * 1024];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 || otx.send((tag, buf[..n].to_vec())).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(otx);
    let mut streams_open = true;
    let code = loop {
        tokio::select! {
            o = orx.recv(), if streams_open => match o {
                Some((tag, d)) => {
                    let mut f = Vec::with_capacity(d.len() + 1);
                    f.push(tag);
                    f.extend_from_slice(&d);
                    st.bytes_out.fetch_add(f.len() as u64, Relaxed);
                    if tx.send(Message::Binary(f.into())).await.is_err() { return Ok(()) }
                }
                None => streams_open = false,
            },
            m = rx.next() => match m {
                Some(Ok(Message::Binary(b))) => if let Some(i) = stdin.as_mut() { let _ = i.write_all(&b).await; },
                Some(Ok(Message::Text(t))) if t.as_str() == "eof" => { stdin = None; }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => { let _ = child.kill().await; return Ok(()) }
                _ => {}
            },
            s = child.wait(), if !streams_open => break s?.code().unwrap_or(-1),
        }
    };
    let _ = tx.send(Message::Text(format!("{{\"exit\":{code}}}").into())).await;
    let _ = tx.send(Message::Close(None)).await;
    Ok(())
}

/// Bind on localhost (the tunnel is the only way in from outside).
pub async fn bind(port: u16, lan: bool) -> Result<tokio::net::TcpListener> {
    let ip = if lan { "0.0.0.0" } else { "127.0.0.1" };
    Ok(tokio::net::TcpListener::bind((ip, port)).await?)
}

pub async fn serve(listener: tokio::net::TcpListener, state: Arc<ServerState>) -> Result<()> {
    let app = router(state);
    axum::serve(listener, app).await?;
    Ok(())
}
