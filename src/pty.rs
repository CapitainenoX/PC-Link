//! Terminals that live on the server: they survive disconnects and are shared by every viewer.
//! Backend: ConPTY (Windows 10 1809+ / Unix PTY), or winpty on Windows 7, 8 and early 10.

use crate::common::Term;
use anyhow::Result;
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

const HIST_MAX: usize = 512 * 1024;

/// What a backend must do once the shell is running.
pub trait Ctl: Send {
    fn resize(&mut self, cols: u16, rows: u16);
    fn alive(&mut self) -> bool;
    fn kill(&mut self);
}

pub struct Raw {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub ctl: Box<dyn Ctl>,
    /// ConPTY asks for the cursor position at startup and blocks until answered.
    pub asks_cursor: bool,
}

pub struct Session {
    pub id: u64,
    pub title: String,
    pub created: Instant,
    pub viewers: AtomicUsize,
    done: AtomicBool,
    pub input: std::sync::mpsc::Sender<Vec<u8>>,
    ctl: Mutex<Box<dyn Ctl>>,
    hist: Mutex<VecDeque<u8>>,
    out: tokio::sync::broadcast::Sender<Bytes>, // empty = the terminal ended
    size: Mutex<(u16, u16)>,
    /// A window of that PC we only look into: its size is not ours to change.
    pub foreign: bool,
}

impl Session {
    pub fn start(id: u64, argv: &[String], cwd: &std::path::Path, cols: u16, rows: u16, on_end: impl FnOnce() + Send + 'static) -> Result<Arc<Session>> {
        let (cols, rows) = (cols.clamp(20, 1000), rows.clamp(4, 500));
        let raw = open(argv, cwd, cols, rows)?;
        let title = std::path::Path::new(&argv[0]).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or("shell".into());
        Ok(Self::run(id, title, raw, cols, rows, false, on_end))
    }

    /// Look into a console that was already open on this PC.
    pub fn attach(pid: u32, title: String, on_end: impl FnOnce() + Send + 'static) -> Result<Arc<Session>> {
        let (raw, cols, rows) = crate::console::open(pid)?;
        Ok(Self::run(crate::console::BASE + pid as u64, title, raw, cols, rows, true, on_end))
    }

    fn run(id: u64, title: String, raw: Raw, cols: u16, rows: u16, foreign: bool, on_end: impl FnOnce() + Send + 'static) -> Arc<Session> {
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let s = Arc::new(Session {
            id,
            title,
            created: Instant::now(),
            viewers: AtomicUsize::new(0),
            done: AtomicBool::new(false),
            input: in_tx,
            ctl: Mutex::new(raw.ctl),
            hist: Mutex::new(VecDeque::with_capacity(64 * 1024)),
            out: tokio::sync::broadcast::channel(1024).0,
            size: Mutex::new((cols, rows)),
            foreign,
        });
        let mut writer = raw.writer;
        std::thread::spawn(move || {
            while let Ok(b) = in_rx.recv() {
                if writer.write_all(&b).and_then(|_| writer.flush()).is_err() {
                    break;
                }
            }
        });
        let (s2, mut reader, mut ask) = (s.clone(), raw.reader, raw.asks_cursor);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 32 * 1024];
            while let Ok(mut n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if ask && let Some(i) = buf[..n].windows(4).position(|w| w == b"\x1b[6n") {
                    ask = false;
                    let _ = s2.input.send(b"\x1b[1;1R".to_vec());
                    buf.copy_within(i + 4..n, i);
                    n -= 4;
                }
                if n > 0 {
                    // One lock for history + broadcast: a viewer joining never misses or doubles bytes.
                    let mut h = s2.hist.lock();
                    h.extend(&buf[..n]);
                    let over = h.len().saturating_sub(HIST_MAX);
                    h.drain(..over);
                    let _ = s2.out.send(Bytes::copy_from_slice(&buf[..n]));
                }
            }
        });
        // The output pipe may stay open after the shell exits: watch the process itself.
        let s3 = s.clone();
        std::thread::spawn(move || {
            while s3.ctl.lock().alive() {
                std::thread::sleep(Duration::from_millis(200));
            }
            std::thread::sleep(Duration::from_millis(150)); // last output
            s3.done.store(true, Relaxed);
            let _ = s3.out.send(Bytes::new());
            on_end();
        });
        s
    }

    pub fn join(&self) -> (Vec<u8>, tokio::sync::broadcast::Receiver<Bytes>) {
        let h = self.hist.lock();
        (h.iter().copied().collect(), self.out.subscribe())
    }
    pub fn resize(&self, cols: u16, rows: u16) {
        let (c, r) = (cols.clamp(20, 1000), rows.clamp(4, 500));
        let mut s = self.size.lock();
        if !self.foreign && *s != (c, r) {
            *s = (c, r);
            self.ctl.lock().resize(c, r);
        }
    }
    pub fn size(&self) -> (u16, u16) {
        *self.size.lock()
    }
    pub fn kill(&self) {
        self.ctl.lock().kill();
    }
    pub fn done(&self) -> bool {
        self.done.load(Relaxed)
    }
    pub fn info(&self) -> Term {
        Term { id: self.id, title: self.title.clone(), viewers: self.viewers.load(Relaxed), age: self.created.elapsed().as_secs(), foreign: self.foreign }
    }
}

