//! `pclink terminal`: tabs of terminals running on the remote PCs. They keep running when you leave.

use super::*;
use crate::agent;
use crate::common::*;
use crate::transport::{frames, write_frame};
use anyhow::Result;
use crossterm::event::{self, Event, KeyEventKind, MouseButton, MouseEventKind};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

enum Ev {
    Meta(u64, u64, String, Option<(u16, u16)>),
    Out(u64, Vec<u8>),
    Lost(u64, String),
    End(u64, Option<String>),
    State(agent::State),
}

enum In {
    Data(Vec<u8>),
    Size(u16, u16),
}

/// How a new terminal starts.
#[derive(Clone, Default)]
pub struct Start {
    pub pc: String,
    pub shell: String,
    /// Folder of this PC on a mounted drive: the terminal opens in the same one over there.
    pub folder: String,
    /// Typed once the shell is ready.
    pub line: String,
}

struct Tab {
    key: u64,
    pc: String,
    id: u64, // 0 = being created
    title: String,
    parser: term::Parser,
    tx: UnboundedSender<In>,
    lost: Option<String>,
    /// Was already open on that PC; read only once its tab is shown.
    foreign: bool,
    waiting: Option<UnboundedReceiver<In>>,
    /// To type as soon as the shell shows something.
    line: String,
}

struct App {
    rt: Handle,
    ev: UnboundedSender<Ev>,
    tabs: Vec<Tab>,
    cur: usize,
    next: u64,
    size: (u16, u16), // cols, rows
    state: agent::State,
    asked: bool,
    want: String,
    start: Option<Start>,
    menu: Option<(Vec<(String, String)>, usize)>,
    note: Option<(Instant, String)>,
    hits: Vec<(u16, u16)>,
    /// Just closed: the other PC may still list them for a moment.
    closed: Vec<(String, u64)>,
    /// Tab whose closing was asked once.
    closing: Option<(u64, Instant)>,
}

