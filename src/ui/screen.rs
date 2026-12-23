//! Where the interface is drawn. Modern consoles take escape codes; the console of Windows 7, 8 and
//! early 10 does not, so there we fill its cells directly (which is also much faster on it).

use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use std::io::{self, Stdout, Write};

/// Console without escape code support. `PCLINK_CONSOLE=old` forces it, to test on a recent Windows.
pub fn legacy() -> bool {
    static L: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    #[cfg(windows)]
    return *L.get_or_init(|| std::env::var("PCLINK_CONSOLE").is_ok_and(|v| v == "old") || !crossterm::ansi_support::supports_ansi());
    #[cfg(not(windows))]
    *L.get_or_init(|| false)
}

pub enum Screen {
    Ansi(CrosstermBackend<Stdout>),
    #[cfg(windows)]
    Old(old::Console),
}

impl Screen {
    pub fn open() -> io::Result<Screen> {
        crossterm::terminal::enable_raw_mode()?;
        #[cfg(windows)]
        if legacy() {
            return Ok(Screen::Old(old::Console::open()?));
        }
        crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen, crossterm::terminal::SetTitle("PC-Link"))?;
        let _ = crossterm::execute!(io::stdout(), crossterm::event::EnableBracketedPaste);
        Ok(Screen::Ansi(CrosstermBackend::new(io::stdout())))
    }

    pub fn close() {
        if !legacy() {
            let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableBracketedPaste, crossterm::terminal::LeaveAlternateScreen, crossterm::cursor::Show);
        }
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

macro_rules! each {
    ($s:expr, $b:ident => $e:expr) => {
        match $s {
            Screen::Ansi($b) => $e,
            #[cfg(windows)]
            Screen::Old($b) => $e,
        }
    };
}

impl Backend for Screen {
    type Error = io::Error;
    fn draw<'a, I: Iterator<Item = (u16, u16, &'a Cell)>>(&mut self, c: I) -> io::Result<()> {
        each!(self, b => b.draw(c))
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        each!(self, b => b.hide_cursor())
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        each!(self, b => b.show_cursor())
    }
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        each!(self, b => b.get_cursor_position())
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, p: P) -> io::Result<()> {
        each!(self, b => b.set_cursor_position(p))
    }
    fn clear(&mut self) -> io::Result<()> {
        each!(self, b => b.clear())
    }
    fn clear_region(&mut self, t: ClearType) -> io::Result<()> {
        each!(self, b => b.clear_region(t))
    }
    fn size(&self) -> io::Result<Size> {
        each!(self, b => b.size())
    }
    fn window_size(&mut self) -> io::Result<WindowSize> {
        each!(self, b => b.window_size())
    }
    fn flush(&mut self) -> io::Result<()> {
        each!(self, b => Write::flush(b))
    }
}

#[cfg(windows)]
mod old {
    use super::*;
    use ratatui::style::Color;
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Storage::FileSystem::*;
    use windows_sys::Win32::System::Console::*;

    /// A console screen of our own: the user's text is untouched underneath and comes back on exit.
    /// Except in a terminal of PC-Link: a second screen freezes the hidden console of Windows 7 for good
    /// (it stops answering as soon as winpty reads it). There we draw over the text and put it back.
    pub struct Console {
        h: HANDLE,
        user: HANDLE,
        cells: Vec<CHAR_INFO>,
        w: u16,
        rows: u16,
        /// First and last changed row.
        dirty: Option<(u16, u16)>,
        /// Drawn over the user's screen: what was there, and where.
        under: Option<Under>,
        /// Top left corner of the window in the screen.
        at: (i16, i16),
    }
    unsafe impl Send for Console {}

    struct Under {
        cells: Vec<CHAR_INFO>,
        w: u16,
        rows: u16,
        at: (i16, i16),
        cursor: COORD,
        look: CONSOLE_CURSOR_INFO,
    }

