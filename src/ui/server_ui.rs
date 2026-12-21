//! Server dashboard: connection code, tunnel status, live traffic, system load, activity.

use super::*;
use crate::common::{Info, Link, human_bytes};
use crate::server::{Lvl, ServerState};
use crate::tunnel::TunnelState;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    text::Text,
    widgets::{Paragraph, Sparkline, Wrap},
};
use std::{collections::VecDeque, sync::Arc, sync::atomic::Ordering::Relaxed, time::Duration};
use tokio::sync::watch;

struct App {
    st: Arc<ServerState>,
    tunnel: watch::Receiver<TunnelState>,
    local_base: String,
    t0: Instant,
    rx_hist: VecDeque<u64>,
    tx_hist: VecDeque<u64>,
    last: (u64, u64, Instant),
    info: Info,
    info_at: Instant,
    flash: Option<(Instant, String)>,
    reveal: bool,
}

impl App {
    fn link(&self) -> Option<Link> {
        let key = self.st.key.lock().clone();
        match &*self.tunnel.borrow() {
            TunnelState::Online(u) => Some(Link { base: u.clone(), key }),
            _ if self.local_base.starts_with("http") => Some(Link { base: self.local_base.clone(), key }),
            _ => None,
        }
    }

    fn sample(&mut self) {
        let (i, o) = (self.st.bytes_in.load(Relaxed), self.st.bytes_out.load(Relaxed));
        let dt = self.last.2.elapsed().as_secs_f64().max(0.001);
        if dt >= 0.5 {
            push(&mut self.rx_hist, ((i - self.last.0) as f64 / dt) as u64);
            push(&mut self.tx_hist, ((o - self.last.1) as f64 / dt) as u64);
            self.last = (i, o, Instant::now());
        }
        if self.info_at.elapsed() > Duration::from_secs(2) {
            self.info = self.st.info();
            self.info_at = Instant::now();
        }
    }
}

fn push(h: &mut VecDeque<u64>, v: u64) {
    if h.len() >= 240 {
        h.pop_front();
    }
    h.push_back(v);
}

/// `local_base`: "" when a tunnel is used, else the direct URL (LAN / local mode).
pub fn run(st: Arc<ServerState>, tunnel: watch::Receiver<TunnelState>, local_base: String) -> anyhow::Result<()> {
    let mut tui = Tui::enter();
    let info = st.info();
    let mut app = App {
        st,
        tunnel,
        local_base,
        t0: Instant::now(),
        rx_hist: VecDeque::new(),
        tx_hist: VecDeque::new(),
        last: (0, 0, Instant::now()),
        info,
        info_at: Instant::now(),
        flash: None,
        reveal: false,
    };
    let mut saved: Option<String> = None;
    loop {
        app.sample();
        if let Some(l) = app.link() {
            let code = l.encode();
            if saved.as_deref() != Some(&code) {
                let _ = std::fs::write(crate::common::state_dir().join("server-code.txt"), &code);
                saved = Some(code);
            }
        }
        tui.term.draw(|f| draw(f, &app))?;
        if event::poll(Duration::from_millis(60))? {
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                    KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc | KeyCode::F(10) => break,
                    KeyCode::Char('c') if k.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => break,
                    KeyCode::Char('c') | KeyCode::Char('C') => {
                        let msg = match app.link() {
                            Some(l) if copy(&l.encode()) => "code copié dans le presse-papiers",
                            Some(_) => "copie impossible — le code est aussi dans ~/.pclink/server-code.txt",
                            None => "tunnel pas encore prêt",
                        };
                        app.flash = Some((Instant::now(), msg.into()));
                    }
                    KeyCode::Char('v') | KeyCode::Char('V') => app.reveal = !app.reveal,
                    KeyCode::Char('r') | KeyCode::Char('R') => {
                        *app.st.key.lock() = crate::common::new_key();
                        app.st.log(Lvl::Warn, "nouvelle clé : l'ancien code ne marche plus");
                        app.flash = Some((Instant::now(), "nouvelle clé générée — ancien code révoqué".into()));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(())
}

fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    fill(f.buffer_mut(), area, BG);
    let tall = area.height >= 30 && area.width >= 60;
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(if tall { 5 } else { 0 }),
        Constraint::Length(code_height(app, area.width)),
        Constraint::Min(6),
        Constraint::Length(1),
    ])
    .split(area);

    // Top bar
    let mut top = mark(app.t0);
    top.push(Span::styled("serveur ", st(DIM)));
    top.push(Span::styled(format!("· {} · {}", app.info.host, short_os(&app.info.os)), st(DIM)));
    let up = app.t0.elapsed().as_secs();
    let right = format!("en ligne depuis {:02}:{:02}:{:02} ", up / 3600, up / 60 % 60, up % 60);
    f.render_widget(Paragraph::new(Line::from(top)).style(Style::default().bg(PANEL)), rows[0]);
    f.render_widget(Paragraph::new(Span::styled(right, st(DIM))).alignment(ratatui::layout::Alignment::Right), rows[0]);

    if tall {
        let x = rows[1].x + (rows[1].width.saturating_sub(LOGO_W)) / 2;
        logo(f.buffer_mut(), x, rows[1].y + 1, app.t0);
        let tag = "ton PC, ailleurs — comme un disque branché à côté";
        f.render_widget(Paragraph::new(Span::styled(tag, st(DIM))).alignment(ratatui::layout::Alignment::Center), Rect { y: rows[1].y + 4, height: 1, ..rows[1] });
    }

    draw_code(f, app, rows[2]);

    let wide = rows[3].width >= 96;
    let cols = if wide {
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).split(rows[3])
    } else {
        Layout::vertical([Constraint::Min(4), Constraint::Length(9)]).split(rows[3])
    };
    draw_log(f, app, cols[0]);
    draw_side(f, app, cols[1]);

    // Footer
    let flash = app.flash.as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(4));
    let line = if let Some((_, m)) = flash {
        Line::from(vec![Span::styled(" ✓ ", bold(OK)), Span::styled(m.clone(), st(TEXT))])
    } else {
        Line::from(keys(&[("C", "copier le code"), ("V", "afficher/masquer"), ("R", "nouvelle clé"), ("Q", "arrêter")]))
    };
    f.render_widget(Paragraph::new(line).style(Style::default().bg(PANEL)), rows[4]);
}