/// Forces the Windows 7 engine (tests).
#[cfg(windows)]
static OLD: AtomicBool = AtomicBool::new(false);

fn open(argv: &[String], cwd: &std::path::Path, cols: u16, rows: u16) -> Result<Raw> {
    #[cfg(windows)]
    if !has_conpty() || OLD.load(Relaxed) || std::env::var("PCLINK_PTY").is_ok_and(|v| v == "winpty") {
        return winpty::open(argv, cwd, cols, rows);
    }
    native(argv, cwd, cols, rows)
}

#[cfg(windows)]
fn has_conpty() -> bool {
    use windows_sys::Win32::System::LibraryLoader::*;
    unsafe {
        let k: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        GetProcAddress(GetModuleHandleW(k.as_ptr()), c"CreatePseudoConsole".as_ptr() as _).is_some()
    }
}

struct Native {
    master: Box<dyn portable_pty::MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}
impl Ctl for Native {
    fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.master.resize(portable_pty::PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    }
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
    fn kill(&mut self) {
        let _ = self.child.kill();
    }
}

fn native(argv: &[String], cwd: &std::path::Path, cols: u16, rows: u16) -> Result<Raw> {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;
    let mut cmd = CommandBuilder::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.cwd(cwd);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("PCLINK", "1");
    let child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);
    let (reader, writer) = (pair.master.try_clone_reader()?, pair.master.take_writer()?);
    Ok(Raw { reader, writer, ctl: Box::new(Native { master: pair.master, child }), asks_cursor: cfg!(windows) })
}

/// winpty (MIT, github.com/rprichard/winpty): drives a hidden console and turns it into VT output.
/// Both files are embedded and unpacked once, so PC-Link stays a single exe.
#[cfg(windows)]
mod winpty {
    use super::*;
    use anyhow::{Context, bail};
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::System::LibraryLoader::*;
    use windows_sys::Win32::System::Threading::*;