    fn ok(r: i32) -> io::Result<()> {
        if r == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn attr(c: &Cell) -> u16 {
        // ratatui's basic colours are in terminal order (RGB bits), Windows wants BGR.
        let n = |c: Color, default: u16| -> u16 {
            let t = match c {
                Color::Black => 0,
                Color::Red => 1,
                Color::Green => 2,
                Color::Yellow => 3,
                Color::Blue => 4,
                Color::Magenta => 5,
                Color::Cyan => 6,
                Color::Gray => 7,
                Color::DarkGray => 8,
                Color::LightRed => 9,
                Color::LightGreen => 10,
                Color::LightYellow => 11,
                Color::LightBlue => 12,
                Color::LightMagenta => 13,
                Color::LightCyan => 14,
                Color::White => 15,
                _ => return default,
            };
            (t & 8) | (t & 1) << 2 | (t & 2) | (t & 4) >> 2
        };
        n(c.fg, 7) | n(c.bg, 0) << 4
    }

    fn blank() -> CHAR_INFO {
        CHAR_INFO { Char: CHAR_INFO_0 { UnicodeChar: 32 }, Attributes: 7 }
    }

    impl Console {
        pub fn open() -> io::Result<Console> {
            unsafe {
                let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
                let user = CreateFileW(name.as_ptr(), GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut());
                if user == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                let title: Vec<u16> = "PC-Link\0".encode_utf16().collect();
                if std::env::var_os("PCLINK").is_some() {
                    SetConsoleTitleW(title.as_ptr());
                    let mut c = Console { h: user, user, cells: vec![], w: 0, rows: 0, dirty: None, under: None, at: (0, 0) };
                    c.fit()?;
                    c.under = Some(c.look_under()?);
                    return Ok(c);
                }
                let h = CreateConsoleScreenBuffer(GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), CONSOLE_TEXTMODE_BUFFER, std::ptr::null());
                if h == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                SetConsoleTitleW(title.as_ptr());
                let mut c = Console { h, user, cells: vec![], w: 0, rows: 0, dirty: None, under: None, at: (0, 0) };
                ok(SetConsoleActiveScreenBuffer(h))?;
                // The classic window is 80x25: grow it when the screen has room (best effort).
                let max = GetLargestConsoleWindowSize(h);
                let now = c.size()?;
                let want = COORD { X: (now.width as i16).max(110.min(max.X - 2)).max(20), Y: (now.height as i16).max(32.min(max.Y - 2)).max(10) };
                SetConsoleScreenBufferSize(h, want);
                SetConsoleWindowInfo(h, 1, &SMALL_RECT { Left: 0, Top: 0, Right: want.X - 1, Bottom: want.Y - 1 });
                c.fit()?;
                Ok(c)
            }
        }

        fn info(&self) -> io::Result<CONSOLE_SCREEN_BUFFER_INFO> {
            unsafe {
                let mut i = std::mem::zeroed();
                ok(GetConsoleScreenBufferInfo(self.h, &mut i))?;
                Ok(i)
            }
        }

        fn look_under(&self) -> io::Result<Under> {
            unsafe {
                let mut look = std::mem::zeroed();
                ok(GetConsoleCursorInfo(self.h, &mut look))?;
                let mut u = Under { cells: vec![blank(); self.w as usize * self.rows as usize], w: self.w, rows: self.rows, at: self.at, cursor: self.info()?.dwCursorPosition, look };
                self.blocks(0, self.rows.saturating_sub(1), |from, size, r| ReadConsoleOutputW(self.h, u.cells[from..].as_mut_ptr(), size, COORD { X: 0, Y: 0 }, r))?;
                Ok(u)
            }
        }

        /// Rows `a` to `z` in pieces of at most 40: Windows 7 refuses more than 64 KB per call.
        fn blocks(&self, a: u16, z: u16, mut f: impl FnMut(usize, COORD, &mut SMALL_RECT) -> i32) -> io::Result<()> {
            let mut y = a;
            while y <= z {
                let n = (z - y + 1).min(40);
                let top = self.at.1 + y as i16;
                let mut r = SMALL_RECT { Left: self.at.0, Top: top, Right: self.at.0 + self.w as i16 - 1, Bottom: top + n as i16 - 1 };
                ok(f(y as usize * self.w as usize, COORD { X: self.w as i16, Y: n as i16 }, &mut r))?;
                y += n;
            }
            Ok(())
        }

        /// Follow the window's size.
        fn fit(&mut self) -> io::Result<()> {
            let s = self.size()?;
            if self.h == self.user {
                let i = self.info()?;
                self.at = (i.srWindow.Left, i.srWindow.Top);
            }
            if (s.width, s.height) != (self.w, self.rows) {
                (self.w, self.rows) = (s.width, s.height);
                self.cells = vec![blank(); self.w as usize * self.rows as usize];
                self.dirty = Some((0, self.rows.saturating_sub(1)));
            }
            Ok(())
        }
    }

