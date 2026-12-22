//! Black and white look shared by every screen. Only the 16 basic colours and characters found in
//! Consolas / Lucida Console, so it looks the same in the old console of Windows 7 and 10.

pub mod panel;
pub mod screen;
pub mod shell;
pub mod term;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    symbols::border,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
};

pub const BG: Color = Color::Black;
pub const FG: Color = Color::White;
pub const MID: Color = Color::Gray;
pub const DIM: Color = Color::DarkGray;

pub fn st(fg: Color) -> Style {
    Style::new().fg(fg).bg(BG)
}
pub fn bold() -> Style {
    st(FG).add_modifier(Modifier::BOLD)
}
/// Selection: plain inversion with explicit colours (the "reversed" attribute is ignored by Windows 7).
pub fn sel() -> Style {
    Style::new().fg(BG).bg(FG)
}

pub fn text(f: &mut Frame, r: Rect, l: impl Into<Line<'static>>) {
    if r.height > 0 && r.width > 0 && r.y < f.area().bottom() {
        f.render_widget(Paragraph::new(l.into()).style(st(MID)), Rect { height: 1, ..r });
    }
}

pub fn frame(title: &str, strong: bool) -> Block<'static> {
    Block::new()
        .borders(Borders::ALL)
        .border_set(border::PLAIN)
        .border_style(st(if strong { FG } else { DIM }))
        .style(st(MID))
        .title(Span::styled(format!(" {title} "), if strong { bold() } else { st(MID) }))
}

/// Centered window on top of everything.
pub fn window(f: &mut Frame, w: u16, h: u16, title: &str) -> Rect {
    let a = f.area();
    let (w, h) = (w.min(a.width), h.min(a.height));
    let r = Rect { x: (a.width - w) / 2, y: (a.height - h) / 2, width: w, height: h };
    f.render_widget(Clear, r);
    let b = frame(title, true);
    let i = b.inner(r);
    f.render_widget(b, r);
    Rect { x: i.x + 1, width: i.width.saturating_sub(2), ..i }
}

pub fn cut(s: &str, w: usize) -> String {
    if s.chars().count() <= w { s.to_string() } else { s.chars().take(w.saturating_sub(1)).chain(['…']).collect() }
}
/// Keep the end of a long path.
pub fn cut_left(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n <= w { s.to_string() } else { ['…'].into_iter().chain(s.chars().skip(n + 1 - w.max(1))).collect() }
}

/// Split a sentence on several lines.
pub fn wrap(s: &str, w: usize) -> Vec<String> {
    let mut v = vec![String::new()];
    for word in s.split_whitespace() {
        let l = v.last_mut().unwrap();
        if !l.is_empty() && l.chars().count() + 1 + word.chars().count() > w {
            v.push(word.into());
        } else {
            if !l.is_empty() {
                l.push(' ');
            }
            l.push_str(word);
        }
    }
    v
}

/// Bottom bar: "touche action".
pub fn keys(f: &mut Frame, r: Rect, k: &[(&str, &str)]) {
    let mut v = vec![];
    for (a, b) in k {
        v.push(Span::styled(format!(" {a} "), sel()));
        v.push(Span::styled(format!(" {b}  "), st(MID)));
    }
    text(f, r, Line::from(v));
}

#[derive(Default, Clone)]
pub struct Input {
    pub value: String,
    cur: usize,
}
impl Input {
    pub fn new(v: &str) -> Self {
        Input { value: v.into(), cur: v.chars().count() }
    }
    fn at(&self, i: usize) -> usize {
        self.value.char_indices().nth(i).map(|x| x.0).unwrap_or(self.value.len())
    }
    pub fn insert(&mut self, s: &str) {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        let i = self.at(self.cur);
        self.value.insert_str(i, &s);
        self.cur += s.chars().count();
    }
    pub fn key(&mut self, k: KeyEvent) {
        let n = self.value.chars().count();
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL) && !k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            KeyCode::Char('v') if ctrl => {
                if let Some(c) = paste() {
                    self.insert(c.trim());
                }
            }
            KeyCode::Char('u') if ctrl => *self = Input::default(),
            KeyCode::Char(c) if !ctrl => self.insert(&c.to_string()),
            KeyCode::Backspace if self.cur > 0 => {
                self.cur -= 1;
                let i = self.at(self.cur);
                self.value.remove(i);
            }
            KeyCode::Delete if self.cur < n => {
                let i = self.at(self.cur);
                self.value.remove(i);
            }
            KeyCode::Left => self.cur = self.cur.saturating_sub(1),
            KeyCode::Right => self.cur = (self.cur + 1).min(n),
            KeyCode::Home => self.cur = 0,
            KeyCode::End => self.cur = n,
            _ => {}
        }
    }
    pub fn draw(&self, f: &mut Frame, r: Rect) {
        let w = r.width.saturating_sub(1).max(1) as usize;
        let start = self.cur.saturating_sub(w);
        let s: String = self.value.chars().skip(start).take(w).collect();
        f.render_widget(Paragraph::new(format!("{s:<w$} ")).style(sel()), Rect { height: 1, ..r });
        f.set_cursor_position((r.x + (self.cur - start) as u16, r.y));
    }
}