/// Life of one tab: attach, replay after a cut, stop when the shell ends.
async fn link(key: u64, pc: String, mut id: u64, start: Start, mut size: (u16, u16), mut rx: UnboundedReceiver<In>, ev: UnboundedSender<Ev>) {
    loop {
        let h = Head { op: "pty".into(), id, shell: start.shell.clone(), cols: size.0, rows: size.1, ..Default::default() };
        let s = if id == 0 && !start.folder.is_empty() { agent::open_from(&start.folder, &pc, h).await } else { agent::open(&pc, h).await };
        match s {
            Ok(s) => {
                let (rd, mut wr) = tokio::io::split(s);
                let mut f = frames(rd);
                let b = |s: (u16, u16)| [s.0.to_le_bytes(), s.1.to_le_bytes()].concat();
                let _ = write_frame(&mut wr, T_SIZE, &b(size)).await;
                loop {
                    tokio::select! {
                        m = f.recv() => match m {
                            Some((T_OUT, d)) => { if ev.send(Ev::Out(key, d)).is_err() { return } }
                            Some((T_META, d)) => {
                                let v = crate::transport::parse(&String::from_utf8_lossy(&d)).unwrap_or_default();
                                id = v["id"].as_u64().unwrap_or(id);
                                // A window of that PC keeps its own size.
                                let n = |k: &str| v[k].as_u64().unwrap_or(80) as u16;
                                let size = (v["foreign"] == true).then(|| (n("cols"), n("rows")));
                                let _ = ev.send(Ev::Meta(key, id, v["title"].as_str().unwrap_or("terminal").into(), size));
                            }
                            Some((T_EXIT, _)) => { let _ = ev.send(Ev::End(key, None)); return }
                            Some((T_FAIL, d)) => { let _ = ev.send(Ev::End(key, Some(String::from_utf8_lossy(&d).into()))); return }
                            Some(_) => {}
                            None => break,
                        },
                        i = rx.recv() => {
                            let r = match i {
                                Some(In::Data(d)) => write_frame(&mut wr, T_IN, &d).await,
                                Some(In::Size(c, r)) => { size = (c, r); write_frame(&mut wr, T_SIZE, &b(size)).await }
                                None => return,
                            };
                            if r.is_err() { break }
                        }
                    }
                }
                let _ = ev.send(Ev::Lost(key, "connexion coupée, je me rebranche".into()));
            }
            Err(e) => {
                let e = format!("{e:#}");
                if id == 0 || e.contains("refusé") {
                    let _ = ev.send(Ev::End(key, Some(e)));
                    return;
                }
                let _ = ev.send(Ev::Lost(key, e));
            }
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        if ev.is_closed() {
            return;
        }
    }
}

impl App {
    fn open(&mut self, pc: &str, id: u64, title: &str, start: Start) {
        self.next += 1;
        let (tx, rx) = unbounded_channel();
        let foreign = id >= crate::console::BASE;
        let mut waiting = Some(rx);
        let line = start.line.clone();
        if !foreign {
            self.rt.spawn(link(self.next, pc.into(), id, start, self.size, waiting.take().unwrap(), self.ev.clone()));
        }
        self.tabs.push(Tab { key: self.next, pc: pc.into(), id, title: title.into(), parser: term::new_parser(self.size.1, self.size.0), tx, lost: None, foreign, waiting, line });
        if id == 0 {
            self.cur = self.tabs.len() - 1;
        }
    }

    /// Start reading the window behind the selected tab.
    fn wake(&mut self) {
        if let Some(t) = self.tabs.get_mut(self.cur) {
            if let Some(rx) = t.waiting.take() {
                self.rt.spawn(link(t.key, t.pc.clone(), t.id, Start::default(), self.size, rx, self.ev.clone()));
            }
        }
    }

    fn pcs(&self) -> Vec<Pc> {
        self.state.links.iter().filter(|l| l.online).flat_map(|l| l.pcs.clone()).filter(|p| p.terminal).collect()
    }

    fn new_on_current(&mut self) {
        let pcs = self.pcs();
        let pc = self.tabs.get(self.cur).map(|t| t.pc.clone()).or_else(|| pcs.iter().find(|p| p.name.eq_ignore_ascii_case(&self.want)).or(pcs.first()).map(|p| p.name.clone()));
        match pc {
            Some(p) => self.open(&p, 0, "terminal", Start::default()),
            None => self.say("aucun PC connecté ne partage son terminal"),
        }
    }

    fn say(&mut self, m: impl Into<String>) {
        self.note = Some((Instant::now(), m.into()));
    }

    fn on(&mut self, e: Ev) {
        match e {
            Ev::Meta(k, id, title, size) => {
                let (c, r) = size.unwrap_or(self.size);
                if let Some(t) = self.tabs.iter_mut().find(|t| t.key == k) {
                    // The server replays the history: start clean.
                    t.parser = term::new_parser(r, c);
                    (t.id, t.title, t.lost) = (id, title, None);
                }
            }
            Ev::Out(k, d) => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.key == k) {
                    t.parser.process(&d);
                    if let Some(r) = term::dsr_reply(&d, t.parser.screen()) {
                        let _ = t.tx.send(In::Data(r));
                    }
                    if !t.line.is_empty() && !t.parser.screen().contents().trim().is_empty() {
                        let _ = t.tx.send(In::Data(format!("{}\r", std::mem::take(&mut t.line)).into_bytes()));
                    }
                }
            }
            Ev::Lost(k, m) => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.key == k) {
                    t.lost = Some(m);
                }
            }
            Ev::End(k, err) => {
                if let Some(i) = self.tabs.iter().position(|t| t.key == k) {
                    let t = self.tabs.remove(i);
                    if t.id > 0 {
                        self.closed.push((t.pc, t.id));
                    }
                    if i < self.cur {
                        self.cur -= 1;
                    }
                }
                self.cur = self.cur.min(self.tabs.len().saturating_sub(1));
                if let Some(e) = err {
                    self.say(e);
                }
            }
            Ev::State(s) => {
                self.state = s;
                let creating = self.tabs.iter().any(|t| t.id == 0);
                let list: Vec<(String, Term)> = self.pcs().iter().flat_map(|p| p.terms.iter().map(|t| (p.name.clone(), t.clone()))).collect();
                // Forget them once they are really gone from the list (numbers start again after a restart).
                self.closed.retain(|(pc, id)| list.iter().any(|(p, t)| p == pc && t.id == *id));
                if !creating {
                    // Windows closed over there disappear here; their titles follow.
                    let open: Vec<&agent::LinkInfo> = self.state.links.iter().filter(|l| l.online).collect();
                    let known = |pc: &str| open.iter().any(|l| l.pcs.iter().any(|p| p.name == pc));
                    let cur = self.tabs.get(self.cur).map(|t| t.key);
                    self.tabs.retain(|t| t.waiting.is_none() || !known(&t.pc) || list.iter().any(|(pc, x)| *pc == t.pc && x.id == t.id));
                    if let Some(i) = cur.and_then(|k| self.tabs.iter().position(|t| t.key == k)) {
                        self.cur = i;
                    }
                    for (pc, x) in list.iter().filter(|x| x.1.foreign) {
                        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == x.id && t.pc == *pc) {
                            t.title = x.title.clone();
                        }
                    }
                    for (pc, t) in list {
                        if !self.tabs.iter().any(|x| x.id == t.id && x.pc == pc) && !self.closed.contains(&(pc.clone(), t.id)) {
                            self.open(&pc, t.id, &t.title, Start::default());
                        }
                    }
                }
                if !self.asked && !self.pcs().is_empty() && (self.want.is_empty() || self.pcs().iter().any(|p| p.name.eq_ignore_ascii_case(&self.want))) {
                    self.asked = true;
                    if let Some(s) = self.start.take() {
                        return self.open(&s.pc.clone(), 0, "terminal", s);
                    }
                    match self.tabs.iter().position(|t| !t.foreign && (self.want.is_empty() || t.pc.eq_ignore_ascii_case(&self.want))) {
                        Some(i) => self.cur = i,
                        None => self.new_on_current(),
                    }
                }
            }
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if self.size != (cols, rows) && cols >= 20 && rows >= 4 {
            self.size = (cols, rows);
            for t in self.tabs.iter_mut().filter(|t| !t.foreign) {
                t.parser.screen_mut().set_size(term::nz(rows), term::nz(cols));
                let _ = t.tx.send(In::Size(cols, rows));
            }
        }
    }

    fn scroll(&mut self, d: i32) {
        if let Some(t) = self.tabs.get_mut(self.cur) {
            let s = t.parser.screen().scrollback() as i32;
            t.parser.screen_mut().set_scrollback((s + d).max(0) as usize);
        }
    }

    fn send(&mut self, b: Vec<u8>) {
        if let Some(t) = self.tabs.get_mut(self.cur) {
            t.parser.screen_mut().set_scrollback(0);
            let _ = t.tx.send(In::Data(b));
        }
    }

    /// True = leave.
    fn key(&mut self, k: KeyEvent) -> bool {
        if let Some((items, i)) = &mut self.menu {
            match k.code {
                KeyCode::Up => *i = (*i + items.len() - 1) % items.len(),
                KeyCode::Down | KeyCode::Tab => *i = (*i + 1) % items.len(),
                KeyCode::Enter => {
                    let (pc, shell) = items[*i].clone();
                    self.menu = None;
                    self.open(&pc, 0, "terminal", Start { shell, ..Default::default() });
                }
                KeyCode::Esc | KeyCode::F(9) => self.menu = None,
                _ => {}
            }
            return false;
        }
        let n = self.tabs.len();
        match k.code {
            KeyCode::F(10) => return true,
            KeyCode::Esc if n == 0 => return true,
            KeyCode::F(2) => self.new_on_current(),
            KeyCode::F(3) if n > 0 => self.cur = (self.cur + n - 1) % n,
            KeyCode::F(4) if n > 0 => self.cur = (self.cur + 1) % n,
            KeyCode::F(7) => {
                if let Some(t) = self.tabs.get(self.cur) {
                    let ok = copy(t.parser.screen().contents().trim_end());
                    self.say(if ok { "écran copié" } else { "copie impossible" });
                }
            }
            KeyCode::F(8) => {
                if let Some(t) = self.tabs.get(self.cur).filter(|t| t.foreign) {
                    let m = format!("« {} » a été ouvert sur {} : ferme-le avec sa propre commande (stop, exit…)", cut(&t.title, 30), t.pc);
                    self.say(m);
                } else if let Some(t) = self.tabs.get(self.cur) {
                    // It stops what runs in it, a game server for instance: once is not enough.
                    let key = t.key;
                    if !self.closing.take().is_some_and(|(k, at)| k == key && at.elapsed() < Duration::from_secs(5)) {
                        let m = format!("Fermer « {} » arrête ce qui tourne dedans : F8 encore une fois pour confirmer", cut(&t.title, 24));
                        self.closing = Some((key, Instant::now()));
                        return { self.say(m); false };
                    }
                    let (pc, id) = (t.pc.clone(), t.id);
                    self.rt.spawn(async move {
                        if let Ok(s) = agent::open(&pc, Head { op: "kill".into(), id, ..Default::default() }).await {
                            let _ = crate::transport::ask(s).await;
                        }
                    });
                }
            }
            KeyCode::F(9) => {
                let v: Vec<(String, String)> = self.pcs().iter().flat_map(|p| if p.os.contains("Windows") { vec![(p.name.clone(), String::new()), (p.name.clone(), "cmd".to_string())] } else { vec![(p.name.clone(), String::new())] }).collect();
                if v.is_empty() { self.say("aucun PC connecté ne partage son terminal") } else { self.menu = Some((v, 0)) }
            }
            KeyCode::PageUp if k.modifiers.contains(KeyModifiers::SHIFT) => self.scroll(self.size.1 as i32 / 2),
            KeyCode::PageDown if k.modifiers.contains(KeyModifiers::SHIFT) => self.scroll(-(self.size.1 as i32) / 2),
            _ => {
                let app = self.tabs.get(self.cur).is_some_and(|t| t.parser.screen().application_cursor());
                if let Some(b) = term::key_bytes(k, app) {
                    self.send(b);
                }
            }
        }
        false
    }

    fn draw(&mut self, f: &mut Frame) {
        self.wake();
        let a = f.area();
        f.render_widget(Block::new().style(st(MID)), a);
        let mut x = a.x;
        self.hits.clear();
        let many = self.pcs().len() > 1;
        for (i, t) in self.tabs.iter().enumerate() {
            let l = format!(" {}{} {}{} ", if t.foreign { "»" } else { "" }, i + 1, if many { format!("{} ", t.pc) } else { String::new() }, cut(&t.title, 18));
            let w = l.chars().count() as u16;
            if x + w > a.right() {
                break;
            }
            text(f, Rect { x, width: w, ..a }, Span::styled(l, if i == self.cur { sel() } else { st(MID) }));
            self.hits.push((x, x + w));
            x += w;
        }
        let body = Rect { y: a.y + 1, height: a.height.saturating_sub(2), ..a };
        let foot = Rect { y: a.bottom().saturating_sub(1), height: 1, ..a };
        match self.tabs.get(self.cur) {
            Some(t) => {
                if let Some(c) = term::draw(t.parser.screen(), body, f.buffer_mut(), MID, BG) {
                    if self.menu.is_none() {
                        f.set_cursor_position(c);
                    }
                }
                if t.id == 0 {
                    text(f, Rect { x: body.x + 1, y: body.y, ..body }, format!("ouverture d'un terminal sur {}…", t.pc));
                }
            }
            None => {
                let m = self.state.links.iter().find(|l| l.on).map(|l| format!("{} : {}", l.name, l.message)).unwrap_or("aucun PC connecté. Quitte avec Échap, puis « Me connecter ».".into());
                text(f, Rect { x: body.x + 2, y: body.y + 1, width: body.width.saturating_sub(4), ..body }, m);
            }
        }
        let lost = self.tabs.get(self.cur).and_then(|t| t.lost.clone());
        let back = self.tabs.get(self.cur).map(|t| t.parser.screen().scrollback()).unwrap_or(0);
        let note = lost.or_else(|| self.note.as_ref().filter(|n| n.0.elapsed() < Duration::from_secs(5)).map(|n| n.1.clone()));
        if let Some(n) = note {
            text(f, foot, Span::styled(format!(" {n}"), bold()));
        } else if back > 0 {
            text(f, foot, Span::styled(format!(" historique : {back} lignes plus haut (tape pour revenir)"), bold()));
        } else {
            keys(f, foot, &[("F2", "nouveau"), ("F3/F4", "onglets"), ("F9", "choisir le PC"), ("F7", "copier"), ("F8", "fermer"), ("F10", "quitter")]);
        }
        if let Some((v, i)) = &self.menu {
            let r = window(f, 48, v.len() as u16 + 2, "Nouveau terminal sur");
            for (k, (pc, sh)) in v.iter().enumerate() {
                let l = format!("{:<w$}", format!(" {pc}  {}", if sh.is_empty() { "PowerShell" } else { "CMD" }), w = r.width as usize);
                text(f, Rect { y: r.y + k as u16, ..r }, Span::styled(l, if k == *i { sel() } else { st(MID) }));
            }
        }
    }
}

