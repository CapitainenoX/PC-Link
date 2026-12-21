//! Client workspace: tabs of remote terminals + live drive, link and machine status.

use super::server_ui::keys;
use super::term::{self, Parser};
use super::*;
use crate::common::{Info, Link, human_bytes};
use crate::proxy::Proxy;
use crate::remote::{self, PtyIn, PtyOut};
use crate::server::SessionInfo;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use parking_lot::Mutex;
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    widgets::{Paragraph, Sparkline, Wrap},
};
use std::{collections::VecDeque, sync::Arc, sync::atomic::Ordering::Relaxed, time::Duration};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub enum MountState {
    Pending,
    Mounted(char),
    Failed(String),
}

pub struct Shared {
    pub info: Info,
    pub ping: VecDeque<u64>,
    pub online: bool,
    pub mount: MountState,
}

impl Shared {
    pub fn new(info: Info) -> Arc<Mutex<Shared>> {
        Arc::new(Mutex::new(Shared { info, ping: VecDeque::new(), online: true, mount: MountState::Pending }))
    }
}

enum Ev {
    Meta(u64, u64, String),
    Out(u64, Vec<u8>),
    Closed(u64, Option<String>),
    Sessions(Vec<SessionInfo>),
}

struct Tab {
    id: u64,          // local tab id
    sid: Option<u64>, // server terminal id (None until the server answered)
    title: String,
    parser: Parser,
    input: UnboundedSender<PtyIn>,
}

impl Tab {
    fn name(&self, n: usize) -> String {
        let t = self.parser.callbacks().title.clone().unwrap_or_else(|| self.title.clone());
        let t = t.rsplit(['\\', '/']).next().unwrap_or(&t).trim_end_matches(".exe").to_string();
        let t: String = t.chars().take(18).collect();
        format!("{n} {t}")
    }
}

struct App {
    rt: tokio::runtime::Handle,
    link: Link,
    proxy: Arc<Proxy>,
    shared: Arc<Mutex<Shared>>,
    tabs: Vec<Tab>,
    cur: usize,
    next_id: u64,
    ev_tx: UnboundedSender<Ev>,
    size: (u16, u16), // terminal rows, cols
    side: bool,
    t0: Instant,
    down_hist: VecDeque<u64>,
    up_hist: VecDeque<u64>,
    last: (u64, u64, Instant),
    flash: Option<(Instant, String)>,
    tab_hits: Vec<(u16, u16, usize)>, // x0, x1, tab index (usize::MAX = "+")
    tab_row: u16,
    term_rect: Rect,
    remote: Vec<SessionInfo>,
    synced: bool,
}

impl App {
    /// New terminal on the server (`attach = None`) or join an existing one.
    fn spawn_tab(&mut self, attach: Option<u64>) {
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx) = unbounded_channel();
        let (rows, cols) = self.size;
        let ev = self.ev_tx.clone();
        let ev2 = self.ev_tx.clone();
        let link = self.link.clone();
        self.rt.spawn(async move {
            let r = remote::pty(link, attach, cols, rows, String::new(), rx, move |o| {
                let _ = ev.send(match o {
                    PtyOut::Data(b) => Ev::Out(id, b),
                    PtyOut::Meta { id: sid, title } => Ev::Meta(id, sid, title),
                });
            })
            .await;
            let _ = ev2.send(Ev::Closed(id, r.err().map(|e| e.to_string())));
        });
        self.tabs.push(Tab { id, sid: attach, title: "terminal".into(), parser: term::new_parser(rows, cols), input: tx });
        if attach.is_none() || self.tabs.len() == 1 {
            self.cur = self.tabs.len() - 1;
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        if (rows, cols) == self.size || rows < 2 || cols < 10 {
            return;
        }
        self.size = (rows, cols);
        for t in &mut self.tabs {
            t.parser.screen_mut().set_size(term::nz(rows), term::nz(cols));
            let _ = t.input.send(PtyIn::Resize(cols, rows));
        }
    }

    fn send(&mut self, b: Vec<u8>) {
        if let Some(t) = self.tabs.get_mut(self.cur) {
            t.parser.screen_mut().set_scrollback(0);
            let _ = t.input.send(PtyIn::Data(b));
        }
    }

