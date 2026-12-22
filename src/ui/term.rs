//! Embedded terminal: renders a vt100 screen into the TUI and encodes keys as xterm bytes.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};

#[derive(Default)]
pub struct Cb {
    pub title: Option<String>,
}
impl vt100::Callbacks for Cb {
    fn set_window_title(&mut self, _: &mut vt100::Screen, t: &[u8]) {
        let s = String::from_utf8_lossy(t).trim().to_string();
        if !s.is_empty() {
            self.title = Some(s);
        }
    }
}

pub type Parser = vt100::Parser<Cb>;

pub fn new_parser(rows: u16, cols: u16) -> Parser {
    vt100::Parser::new_with_callbacks(nz(rows), nz(cols), 5000, Cb::default())
}

pub fn nz(v: u16) -> core::num::NonZeroU16 {
    core::num::NonZeroU16::new(v.max(1)).unwrap()
}

/// Console without VT support (Windows 7, 8, early 10): only the 16 basic colours can be shown.
fn legacy() -> bool {
    static L: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    #[cfg(windows)]
    return *L.get_or_init(|| !crossterm::ansi_support::supports_ansi());
    #[cfg(not(windows))]
    *L.get_or_init(|| false)
}

const BASE: [Color; 16] = [
    Color::Black, Color::Red, Color::Green, Color::Yellow, Color::Blue, Color::Magenta, Color::Cyan, Color::Gray,
    Color::DarkGray, Color::LightRed, Color::LightGreen, Color::LightYellow, Color::LightBlue, Color::LightMagenta, Color::LightCyan, Color::White,
];

fn to16(r: u8, g: u8, b: u8) -> Color {
    let max = r.max(g).max(b);
    if max - r.min(g).min(b) < 40 {
        return match max { 0..50 => Color::Black, 50..150 => Color::DarkGray, 150..225 => Color::Gray, _ => Color::White };
    }
    let on = |c: u8| (c as u16 * 2 > max as u16) as usize;
    BASE[on(r) | on(g) << 1 | on(b) << 2 | if max > 180 { 8 } else { 0 }]
}