/// Returns when the user leaves; terminals keep running on their PC.
pub fn run(rt: &Handle, tui: &mut Tui, pc: &str, start: Option<Start>) -> Result<()> {
    rt.block_on(agent::ensure())?;
    let (ev, mut from_links) = unbounded_channel();
    let s = tui.t.size()?;
    let mut app = App {
        rt: rt.clone(),
        ev: ev.clone(),
        tabs: vec![],
        cur: 0,
        next: 0,
        size: (s.width.max(20), s.height.saturating_sub(2).max(4)),
        state: Default::default(),
        asked: false,
        want: pc.into(),
        start,
        menu: None,
        note: None,
        hits: vec![],
        closed: vec![],
        closing: None,
    };
    let poll = rt.spawn(async move {
        let mut wait = 60;
        loop {
            let s = agent::state().await;
            if s.links.iter().any(|l| l.online) {
                wait = 700;
            }
            if ev.send(Ev::State(s)).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
    });
    let wake = std::sync::Arc::new(Wake::new());
    let (tx, rx) = std::sync::mpsc::channel();
    let w2 = wake.clone();
    rt.spawn(async move {
        while let Some(e) = from_links.recv().await {
            if tx.send(e).is_err() {
                return;
            }
            w2.ring();
        }
    });
    let mut dirty = true;
    let mut drawn = Instant::now();
    loop {
        while let Ok(e) = rx.try_recv() {
            app.on(e);
            dirty = true;
        }
        if let Some(s) = tui.resized() {
            app.resize(s.width, s.height.saturating_sub(2));
            dirty = true;
        }
        if dirty || drawn.elapsed() > Duration::from_secs(1) {
            tui.t.draw(|f| app.draw(f))?;
            (dirty, drawn) = (false, Instant::now());
        }
        wake.wait();
        // Take everything already typed or pasted before drawing again.
        while event::poll(Duration::ZERO)? {
            dirty = true;
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    if app.key(k) {
                        poll.abort();
                        return Ok(());
                    }
                }
                Event::Paste(s) => {
                    let b = app.tabs.get(app.cur).is_some_and(|t| t.parser.screen().bracketed_paste());
                    app.send(term::paste_bytes(&s, b));
                }
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::ScrollUp => app.scroll(3),
                    MouseEventKind::ScrollDown => app.scroll(-3),
                    MouseEventKind::Down(MouseButton::Left) if m.row == 0 => {
                        if let Some(i) = app.hits.iter().position(|h| (h.0..h.1).contains(&m.column)) {
                            app.cur = i;
                        }
                    }
                    MouseEventKind::Down(MouseButton::Right) => {
                        if let Some(s) = paste() {
                            let b = app.tabs.get(app.cur).is_some_and(|t| t.parser.screen().bracketed_paste());
                            app.send(term::paste_bytes(&s, b));
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

/// Sleeps until a key is pressed or a link has something to show, whichever comes first. Looking at both
/// in turn would add up to 15 ms (one tick of the Windows clock) to every character.
struct Wake {
    #[cfg(windows)]
    h: [windows_sys::Win32::Foundation::HANDLE; 2],
}
#[cfg(windows)]
unsafe impl Send for Wake {}
#[cfg(windows)]
unsafe impl Sync for Wake {}
#[cfg(windows)]
impl Wake {
    fn new() -> Wake {
        use windows_sys::Win32::{Storage::FileSystem::*, System::Threading::CreateEventW};
        let name: Vec<u16> = "CONIN$\0".encode_utf16().collect();
        unsafe {
            Wake {
                h: [
                    CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()),
                    CreateFileW(name.as_ptr(), FILE_GENERIC_READ | FILE_GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()),
                ],
            }
        }
    }
    fn ring(&self) {
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.h[0]) };
    }
    fn wait(&self) {
        use windows_sys::Win32::{Foundation::*, System::Threading::*};
        let n = if self.h[1] == INVALID_HANDLE_VALUE { 1 } else { 2 };
        // The timeout is for the clock on screen and the window size.
        if unsafe { WaitForMultipleObjects(n, self.h.as_ptr(), 0, 50) } == WAIT_FAILED {
            std::thread::sleep(Duration::from_millis(8));
        }
    }
}
#[cfg(windows)]
impl Drop for Wake {
    fn drop(&mut self) {
        for h in self.h {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(h) };
        }
    }
}
#[cfg(not(windows))]
impl Wake {
    fn new() -> Wake {
        Wake {}
    }
    fn ring(&self) {}
    fn wait(&self) {
        let _ = event::poll(Duration::from_millis(8));
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn output_wakes_the_screen_at_once() {
        let w = std::sync::Arc::new(super::Wake::new());
        let mut v: Vec<_> = (0..20)
            .map(|_| {
                let (w2, (tx, rx)) = (w.clone(), std::sync::mpsc::channel());
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    tx.send(std::time::Instant::now()).unwrap();
                    w2.ring();
                });
                loop {
                    w.wait();
                    if let Ok(t) = rx.try_recv() {
                        return t.elapsed();
                    }
                }
            })
            .collect();
        v.sort();
        assert!(v[10] < std::time::Duration::from_millis(3), "{v:?}");
    }

    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    /// Needs a connected PC sharing its terminal (PCLINK_HOME of a running agent, PCLINK_LIVE=1).
    #[test]
    fn live_terminal() {
        if std::env::var("PCLINK_LIVE").is_err() {
            return;
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (ev, mut rx) = unbounded_channel();
        let mut a = App { rt: rt.handle().clone(), ev, tabs: vec![], cur: 0, next: 0, size: (110, 28), state: Default::default(), asked: false, want: String::new(), start: None, menu: None, note: None, hits: vec![], closed: vec![], closing: None };
        let mut t = Terminal::new(TestBackend::new(110, 30)).unwrap();
        let mut until = |a: &mut App, what: &str, ok: &dyn Fn(&App, &str) -> bool| {
            let t0 = Instant::now();
            loop {
                let s = rt.block_on(agent::state());
                a.on(Ev::State(s));
                while let Ok(e) = rx.try_recv() {
                    a.on(e);
                }
                t.draw(|f| a.draw(f)).unwrap();
                let s: String = t.backend().buffer().content().iter().map(|c| c.symbol()).collect();
                if ok(a, &s) {
                    return println!("{what}: {} ms", t0.elapsed().as_millis());
                }
                assert!(t0.elapsed() < Duration::from_secs(25), "timeout {what}: {s}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until(&mut a, "prompt", &|_, s| s.contains("PS C:"));
        for c in "echo (40000+2042)".chars().map(KeyCode::Char).chain([KeyCode::Enter]) {
            a.key(KeyEvent::new(c, KeyModifiers::NONE));
        }
        until(&mut a, "echo", &|_, s| s.contains("42042"));
        a.key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
        until(&mut a, "second tab", &|a, _| a.tabs.iter().filter(|t| !t.foreign && t.id > 0).count() == 2);
        for _ in 0..2 {
            let n = a.tabs.len();
            a.key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE));
            until(&mut a, "asks first", &|a, s| a.tabs.len() == n && s.contains("F8 encore"));
            a.key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE));
            until(&mut a, "closed", &|a, _| a.tabs.len() < n);
            // It must not come back while the other PC's list catches up.
            let t = Instant::now();
            until(&mut a, "stays closed", &|a, _| {
                assert!(a.tabs.len() < n, "a closed tab came back");
                t.elapsed() > Duration::from_secs(4)
            });
        }
    }
}