    fn scroll(&mut self, delta: i32) {
        if let Some(t) = self.tabs.get_mut(self.cur) {
            let s = t.parser.screen().scrollback() as i32;
            t.parser.screen_mut().set_scrollback((s + delta).max(0) as usize);
        }
    }

    fn sample(&mut self) {
        let (d, u) = (self.proxy.down.load(Relaxed), self.proxy.up.load(Relaxed));
        let dt = self.last.2.elapsed().as_secs_f64();
        if dt >= 0.5 {
            hist(&mut self.down_hist, ((d - self.last.0) as f64 / dt) as u64);
            hist(&mut self.up_hist, ((u - self.last.1) as f64 / dt) as u64);
            self.last = (d, u, Instant::now());
        }
    }

    fn letter(&self) -> Option<char> {
        match self.shared.lock().mount {
            MountState::Mounted(c) => Some(c),
            _ => None,
        }
    }
}

fn hist(h: &mut VecDeque<u64>, v: u64) {
    if h.len() >= 240 {
        h.pop_front();
    }
    h.push_back(v);
}

pub fn run(rt: tokio::runtime::Handle, link: Link, proxy: Arc<Proxy>, shared: Arc<Mutex<Shared>>) -> anyhow::Result<()> {
    let mut tui = Tui::enter();
    let (ev_tx, mut ev_rx): (_, UnboundedReceiver<Ev>) = unbounded_channel();
    let mut app = App {
        rt,
        link,
        proxy,
        shared,
        tabs: vec![],
        cur: 0,
        next_id: 1,
        ev_tx,
        size: (0, 0),
        side: true,
        t0: Instant::now(),
        down_hist: VecDeque::new(),
        up_hist: VecDeque::new(),
        last: (0, 0, Instant::now()),
        flash: None,
        tab_hits: vec![],
        tab_row: 1,
        term_rect: Rect::default(),
        remote: vec![],
        synced: false,
    };
    // Keep the tab list in sync with the terminals living on the server.
    {
        let (link, ev) = (app.link.clone(), app.ev_tx.clone());
        app.rt.spawn(async move {
            let c = crate::common::http_client();
            loop {
                if let Ok(l) = remote::list_sessions(&c, &link).await {
                    if ev.send(Ev::Sessions(l)).is_err() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
        });
    }
    loop {
        // Drain remote output before drawing (bounded so input stays responsive).
        let mut budget = 512;
        while budget > 0 {
            match ev_rx.try_recv() {
                Ok(Ev::Meta(id, sid, title)) => {
                    if let Some(t) = app.tabs.iter_mut().find(|t| t.id == id) {
                        t.sid = Some(sid);
                        t.title = title;
                    }
                }
                Ok(Ev::Sessions(list)) => {
                    // Join every server terminal we don't show yet (opened elsewhere, or before we came).
                    if app.size.0 > 0 && app.tabs.iter().all(|t| t.sid.is_some()) {
                        for s in &list {
                            if !app.tabs.iter().any(|t| t.sid == Some(s.id)) {
                                app.spawn_tab(Some(s.id));
                            }
                        }
                        if !app.synced && list.is_empty() && app.tabs.is_empty() {
                            app.spawn_tab(None);
                        }
                        app.synced = true;
                    }
                    app.remote = list;
                }
                Ok(Ev::Out(id, b)) => {
                    if let Some(t) = app.tabs.iter_mut().find(|t| t.id == id) {
                        t.parser.process(&b);
                        if let Some(r) = term::dsr_reply(&b, t.parser.screen()) {
                            let _ = t.input.send(PtyIn::Data(r));
                        }
                    }
                }
                Ok(Ev::Closed(id, err)) => {
                    if let Some(i) = app.tabs.iter().position(|t| t.id == id) {
                        app.tabs.remove(i);
                        if app.cur >= app.tabs.len() {
                            app.cur = app.tabs.len().saturating_sub(1);
                        }
                    }
                    if let Some(e) = err {
                        app.flash = Some((Instant::now(), format!("terminal fermé : {e}")));
                    }
                }
                Err(_) => break,
            }
            budget -= 1;
        }
        app.sample();
        let mut rect = Rect::default();
        tui.term.draw(|f| rect = draw(f, &mut app))?;
        app.resize(rect.height, rect.width);

        if !event::poll(Duration::from_millis(16))? {
            continue;
        }
        // Handle every queued event before the next frame (fast typing / paste).
        loop {
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
                    match k.code {
                        KeyCode::F(10) => return Ok(()),
                        KeyCode::F(2) => app.spawn_tab(None),
                        KeyCode::F(3) if !app.tabs.is_empty() => app.cur = (app.cur + app.tabs.len() - 1) % app.tabs.len(),
                        KeyCode::F(4) if !app.tabs.is_empty() => app.cur = (app.cur + 1) % app.tabs.len(),
                        KeyCode::F(5) => match app.letter() {
                            Some(l) => crate::mount::open_explorer(l),
                            None => app.flash = Some((Instant::now(), "le disque n'est pas monté".into())),
                        },
                        KeyCode::F(6) => app.side = !app.side,
                        KeyCode::F(8) if !app.tabs.is_empty() => {
                            // Kills the terminal on the server (for every client); the tab goes when it ends.
                            if let Some(sid) = app.tabs[app.cur].sid {
                                let link = app.link.clone();
                                app.rt.spawn(async move { remote::kill_session(&crate::common::http_client(), &link, sid).await });
                            }
                        }
                        KeyCode::PageUp if shift => app.scroll(app.size.0 as i32 / 2),
                        KeyCode::PageDown if shift => app.scroll(-(app.size.0 as i32) / 2),
                        _ => {
                            let ac = app.tabs.get(app.cur).map(|t| t.parser.screen().application_cursor()).unwrap_or(false);
                            if let Some(b) = term::key_bytes(k, ac) {
                                app.send(b);
                            }
                        }
                    }
                }
                Event::Paste(s) => {
                    let br = app.tabs.get(app.cur).map(|t| t.parser.screen().bracketed_paste()).unwrap_or(false);
                    app.send(term::paste_bytes(&s, br));
                }
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::ScrollUp => app.scroll(3),
                    MouseEventKind::ScrollDown => app.scroll(-3),
                    MouseEventKind::Down(MouseButton::Left) if m.row == app.tab_row => {
                        if let Some(&(_, _, i)) = app.tab_hits.iter().find(|(a, b, _)| m.column >= *a && m.column < *b) {
                            if i == usize::MAX { app.spawn_tab(None) } else { app.cur = i }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

/// Draws everything; returns the terminal content rect (drives PTY size).
fn draw(f: &mut Frame, app: &mut App) -> Rect {
    let area = f.area();
    fill(f.buffer_mut(), area, BG);
    let rows = Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(4), Constraint::Length(1)]).split(area);
    let sh = app.shared.lock();

    // ── top bar
    let mut top = mark(app.t0);
    let (dot, dc) = if sh.online { ("●", OK) } else { ("●", BAD) };
    top.push(Span::styled(format!("{dot} "), bold(dc)));
    top.push(Span::styled(sh.info.host.clone(), bold(TEXT)));
    // Root path gets what is left once the right-hand status (~62 cols) is placed; keep its tail.
    let room = (area.width as usize).saturating_sub(62 + 14 + sh.info.host.chars().count());
    let root: Vec<char> = sh.info.root.chars().collect();
    let root = if root.len() <= room { sh.info.root.clone() } else if room > 4 { format!("…{}", root[root.len() - (room - 1)..].iter().collect::<String>()) } else { String::new() };
    top.push(Span::styled(format!("  {root}"), st(DIM)));
    f.render_widget(Paragraph::new(Line::from(top)).style(Style::default().bg(PANEL)), rows[0]);
    let ping = sh.ping.back().copied();
    let pc = match ping {
        Some(p) if p < 80 => OK,
        Some(p) if p < 200 => AMBER,
        _ => BAD,
    };
    let drive = match &sh.mount {
        MountState::Mounted(c) => Span::styled(format!(" {c}: "), Style::default().fg(BG).bg(TEAL).add_modifier(Modifier::BOLD)),
        MountState::Pending => Span::styled(format!(" {} montage ", spinner(app.t0)), Style::default().fg(BG).bg(AMBER)),
        MountState::Failed(_) => Span::styled(" sans disque ", Style::default().fg(BG).bg(BAD)),
    };
    let right = Line::from(vec![
        Span::styled("↓ ", st(TEAL)),
        Span::styled(rate(*app.down_hist.back().unwrap_or(&0)), st(TEXT)),
        Span::styled("  ↑ ", st(AMBER)),
        Span::styled(rate(*app.up_hist.back().unwrap_or(&0)), st(TEXT)),
        Span::styled("   ping ", st(DIM)),
        Span::styled(ping.map(|p| format!("{p} ms")).unwrap_or("…".into()), bold(pc)),
        Span::raw("  "),
        drive,
        Span::raw(" "),
    ]);
    f.render_widget(Paragraph::new(right).alignment(ratatui::layout::Alignment::Right), rows[0]);

    // ── tab bar (clickable)
    app.tab_hits.clear();
    app.tab_row = rows[1].y;
    let mut spans = vec![Span::raw(" ")];
    let mut x = rows[1].x + 1;
    for (i, t) in app.tabs.iter().enumerate() {
        let shared = t.sid.and_then(|sid| app.remote.iter().find(|r| r.id == sid)).map(|r| r.viewers).unwrap_or(1);
        let label = if shared > 1 { format!(" {} ◉{shared} ", t.name(i + 1)) } else { format!(" {} ", t.name(i + 1)) };
        let w = label.chars().count() as u16;
        let s = if i == app.cur { Style::default().fg(BG).bg(AMBER).add_modifier(Modifier::BOLD) } else { Style::default().fg(DIM).bg(PANEL) };
        spans.push(Span::styled(label, s));
        spans.push(Span::raw(" "));
        app.tab_hits.push((x, x + w, i));
        x += w + 1;
    }
    spans.push(Span::styled(" + ", Style::default().fg(TEAL).bg(PANEL).add_modifier(Modifier::BOLD)));
    app.tab_hits.push((x, x + 3, usize::MAX));
    f.render_widget(Paragraph::new(Line::from(spans)), rows[1]);

    // ── main: terminal (+ side panel when there is room)
    let show_side = app.side && rows[2].width >= 110;
    let main = if show_side {
        Layout::horizontal([Constraint::Min(40), Constraint::Length(36)]).split(rows[2])
    } else {
        Layout::horizontal([Constraint::Min(10), Constraint::Length(0)]).split(rows[2])
    };
    let scroll = app.tabs.get(app.cur).map(|t| t.parser.screen().scrollback()).unwrap_or(0);
    let title = if scroll > 0 { format!("TERMINAL  ↑ historique -{scroll}") } else { "TERMINAL".into() };
    let block = panel(&title, true).style(Style::default().bg(BG));
    let inner = block.inner(main[0]);
    f.render_widget(block, main[0]);
    app.term_rect = inner;
    match app.tabs.get(app.cur) {
        Some(t) => {
            if let Some(c) = term::draw(t.parser.screen(), inner, f.buffer_mut(), TEXT, BG) {
                f.set_cursor_position(c);
            }
        }
        None => {
            let msg = vec![
                Line::raw(""),
                Line::from(Span::styled(if app.synced { "aucun terminal ouvert" } else { "synchronisation des terminaux…" }, bold(TEXT))),
                Line::from(Span::styled("F2 ou + pour en ouvrir un", st(DIM))),
            ];
            f.render_widget(Paragraph::new(msg).alignment(ratatui::layout::Alignment::Center), inner);
        }
    }
    if show_side {
        draw_side(f, app, &sh, main[1]);
    }

    // ── footer
    let flash = app.flash.as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(5));
    let line = match flash {
        Some((_, m)) => Line::from(vec![Span::styled(" ● ", bold(AMBER)), Span::styled(m.clone(), st(TEXT))]),
        None => {
            let mut k = vec![("F2", "nouveau"), ("F3/F4", "onglets"), ("F5", "explorateur"), ("F6", "panneau"), ("F8", "tuer"), ("F10", "quitter (les terminaux restent)")];
            if area.width < 100 {
                k.retain(|(a, _)| matches!(*a, "F2" | "F3/F4" | "F10"));
            }
            Line::from(keys(&k))
        }
    };
    f.render_widget(Paragraph::new(line).style(Style::default().bg(PANEL)), rows[3]);
    inner
}

fn draw_side(f: &mut Frame, app: &App, sh: &Shared, area: Rect) {
    let rows = Layout::vertical([Constraint::Length(5), Constraint::Length(5), Constraint::Length(8), Constraint::Min(3)]).split(area);

    // Drive
    let b = panel("DISQUE", false);
    let inner = b.inner(rows[0]);
    f.render_widget(b, rows[0]);
    let lines = match &sh.mount {
        MountState::Mounted(c) => vec![
            Line::from(vec![Span::styled(format!(" {c}:\\ "), bold(TEAL)), Span::styled("monté · comme un disque local", st(TEXT))]),
            Line::from(Span::styled(format!(" {}", app.proxy.unc()), st(DIM))),
            Line::from(Span::styled(" F5 ouvre l'explorateur", st(DIM))),
        ],
        MountState::Pending => vec![Line::from(vec![Span::styled(format!(" {} ", spinner(app.t0)), bold(AMBER)), Span::styled("montage du lecteur…", st(TEXT))])],
        MountState::Failed(e) => vec![Line::from(Span::styled(format!(" {e}"), st(BAD)))],
    };
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);

    // Machine
    let b = panel("MACHINE", false);
    let inner = b.inner(rows[1]);
    f.render_widget(b, rows[1]);
    let i = &sh.info;
    let w = inner.width.saturating_sub(1);
    let mem = if i.mem_total > 0 { i.mem_used as f64 / i.mem_total as f64 } else { 0.0 };
    let disk = if i.disk_total > 0 { 1.0 - i.disk_free as f64 / i.disk_total as f64 } else { 0.0 };
    f.render_widget(
        Paragraph::new(vec![
            meter(" CPU", i.cpu as f64 / 100.0, format!("{:>3.0}%", i.cpu), w),
            meter(" RAM", mem, human_bytes(i.mem_used), w),
            meter(" DISK", disk, format!("{} lib.", human_bytes(i.disk_free)), w),
        ]),
        inner,
    );

    // Link
    let b = panel("LIAISON", false);
    let inner = b.inner(rows[2]);
    f.render_widget(b, rows[2]);
    let parts = Layout::vertical([Constraint::Length(1), Constraint::Length(2), Constraint::Length(1), Constraint::Length(2)]).split(inner);
    let take = |h: &VecDeque<u64>| -> Vec<u64> { h.iter().rev().take(inner.width as usize).rev().copied().collect() };
    let pings: Vec<u64> = take(&sh.ping);
    let avg = if pings.is_empty() { 0 } else { pings.iter().sum::<u64>() / pings.len() as u64 };
    f.render_widget(Paragraph::new(Line::from(vec![Span::styled(" latence ", st(DIM)), Span::styled(format!("moy. {avg} ms"), st(TEXT))])), parts[0]);
    f.render_widget(Sparkline::default().data(&pings).style(st(OK)), parts[1]);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" débit ", st(DIM)),
            Span::styled(format!("↓ {}  ↑ {}", human_bytes(app.proxy.down.load(Relaxed)), human_bytes(app.proxy.up.load(Relaxed))), st(TEXT)),
        ])),
        parts[2],
    );
    let d = take(&app.down_hist);
    f.render_widget(Sparkline::default().data(&d).style(st(TEAL)), parts[3]);

    // Activity
    let b = panel("FICHIERS", false);
    let inner = b.inner(rows[3]);
    f.render_widget(b, rows[3]);
    let log = app.proxy.log.lock();
    let lines: Vec<Line> = log
        .iter()
        .rev()
        .take(inner.height as usize)
        .rev()
        .map(|(_, m, p)| {
            let c = if m == "GET" { TEAL } else { AMBER };
            let name: String = p.chars().rev().take(inner.width.saturating_sub(9) as usize).collect::<Vec<_>>().into_iter().rev().collect();
            Line::from(vec![Span::styled(format!(" {m:<6} "), bold(c)), Span::styled(name, st(TEXT))])
        })
        .collect();
    if lines.is_empty() {
        f.render_widget(Paragraph::new(Span::styled(" rien pour l'instant", st(DIM))), inner);
    } else {
        f.render_widget(Paragraph::new(lines), inner);
    }
}