#[cfg(windows)]
pub fn copy(s: &str) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::{DataExchange::*, Memory::*};
    let w: Vec<u16> = s.replace("\r\n", "\n").replace('\n', "\r\n").encode_utf16().chain([0]).collect();
    // Another program may hold the clipboard for an instant: try for half a second.
    for _ in 0..20 {
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                EmptyClipboard();
                let h = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
                let p = if h.is_null() { std::ptr::null_mut() } else { GlobalLock(h) as *mut u16 };
                let mut ok = false;
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                    GlobalUnlock(h);
                    ok = !SetClipboardData(13, h).is_null(); // CF_UNICODETEXT; Windows owns `h` from here
                }
                if !ok && !h.is_null() {
                    GlobalFree(h);
                }
                CloseClipboard();
                return ok;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}
#[cfg(not(windows))]
pub fn copy(s: &str) -> bool {
    let (cmd, args): (&str, &[&str]) = if cfg!(target_os = "macos") { ("pbcopy", &[]) } else { ("xclip", &["-selection", "clipboard"]) };
    let mut c = std::process::Command::new(cmd);
    c.args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    c.spawn().and_then(|mut p| {
        std::io::Write::write_all(&mut p.stdin.take().unwrap(), s.as_bytes())?;
        p.wait()
    })
    .is_ok_and(|s| s.success())
}

#[cfg(windows)]
pub fn paste() -> Option<String> {
    use windows_sys::Win32::System::{DataExchange::*, Memory::*};
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let h = GetClipboardData(13); // CF_UNICODETEXT
        let mut out = None;
        if !h.is_null() {
            let p = GlobalLock(h) as *const u16;
            if !p.is_null() {
                let max = GlobalSize(h) / 2;
                let n = (0..max).find(|i| *p.add(*i) == 0).unwrap_or(max);
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        out
    }
}
#[cfg(not(windows))]
pub fn paste() -> Option<String> {
    None
}

pub struct Tui {
    pub t: ratatui::Terminal<screen::Screen>,
    size: ratatui::layout::Size,
}
impl Tui {
    pub fn enter() -> anyhow::Result<Self> {
        // Leave the console usable, and a trace in the log, if something unexpected happens.
        std::panic::set_hook(Box::new(|i| {
            screen::Screen::close();
            crate::common::log("client", "WARN", &format!("arrêt inattendu : {i}"));
            eprintln!("PC-Link s'est arrêté : {i}");
        }));
        let t = ratatui::Terminal::new(screen::Screen::open()?)?;
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
        let size = t.size()?;
        Ok(Tui { t, size })
    }
    /// New size, once, when the window changed. (Resize events are off by one or missing on Windows.)
    pub fn resized(&mut self) -> Option<ratatui::layout::Size> {
        let s = self.t.size().ok()?;
        (s != self.size).then(|| {
            self.size = s;
            s
        })
    }
}
impl Drop for Tui {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
        screen::Screen::close();
    }
}

#[cfg(all(test, windows))]
mod tests {
    /// Uses the real clipboard and puts the previous text back.
    #[test]
    fn clipboard_roundtrip() {
        let before = super::paste();
        assert!(super::copy("pcl2_é漢\nx"));
        assert_eq!(super::paste().as_deref(), Some("pcl2_é漢\r\nx"));
        super::copy(&before.unwrap_or_default());
    }
}