fn color(c: vt100::Color, default: Color) -> Color {
    match c {
        vt100::Color::Default => default,
        vt100::Color::Idx(i @ 0..16) => BASE[i as usize],
        vt100::Color::Idx(i) if legacy() => match i {
            232.. => { let v = 8 + (i - 232) * 10; to16(v, v, v) }
            _ => { let i = i - 16; let l = |x: u8| if x == 0 { 0 } else { 55 + x * 40 }; to16(l(i / 36), l(i / 6 % 6), l(i % 6)) }
        },
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) if legacy() => to16(r, g, b),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Paint the screen; returns the cursor cell if it should be shown. A screen taller than `area`
/// (a window of the other PC) is shifted so its cursor line stays visible.
pub fn draw(screen: &vt100::Screen, area: Rect, buf: &mut Buffer, fg: Color, bg: Color) -> Option<(u16, u16)> {
    use ratatui::style::Modifier;
    let (r, c) = screen.cursor_position();
    let off = if screen.size().0.get() > area.height { (r + 1).saturating_sub(area.height) } else { 0 };
    for row in 0..area.height {
        for col in 0..area.width {
            let (x, y) = (area.x + col, area.y + row);
            let out = &mut buf[(x, y)];
            out.reset();
            let Some(cell) = screen.cell(row + off, col) else {
                out.set_bg(bg);
                continue;
            };
            if cell.is_wide_continuation() {
                out.set_diff_option(ratatui::buffer::CellDiffOption::Skip);
                continue;
            }
            let (mut f, mut b) = (color(cell.fgcolor(), fg), color(cell.bgcolor(), bg));
            if cell.inverse() {
                std::mem::swap(&mut f, &mut b);
            }
            let s = cell.contents();
            out.set_symbol(if s.is_empty() { " " } else { s }).set_fg(f).set_bg(b);
            let mut m = Modifier::empty();
            if cell.bold() {
                m |= Modifier::BOLD;
            }
            if cell.dim() {
                m |= Modifier::DIM;
            }
            if cell.italic() {
                m |= Modifier::ITALIC;
            }
            if cell.underline() {
                m |= Modifier::UNDERLINED;
            }
            out.modifier = m;
        }
    }
    let r = r - off;
    (!screen.hide_cursor() && screen.scrollback() == 0 && r < area.height && c < area.width).then(|| (area.x + c, area.y + r))
}

/// xterm encoding of a key press.
pub fn key_bytes(mut k: KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    // AltGr arrives as Ctrl+Alt on Windows: @ # { [ | \ on many European keyboards are plain characters.
    if matches!(k.code, KeyCode::Char(c) if !c.is_ascii_alphabetic()) && k.modifiers.contains(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        k.modifiers.remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
    }
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
    let modn = 1 + shift as u8 + 2 * alt as u8 + 4 * ctrl as u8; // xterm modifier param
    let csi_mod = |fin: char| -> Vec<u8> {
        if modn > 1 {
            format!("\x1b[1;{modn}{fin}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{fin}").into_bytes()
        } else {
            format!("\x1b[{fin}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> { if modn > 1 { format!("\x1b[{n};{modn}~").into_bytes() } else { format!("\x1b[{n}~").into_bytes() } };
    let mut v = match k.code {
        KeyCode::Char(c) => {
            if ctrl {
                let lc = c.to_ascii_lowercase();
                match lc {
                    'a'..='z' => vec![lc as u8 - b'a' + 1],
                    ' ' | '@' | '2' => vec![0],
                    '[' | '3' => vec![0x1b],
                    '\\' | '4' => vec![0x1c],
                    ']' | '5' => vec![0x1d],
                    '^' | '6' => vec![0x1e],
                    '_' | '-' | '7' => vec![0x1f],
                    '8' | '?' => vec![0x7f],
                    _ => c.to_string().into_bytes(),
                }
            } else {
                c.to_string().into_bytes()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![if ctrl { 0x08 } else { 0x7f }],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => csi_mod('A'),
        KeyCode::Down => csi_mod('B'),
        KeyCode::Right => csi_mod('C'),
        KeyCode::Left => csi_mod('D'),
        KeyCode::Home => csi_mod('H'),
        KeyCode::End => csi_mod('F'),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::F(n) => match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            5 => tilde(15),
            6 => tilde(17),
            7 => tilde(18),
            8 => tilde(19),
            9 => tilde(20),
            10 => tilde(21),
            11 => tilde(23),
            12 => tilde(24),
            _ => return None,
        },
        _ => return None,
    };
    if alt && matches!(k.code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Enter) {
        v.insert(0, 0x1b);
    }
    Some(v)
}

/// Answer a cursor-position request (ESC[6n) the way a real terminal would.
pub fn dsr_reply(out: &[u8], screen: &vt100::Screen) -> Option<Vec<u8>> {
    out.windows(4).any(|w| w == b"\x1b[6n").then(|| {
        let (r, c) = screen.cursor_position();
        format!("\x1b[{};{}R", r + 1, c + 1).into_bytes()
    })
}

/// Pasted text, wrapped when the remote app asked for bracketed paste.
pub fn paste_bytes(s: &str, bracketed: bool) -> Vec<u8> {
    let s = s.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed { format!("\x1b[200~{s}\x1b[201~").into_bytes() } else { s.into_bytes() }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys() {
        let k = |c, m| KeyEvent::new(c, m);
        assert_eq!(key_bytes(k(KeyCode::Char('c'), KeyModifiers::CONTROL), false).unwrap(), vec![3]);
        assert_eq!(key_bytes(k(KeyCode::Up, KeyModifiers::NONE), false).unwrap(), b"\x1b[A");
        assert_eq!(key_bytes(k(KeyCode::Up, KeyModifiers::NONE), true).unwrap(), b"\x1bOA");
        assert_eq!(key_bytes(k(KeyCode::Right, KeyModifiers::CONTROL), false).unwrap(), b"\x1b[1;5C");
        assert_eq!(key_bytes(k(KeyCode::Char('@'), KeyModifiers::CONTROL | KeyModifiers::ALT), false).unwrap(), b"@");
        assert_eq!(key_bytes(k(KeyCode::Char('x'), KeyModifiers::ALT), false).unwrap(), b"\x1bx");
    }
}
