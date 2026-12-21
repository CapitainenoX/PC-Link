//! Shared look: palette, animated logo, small widgets, terminal lifecycle.

pub mod client_ui;
pub mod server_ui;
pub mod term;

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders},
};
use std::time::Instant;

// Warm amber + teal on graphite. Contrast checked against BG (all text ≥ 4.5:1 except DIM labels ≥ 3:1).
pub const BG: Color = Color::Rgb(12, 14, 17);
pub const PANEL: Color = Color::Rgb(18, 21, 26);
pub const LINE: Color = Color::Rgb(44, 51, 60);
pub const TEXT: Color = Color::Rgb(222, 227, 232);
pub const DIM: Color = Color::Rgb(122, 133, 145);
pub const AMBER: Color = Color::Rgb(255, 181, 46);
pub const TEAL: Color = Color::Rgb(56, 214, 190);
pub const OK: Color = Color::Rgb(94, 224, 138);
pub const BAD: Color = Color::Rgb(255, 120, 112);
pub const CREAM: Color = Color::Rgb(255, 236, 196);

pub fn st(fg: Color) -> Style {
    Style::default().fg(fg)
}
pub fn bold(fg: Color) -> Style {
    Style::default().fg(fg).add_modifier(Modifier::BOLD)
}

/// Rounded panel with a small title chip.
pub fn panel<'a>(title: &'a str, focus: bool) -> Block<'a> {
    let c = if focus { AMBER } else { LINE };
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(st(c))
        .style(Style::default().bg(PANEL))
        .title(Line::from(vec![Span::styled(" ", st(c)), Span::styled(title, bold(if focus { AMBER } else { DIM })), Span::raw(" ")]))
}

pub fn fill(buf: &mut Buffer, area: Rect, bg: Color) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buf[(x, y)].reset();
            buf[(x, y)].set_bg(bg);
        }
    }
}

const LOGO: [&str; 3] = ["▛▀▖▞▀▖  ▌  ▜▘▙ ▌▌▗▘", "▙▄▘▌    ▌  ▐ ▌▚▌▙▘ ", "▌  ▝▀▘  ▙▄▖▟▖▌ ▌▌▝▖"];
pub const LOGO_W: u16 = 19;

/// Logo with a light sweep moving across it.
pub fn logo(buf: &mut Buffer, x: u16, y: u16, t0: Instant) {
    let phase = (t0.elapsed().as_millis() / 45) as i32 % 70 - 15;
    for (r, row) in LOGO.iter().enumerate() {
        for (c, ch) in row.chars().enumerate() {
            let d = (c as i32 + r as i32 - phase).abs();
            let col = if d <= 1 { CREAM } else if d <= 3 { Color::Rgb(255, 205, 120) } else { AMBER };
            if x + (c as u16) < buf.area.right() && y + (r as u16) < buf.area.bottom() {
                buf[(x + c as u16, y + r as u16)].set_char(ch).set_fg(col);
            }
        }
    }
}

/// One-line brand mark for compact layouts.
pub fn mark(t0: Instant) -> Vec<Span<'static>> {
    let on = (t0.elapsed().as_millis() / 600) % 2 == 0;
    vec![Span::styled(if on { " ◆ " } else { " ◇ " }, bold(AMBER)), Span::styled("PC-LINK ", bold(TEXT))]
}

pub fn spinner(t0: Instant) -> &'static str {
    const F: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    F[(t0.elapsed().as_millis() / 80) as usize % F.len()]
}

/// Horizontal meter: label, bar, value. Color shifts with load.
pub fn meter(label: &str, ratio: f64, value: String, width: u16) -> Line<'static> {
    let ratio = ratio.clamp(0.0, 1.0);
    let label_w = 5usize;
    let val_w = value.chars().count() + 1;
    let bar_w = (width as usize).saturating_sub(label_w + val_w + 1).max(4);
    let filled = (ratio * bar_w as f64).round() as usize;
    let col = if ratio > 0.85 { BAD } else if ratio > 0.6 { AMBER } else { TEAL };
    Line::from(vec![
        Span::styled(format!("{label:<label_w$}"), st(DIM)),
        Span::styled("━".repeat(filled), st(col)),
        Span::styled("━".repeat(bar_w - filled), st(LINE)),
        Span::styled(format!(" {value}"), st(TEXT)),
    ])
}

pub fn rate(bps: u64) -> String {
    format!("{}/s", crate::common::human_bytes(bps))
}

/// Copy text to the system clipboard (best effort).
pub fn copy(text: &str) -> bool {
    use std::io::Write;
    let cands: &[&[&str]] = if cfg!(windows) {
        &[&["clip.exe"]]
    } else if cfg!(target_os = "macos") {
        &[&["pbcopy"]]
    } else {
        &[&["wl-copy"], &["xclip", "-selection", "clipboard"], &["xsel", "-b"]]
    };
    for c in cands {
        if let Ok(mut ch) = std::process::Command::new(c[0]).args(&c[1..]).stdin(std::process::Stdio::piped()).spawn() {
            if let Some(mut i) = ch.stdin.take() {
                let _ = i.write_all(text.as_bytes());
            }
            if ch.wait().map(|s| s.success()).unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

/// Enter full-screen mode (alt screen, raw, mouse, bracketed paste); restored on drop/panic.
pub struct Tui {
    pub term: ratatui::DefaultTerminal,
}
impl Tui {
    pub fn enter() -> Self {
        let term = ratatui::init();
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste, crossterm::event::EnableMouseCapture);
        Tui { term }
    }
}
impl Drop for Tui {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste, crossterm::event::DisableMouseCapture);
        ratatui::restore();
    }
}