    static DLL: &[u8] = include_bytes!("../assets/winpty.dll");
    static AGENT: &[u8] = include_bytes!("../assets/winpty-agent.exe");
    type P = *mut c_void;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    struct Api(HMODULE);
    unsafe impl Send for Api {}
    unsafe impl Sync for Api {}
    impl Api {
        fn get() -> Result<&'static Api> {
            static A: std::sync::OnceLock<Option<Api>> = std::sync::OnceLock::new();
            A.get_or_init(|| {
                let dir = crate::common::state_dir().join("bin");
                std::fs::create_dir_all(&dir).ok()?;
                for (n, d) in [("winpty.dll", DLL), ("winpty-agent.exe", AGENT)] {
                    let p = dir.join(n);
                    if std::fs::read(&p).ok().as_deref() != Some(d) {
                        std::fs::write(&p, d).ok()?;
                    }
                }
                let h = unsafe { LoadLibraryW(w(&dir.join("winpty.dll").to_string_lossy()).as_ptr()) };
                (!h.is_null()).then_some(Api(h))
            })
            .as_ref()
            .context("winpty indisponible")
        }
        /// Address of an export; the caller casts it to the documented signature.
        fn sym(&self, n: &std::ffi::CStr) -> *const c_void {
            unsafe { GetProcAddress(self.0, n.as_ptr() as _) }.map(|f| f as *const c_void).unwrap_or(std::ptr::null())
        }
    }
    macro_rules! call {
        ($api:expr, $name:literal, ($($t:ty),*) -> $r:ty, $($a:expr),*) => {{
            let p = $api.sym($name);
            if p.is_null() { bail!("winpty incomplet") }
            let f: unsafe extern "C" fn($($t),*) -> $r = unsafe { std::mem::transmute(p) };
            unsafe { f($($a),*) }
        }};
    }

    struct Win {
        pty: P,
        process: HANDLE,
    }
    unsafe impl Send for Win {}
    impl Win {
        fn size(&self, cols: u16, rows: u16) -> Result<()> {
            let _ = call!(Api::get()?, c"winpty_set_size", (P, i32, i32, *mut P) -> i32, self.pty, cols as i32, rows as i32, std::ptr::null_mut());
            Ok(())
        }
        fn free(&self) -> Result<()> {
            call!(Api::get()?, c"winpty_free", (P) -> (), self.pty);
            Ok(())
        }
    }
    impl Ctl for Win {
        fn resize(&mut self, cols: u16, rows: u16) {
            let _ = self.size(cols, rows);
        }
        fn alive(&mut self) -> bool {
            unsafe { WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT }
        }
        fn kill(&mut self) {
            unsafe { TerminateProcess(self.process, 1) };
        }
    }
    impl Drop for Win {
        fn drop(&mut self) {
            let _ = self.free(); // closes the hidden console and what is left in it
            unsafe { CloseHandle(self.process) };
        }
    }

    pub fn open(argv: &[String], cwd: &std::path::Path, cols: u16, rows: u16) -> Result<Raw> {
        let api = Api::get()?;
        let nul: *mut P = std::ptr::null_mut();
        let cfg = call!(api, c"winpty_config_new", (u64, *mut P) -> P, 0, nul);
        if cfg.is_null() {
            bail!("winpty : configuration refusée");
        }
        call!(api, c"winpty_config_set_initial_size", (P, i32, i32) -> (), cfg, cols as i32, rows as i32);
        let pty = call!(api, c"winpty_open", (P, *mut P) -> P, cfg, nul);
        call!(api, c"winpty_config_free", (P) -> (), cfg);
        if pty.is_null() {
            bail!("winpty : console cachée impossible à ouvrir");
        }
        let mut win = Win { pty, process: std::ptr::null_mut() };
        let pipe = |name: *const u16| -> String {
            let mut n = 0;
            unsafe {
                while *name.add(n) != 0 {
                    n += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(name, n))
            }
        };
        let conin = pipe(call!(api, c"winpty_conin_name", (P) -> *const u16, pty));
        let conout = pipe(call!(api, c"winpty_conout_name", (P) -> *const u16, pty));
        let writer = std::fs::OpenOptions::new().write(true).open(conin)?;
        let reader = std::fs::OpenOptions::new().read(true).open(conout)?;
        let cmdline = argv.iter().map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.clone() }).collect::<Vec<_>>().join(" ");
        let (cmdline, cwd) = (w(&cmdline), w(&cwd.to_string_lossy()));
        // 1 = keep reading output until the shell is really gone.
        let sc = call!(api, c"winpty_spawn_config_new", (u64, *const u16, *const u16, *const u16, *const u16, *mut P) -> P,
            1, std::ptr::null(), cmdline.as_ptr(), cwd.as_ptr(), std::ptr::null(), nul);
        let mut err = 0u32;
        let ok = call!(api, c"winpty_spawn", (P, P, *mut HANDLE, *mut HANDLE, *mut u32, *mut P) -> i32,
            pty, sc, &mut win.process, std::ptr::null_mut(), &mut err, nul);
        call!(api, c"winpty_spawn_config_free", (P) -> (), sc);
        if ok == 0 {
            bail!("lancement de {} impossible (erreur {err})", argv[0]);
        }
        Ok(Raw { reader: Box::new(reader), writer: Box::new(writer), ctl: Box::new(win), asks_cursor: false })
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn wait(what: &str, ok: impl Fn() -> bool) {
        let t = Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_secs(20), "timeout: {what}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    /// Same session through both engines: ConPTY, and winpty as used on Windows 7.
    #[test]
    fn terminal_on_both_engines() {
        for old in [false, true] {
            let ended = Arc::new(AtomicBool::new(false));
            let e2 = ended.clone();
            OLD.store(old, Relaxed);
            let s = Session::start(1, &["cmd.exe".into()], std::path::Path::new("C:\\"), 90, 25, move || e2.store(true, Relaxed)).unwrap();
            let text = || String::from_utf8_lossy(&s.join().0).to_string();
            wait("prompt", || text().contains("C:\\>"));
            s.resize(100, 30);
            s.input.send(b"set /a 41000+243\r".to_vec()).unwrap();
            wait("output", || text().contains("41243"));
            assert!(!s.done());
            s.input.send(b"exit\r".to_vec()).unwrap();
            wait("end", || ended.load(Relaxed) && s.done());
        }
    }
}