    impl Drop for Console {
        fn drop(&mut self) {
            unsafe {
                if let Some(u) = self.under.take() {
                    // Another size meanwhile: the old text no longer fits, leave a clean window.
                    if (u.w, u.rows, u.at) == (self.w, self.rows, self.at) { self.cells = u.cells } else { self.cells.fill(blank()) }
                    self.dirty = Some((0, self.rows.saturating_sub(1)));
                    let _ = Write::flush(self);
                    let c = if u.at == self.at && u.rows == self.rows { u.cursor } else { COORD { X: self.at.0, Y: self.at.1 } };
                    SetConsoleCursorPosition(self.h, c);
                    SetConsoleCursorInfo(self.h, &u.look);
                    CloseHandle(self.user);
                    return;
                }
                SetConsoleActiveScreenBuffer(self.user);
                CloseHandle(self.h);
                CloseHandle(self.user);
            }
        }
    }

    impl Write for Console {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            let Some((mut a, mut z)) = self.dirty.take() else { return Ok(()) };
            // Something scrolled the window (wheel, cursor): bring it back over what we draw.
            let i = self.info()?;
            if self.h == self.user {
                // Their screen is long, and the window moved in it: follow, and draw everything there.
                if (i.srWindow.Left, i.srWindow.Top) != self.at {
                    self.at = (i.srWindow.Left, i.srWindow.Top);
                    (a, z) = (0, self.rows.saturating_sub(1));
                }
            } else if i.srWindow.Top != 0 || i.srWindow.Left != 0 {
                let r = SMALL_RECT { Left: 0, Top: 0, Right: i.srWindow.Right - i.srWindow.Left, Bottom: i.srWindow.Bottom - i.srWindow.Top };
                unsafe { SetConsoleWindowInfo(self.h, 1, &r) };
            }
            self.blocks(a, z, |from, size, r| unsafe { WriteConsoleOutputW(self.h, self.cells[from..].as_ptr(), size, COORD { X: 0, Y: 0 }, r) })
        }
    }

    impl Backend for Console {
        type Error = io::Error;
        fn draw<'a, I: Iterator<Item = (u16, u16, &'a Cell)>>(&mut self, content: I) -> io::Result<()> {
            for (x, y, c) in content {
                if x >= self.w || y >= self.rows {
                    continue;
                }
                // The default font of Windows 7's console lacks these.
                let u = match c.symbol() {
                    "□" => '·' as u16,
                    "…" => '.' as u16,
                    s => s.encode_utf16().next().unwrap_or(32),
                };
                self.cells[y as usize * self.w as usize + x as usize] = CHAR_INFO { Char: CHAR_INFO_0 { UnicodeChar: u.max(32) }, Attributes: attr(c) };
                self.dirty = Some(self.dirty.map_or((y, y), |(a, z)| (a.min(y), z.max(y))));
            }
            Ok(())
        }
        fn hide_cursor(&mut self) -> io::Result<()> {
            ok(unsafe { SetConsoleCursorInfo(self.h, &CONSOLE_CURSOR_INFO { dwSize: 20, bVisible: 0 }) })
        }
        fn show_cursor(&mut self) -> io::Result<()> {
            ok(unsafe { SetConsoleCursorInfo(self.h, &CONSOLE_CURSOR_INFO { dwSize: 20, bVisible: 1 }) })
        }
        fn get_cursor_position(&mut self) -> io::Result<Position> {
            let i = self.info()?;
            Ok(Position { x: (i.dwCursorPosition.X - self.at.0).max(0) as u16, y: (i.dwCursorPosition.Y - self.at.1).max(0) as u16 })
        }
        fn set_cursor_position<P: Into<Position>>(&mut self, p: P) -> io::Result<()> {
            let p = p.into();
            let (x, y) = (p.x.min(self.w.saturating_sub(1)), p.y.min(self.rows.saturating_sub(1)));
            ok(unsafe { SetConsoleCursorPosition(self.h, COORD { X: self.at.0 + x as i16, Y: self.at.1 + y as i16 }) })
        }
        fn clear(&mut self) -> io::Result<()> {
            self.fit()?;
            self.cells.fill(blank());
            self.dirty = Some((0, self.rows.saturating_sub(1)));
            Ok(())
        }
        fn clear_region(&mut self, _: ClearType) -> io::Result<()> {
            self.clear()
        }
        fn size(&self) -> io::Result<Size> {
            let i = self.info()?;
            Ok(Size { width: (i.srWindow.Right - i.srWindow.Left + 1).max(1) as u16, height: (i.srWindow.Bottom - i.srWindow.Top + 1).max(1) as u16 })
        }
        fn window_size(&mut self) -> io::Result<WindowSize> {
            Ok(WindowSize { columns_rows: self.size()?, pixels: Size { width: 0, height: 0 } })
        }
        fn flush(&mut self) -> io::Result<()> {
            Write::flush(self)
        }
    }
}