pub fn keys(k: &[(&str, &str)]) -> Vec<Span<'static>> {
    let mut v = vec![Span::raw(" ")];
    for (key, what) in k {
        v.push(Span::styled(format!(" {key} "), Style::default().fg(BG).bg(AMBER).add_modifier(Modifier::BOLD)));
        v.push(Span::styled(format!(" {what}  "), st(DIM)));
    }
    v
}

fn short_os(os: &str) -> String {
    os.split_whitespace().take(3).collect::<Vec<_>>().join(" ")
}

fn code_height(app: &App, w: u16) -> u16 {
    let inner = w.saturating_sub(6).max(20) as usize;
    let len = app.link().map(|l| l.encode().len()).unwrap_or(40);
    let lines = if app.reveal { len.div_ceil(inner) } else { 1 };
    (lines as u16 + 5).min(14)
}

fn draw_code(f: &mut Frame, app: &App, area: Rect) {
    let block = panel("CODE DE CONNEXION", true);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };
    let t = app.tunnel.borrow().clone();
    let (dot, status) = match (&t, app.local_base.is_empty()) {
        (_, false) => (Span::styled("● ", bold(OK)), Span::styled(format!("direct  {}", app.local_base), st(TEXT))),
        (TunnelState::Online(u), _) => {
            let pulse = (app.t0.elapsed().as_millis() / 500) % 2 == 0;
            (Span::styled("● ", bold(if pulse { OK } else { Color::Rgb(60, 150, 95) })), Span::styled(format!("EN LIGNE  {u}"), st(TEXT)))
        }
        (TunnelState::Starting(m), _) => (Span::styled(format!("{} ", spinner(app.t0)), bold(AMBER)), Span::styled(m.clone(), st(TEXT))),
        (TunnelState::Failed(m), _) => (Span::styled("✕ ", bold(BAD)), Span::styled(m.clone(), st(BAD))),
    };
    let mut lines = vec![Line::from(vec![dot, status]), Line::raw("")];
    match app.link() {
        Some(l) => {
            let code = l.encode();
            if app.reveal {
                lines.push(Line::from(Span::styled(code, bold(CREAM))));
            } else {
                let shown: String = code.chars().take(14).collect();
                lines.push(Line::from(vec![
                    Span::styled(shown, bold(CREAM)),
                    Span::styled("•".repeat((inner.width as usize).saturating_sub(40).min(48)), st(DIM)),
                    Span::styled(format!("  {} caractères", code.len()), st(DIM)),
                ]));
            }
            lines.push(Line::from(Span::styled("Sur l'autre PC :  pclink connect <code>   ·   ce code = accès total, garde-le secret", st(DIM))));
        }
        None => lines.push(Line::from(Span::styled("le code apparaît dès que le tunnel est ouvert…", st(DIM)))),
    }
    f.render_widget(Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }), inner);
}

fn draw_log(f: &mut Frame, app: &App, area: Rect) {
    let block = panel("ACTIVITÉ", false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let log = app.st.log.lock();
    let n = inner.height as usize;
    let lines: Vec<Line> = log
        .iter()
        .rev()
        .take(n)
        .rev()
        .map(|(t, lvl, m)| {
            let (sym, c) = match lvl {
                Lvl::Ok => ("▲", OK),
                Lvl::Warn => ("!", BAD),
                Lvl::Write => ("✎", AMBER),
                Lvl::Info => ("·", TEAL),
            };
            let age = t.elapsed().as_secs();
            let age = if age < 60 { format!("{age:>3}s") } else { format!("{:>3}m", age / 60) };
            Line::from(vec![Span::styled(format!(" {age} "), st(DIM)), Span::styled(format!("{sym} "), bold(c)), Span::styled(m.clone(), st(TEXT))])
        })
        .collect();
    if lines.is_empty() {
        f.render_widget(Paragraph::new(Span::styled(" en attente d'un client…", st(DIM))), inner);
    } else {
        f.render_widget(Paragraph::new(lines), inner);
    }
}

fn draw_side(f: &mut Frame, app: &App, area: Rect) {
    let rows = Layout::vertical([Constraint::Length(6), Constraint::Min(3)]).split(area);
    let b = panel("MACHINE", false);
    let inner = b.inner(rows[0]);
    f.render_widget(b, rows[0]);
    let i = &app.info;
    let w = inner.width.saturating_sub(1);
    let mem = if i.mem_total > 0 { i.mem_used as f64 / i.mem_total as f64 } else { 0.0 };
    let disk = if i.disk_total > 0 { 1.0 - i.disk_free as f64 / i.disk_total as f64 } else { 0.0 };
    let lines = vec![
        meter(" CPU", i.cpu as f64 / 100.0, format!("{:>3.0}% ·{}c", i.cpu, i.cores), w),
        meter(" RAM", mem, format!("{}/{}", human_bytes(i.mem_used), human_bytes(i.mem_total)), w),
        meter(" DISK", disk, format!("{} libres", human_bytes(i.disk_free)), w),
        Line::from(vec![
            Span::styled(" clients ", st(DIM)),
            Span::styled(app.st.active_clients().to_string(), bold(TEAL)),
            Span::styled("   terminaux ", st(DIM)),
            Span::styled(app.st.sessions.load(Relaxed).to_string(), bold(TEAL)),
            Span::styled("   requêtes ", st(DIM)),
            Span::styled(app.st.requests.load(Relaxed).to_string(), bold(TEAL)),
        ]),
    ];
    f.render_widget(Paragraph::new(lines), inner);

    let b = panel("TRAFIC", false);
    let inner = b.inner(rows[1]);
    f.render_widget(b, rows[1]);
    let half = Layout::vertical([Constraint::Length(1), Constraint::Min(1), Constraint::Length(1), Constraint::Min(1)]).split(inner);
    let take = |h: &VecDeque<u64>| -> Vec<u64> { h.iter().rev().take(inner.width as usize).rev().copied().collect() };
    let (rx, tx) = (take(&app.rx_hist), take(&app.tx_hist));
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" ↓ reçu ", st(DIM)),
            Span::styled(rate(*rx.last().unwrap_or(&0)), bold(TEAL)),
            Span::styled(format!("   total {}", human_bytes(app.st.bytes_in.load(Relaxed))), st(DIM)),
        ])),
        half[0],
    );
    f.render_widget(Sparkline::default().data(&rx).style(st(TEAL)), half[1]);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" ↑ envoyé ", st(DIM)),
            Span::styled(rate(*tx.last().unwrap_or(&0)), bold(AMBER)),
            Span::styled(format!("   total {}", human_bytes(app.st.bytes_out.load(Relaxed))), st(DIM)),
        ])),
        half[2],
    );
    f.render_widget(Sparkline::default().data(&tx).style(st(AMBER)), half[3]);
}
