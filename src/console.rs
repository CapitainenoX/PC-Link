//! Terminals that were already open on the PC (a Minecraft server started by double-click, a CMD
//! window…): list them, show them live and type into them, even though PC-Link did not open them.
//!
//! Windows lets a process attach to another one's console. That is exclusive per process, so a tiny
//! helper (`pclink watch-console PID`) does it: screen → VT text on stdout, VT keys on stdin → key events.

/// Session ids above this are "console of process (id - BASE)".
pub const BASE: u64 = 1_000_000_000;

#[cfg(not(windows))]
pub fn list(_: &[std::path::PathBuf]) -> Vec<(u32, String)> {
    vec![]
}
#[cfg(not(windows))]
pub fn open(_: u32) -> anyhow::Result<(crate::pty::Raw, u16, u16)> {
    anyhow::bail!("Windows seulement")
}
#[cfg(not(windows))]
pub fn watch(_: u32) -> anyhow::Result<()> {
    anyhow::bail!("Windows seulement")
}

#[cfg(windows)]
pub use win::{list, open, watch};

#[cfg(windows)]
mod win {
    use crate::pty::{Ctl, Raw};
    use anyhow::{Context, Result, bail};
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::process::{Child, Command, Stdio};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Storage::FileSystem::*;
    use windows_sys::Win32::System::Console::*;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    fn text(b: &[u16]) -> String {
        String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())])
    }

    /// pid → (parent, exe name)
    fn processes() -> HashMap<u32, (u32, String)> {
        let mut m = HashMap::new();
        unsafe {
            let h = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if h == INVALID_HANDLE_VALUE {
                return m;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(h, &mut e) != 0;
            while ok {
                m.insert(e.th32ProcessID, (e.th32ParentProcessID, text(&e.szExeFile).to_lowercase()));
                ok = Process32NextW(h, &mut e) != 0;
            }
            CloseHandle(h);
        }
        m
    }

    unsafe extern "system" fn each(w: HWND, out: LPARAM) -> i32 {
        unsafe {
            let mut c = [0u16; 64];
            GetClassNameW(w, c.as_mut_ptr(), 64);
            let class = text(&c);
            // Visible console windows; tabs of Windows Terminal / VS Code own a hidden pseudo window.
            if (class == "ConsoleWindowClass" && IsWindowVisible(w) != 0) || class == "PseudoConsoleWindow" {
                let mut pid = 0;
                GetWindowThreadProcessId(w, &mut pid);
                let mut t = [0u16; 256];
                GetWindowTextW(w, t.as_mut_ptr(), 256);
                (*(out as *mut Vec<(u32, String)>)).push((pid, text(&t)));
            }
        }
        1
    }

    /// Folder a process works in (read from its own memory; None when Windows forbids it).
    fn folder(pid: u32) -> Option<String> {
        use windows_sys::Wdk::System::Threading::*;
        use windows_sys::Win32::System::{Diagnostics::Debug::ReadProcessMemory, Threading::*};
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
            if h.is_null() {
                return None;
            }
            let read = |at: usize, to: *mut u8, n: usize| ReadProcessMemory(h, at as _, to as _, n, std::ptr::null_mut()) != 0;
            let r = (|| {
                let mut i: PROCESS_BASIC_INFORMATION = std::mem::zeroed();
                if NtQueryInformationProcess(h, ProcessBasicInformation, &mut i as *mut _ as _, std::mem::size_of_val(&i) as u32, std::ptr::null_mut()) != 0 {
                    return None;
                }
                // 64-bit PEB → ProcessParameters (+0x20) → CurrentDirectory (+0x38: length, +0x40: text).
                let (mut params, mut len, mut at) = (0usize, 0u16, 0usize);
                if !read(i.PebBaseAddress as usize + 0x20, &mut params as *mut _ as _, 8) || !read(params + 0x38, &mut len as *mut _ as _, 2) || !read(params + 0x40, &mut at as *mut _ as _, 8) {
                    return None;
                }
                let mut b = vec![0u16; len as usize / 2];
                read(at, b.as_mut_ptr() as _, len as usize).then(|| String::from_utf16_lossy(&b))
            })();
            CloseHandle(h);
            r
        }
    }

    fn inside(folder: &str, roots: &[std::path::PathBuf]) -> bool {
        let norm = |s: &str| format!("{}\\", s.trim_end_matches('\\').to_lowercase());
        roots.iter().any(|r| norm(folder).starts_with(&norm(&r.to_string_lossy())))
    }

    /// Consoles open on this PC that PC-Link did not create: (process, title).
    /// With shared folders, only those where a program runs inside one of them.
    pub fn list(roots: &[std::path::PathBuf]) -> Vec<(u32, String)> {
        let mut w: Vec<(u32, String)> = vec![];
        unsafe {
            EnumWindows(Some(each), &mut w as *mut _ as LPARAM);
            // Pseudo windows live outside the desktop's normal list on some versions.
            let mut h = std::ptr::null_mut();
            let c: Vec<u16> = "PseudoConsoleWindow\0".encode_utf16().collect();
            loop {
                h = FindWindowExW(HWND_MESSAGE, h, c.as_ptr(), std::ptr::null());
                if h.is_null() {
                    break;
                }
                each(h, &mut w as *mut _ as LPARAM);
            }
        }
        let ps = processes();
        // Windows Terminal starts its shells itself: they count even without a pseudo window.
        for (pid, (parent, exe)) in &ps {
            if ps.get(parent).is_some_and(|p| p.1 == "windowsterminal.exe") && exe != "openconsole.exe" && exe != "conhost.exe" {
                w.push((*pid, String::new()));
            }
        }
        let me = std::process::id();
        let ours = |mut pid: u32| {
            for _ in 0..16 {
                match ps.get(&pid) {
                    Some((p, exe)) => {
                        if pid == me || exe.starts_with("winpty-agent") || exe.starts_with("pclink") {
                            return true;
                        }
                        pid = *p;
                    }
                    None => return false,
                }
            }
            false
        };
        let mut out: Vec<(u32, String)> = vec![];
        for (pid, t) in w {
            let Some((_, exe)) = ps.get(&pid) else { continue };
            if ours(pid) || out.iter().any(|o| o.0 == pid) {
                continue;
            }
            if !roots.is_empty() {
                // The shell itself, or anything it started (java launched from the shared folder).
                let family = |mut p: u32| (0..16).any(|_| if p == pid { true } else { p = ps.get(&p).map_or(0, |x| x.0); false });
                if !ps.keys().filter(|p| family(**p)).any(|p| folder(*p).is_some_and(|f| inside(&f, roots))) {
                    continue;
                }
            }
            let name = exe.trim_end_matches(".exe");
            // "C:\Windows\System32\cmd.exe" says nothing: show the program instead.
            let t = t.trim().to_string();
            let t = if t.is_empty() || t.to_lowercase().ends_with(".exe") { name.to_string() } else { t };
            out.push((pid, t));
        }
        out.sort();
        out
    }

    struct Helper(Child);
    impl Ctl for Helper {
        fn resize(&mut self, _: u16, _: u16) {} // the window belongs to someone else
        fn alive(&mut self) -> bool {
            matches!(self.0.try_wait(), Ok(None))
        }
        /// Stops looking; the program itself keeps running.
        fn kill(&mut self) {
            let _ = self.0.kill();
        }
    }
    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.0.kill();
        }
    }

    pub fn open(pid: u32) -> Result<(Raw, u16, u16)> {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new(std::env::current_exe()?);
        c.args(["watch-console", &pid.to_string()]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        c.creation_flags(0x0000_0008); // detached: it must start without a console of its own
        let mut c = c.spawn()?;
        let mut out = c.stdout.take().unwrap();
        let mut b = [0u8; 5];
        out.read_exact(&mut b).context("cette console est protégée (lancée en administrateur ?) ou vient de se fermer")?;
        if b[0] != b'S' {
            bail!("console illisible");
        }
        let (cols, rows) = (u16::from_le_bytes([b[1], b[2]]), u16::from_le_bytes([b[3], b[4]]));
        let writer = Box::new(c.stdin.take().unwrap());
        Ok((Raw { reader: Box::new(out), writer, ctl: Box::new(Helper(c)), asks_cursor: false }, cols, rows))
    }

    // -------------------------------------------------------------- helper process

    fn con(name: &str) -> Result<HANDLE> {
        let n: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let h = unsafe { CreateFileW(n.as_ptr(), GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
        if h == INVALID_HANDLE_VALUE {
            bail!("{name} : {}", std::io::Error::last_os_error());
        }
        Ok(h)
    }

    fn screen(h: HANDLE) -> Option<CONSOLE_SCREEN_BUFFER_INFO> {
        unsafe {
            let mut i = std::mem::zeroed();
            (GetConsoleScreenBufferInfo(h, &mut i) != 0).then_some(i)
        }
    }

    /// Rows `top..top+n` of the buffer. Read in slices: old consoles refuse more than 64 KB at once.
    fn cells(h: HANDLE, top: i16, n: i16, w: i16) -> Vec<CHAR_INFO> {
        let mut out = vec![];
        let mut y = top;
        while y < top + n {
            let k = (top + n - y).min(20);
            let mut b = vec![unsafe { std::mem::zeroed::<CHAR_INFO>() }; w as usize * k as usize];
            let mut r = SMALL_RECT { Left: 0, Top: y, Right: w - 1, Bottom: y + k - 1 };
            if unsafe { ReadConsoleOutputW(h, b.as_mut_ptr(), COORD { X: w, Y: k }, COORD { X: 0, Y: 0 }, &mut r) } == 0 {
                return vec![];
            }
            out.extend(b);
            y += k;
        }
        out
    }

    /// One row as VT text. Windows orders colours BGR, terminals RGB.
    fn row(c: &[CHAR_INFO]) -> String {
        let rgb = |a: u16| (a >> 2 & 1) | (a & 2) | (a & 1) << 2;
        let ch = |x: &CHAR_INFO| unsafe { x.Char.UnicodeChar };
        let last = c.iter().rposition(|x| !matches!(ch(x), 0 | 32) || x.Attributes & 0xF0 != 0).map_or(0, |i| i + 1);
        let mut s = String::from("\x1b[0m");
        let mut cur = 7u16;
        let mut units = vec![];
        for x in &c[..last] {
            if x.Attributes & 0x0200 != 0 {
                continue; // second half of a wide character
            }
            let a = x.Attributes & 0xFF;
            if a != cur {
                s.push_str(&String::from_utf16_lossy(&std::mem::take(&mut units)));
                let (f, b) = (a & 15, a >> 4 & 15);
                let n = |v: u16, base: u16| if v & 8 != 0 { base + 60 + rgb(v & 7) } else { base + rgb(v & 7) };
                s.push_str("\x1b[0");
                if f != 7 {
                    s.push_str(&format!(";{}", n(f, 30)));
                }
                if b != 0 {
                    s.push_str(&format!(";{}", n(b, 40)));
                }
                s.push('m');
                cur = a;
            }
            units.push(if ch(x) < 32 { 32 } else { ch(x) });
        }
        s.push_str(&String::from_utf16_lossy(&units));
        s
    }

    pub fn watch(pid: u32) -> Result<()> {
        unsafe {
            FreeConsole();
            if AttachConsole(pid) == 0 {
                bail!("{}", std::io::Error::last_os_error());
            }
            SetConsoleCtrlHandler(None, 1); // a Ctrl+C typed there is for the program, not for us
        }
        let (hin, hout) = (con("CONIN$")?, con("CONOUT$")?);
        let i = screen(hout).context("console illisible")?;
        let (w, h) = (i.dwSize.X, i.srWindow.Bottom - i.srWindow.Top + 1);
        let mut out = std::io::stdout();
        let size = [w.to_le_bytes(), h.to_le_bytes()].concat();
        out.write_all(&[&[b'S'], &size[..]].concat())?;
        let hin = hin as usize;
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            let mut i = std::io::stdin();
            while let Ok(n) = i.read(&mut b) {
                if n == 0 {
                    break;
                }
                type_in(hin as HANDLE, &b[..n]);
            }
            std::process::exit(0);
        });

        // What scrolled above the window first, so the viewer can go back.
        let mut top = i.srWindow.Top;
        let old = top.min(1000);
        let mut s = String::from("\x1b[2J\x1b[H");
        for r in cells(hout, top - old, old, w).chunks(w as usize) {
            s.push_str(&row(r));
            s.push_str("\r\n");
        }
        s.push_str(&"\r\n".repeat(if old > 0 { h as usize - 1 } else { 0 }));
        let mut shown = vec![String::new(); h as usize];
        let mut cursor = (-1, -1, false);
        s.push_str("\x1b[0m\x1b[2J");
        loop {
            // Programs can switch to another buffer (editors): follow the active one.
            let hout = con("CONOUT$")?;
            let Some(i) = screen(hout) else { return Ok(()) };
            if i.dwSize.X != w || i.srWindow.Bottom - i.srWindow.Top + 1 != h {
                return Ok(()); // resized: the viewer attaches again with the new size
            }
            let d = i.srWindow.Top - top;
            if d > 0 && d < h {
                s.push_str(&format!("\x1b[0m\x1b[{h};1H{}", "\n".repeat(d as usize)));
                shown.rotate_left(d as usize);
                for l in &mut shown[(h - d) as usize..] {
                    *l = "\x1b[0m".into();
                }
            }
            top = i.srWindow.Top;
            for (y, r) in cells(hout, top, h, w).chunks(w as usize).enumerate() {
                let l = row(r);
                if l != shown[y] {
                    s.push_str(&format!("\x1b[{};1H{l}\x1b[0m\x1b[K", y + 1));
                    shown[y] = l;
                }
            }
            let mut ci = CONSOLE_CURSOR_INFO { dwSize: 1, bVisible: 1 };
            unsafe { GetConsoleCursorInfo(hout, &mut ci) };
            let c = (i.dwCursorPosition.Y - top, i.dwCursorPosition.X, ci.bVisible != 0);
            if c != cursor || !s.is_empty() {
                s.push_str(&format!("\x1b[{};{}H\x1b[?25{}", c.0.clamp(0, h - 1) + 1, c.1 + 1, if c.2 { 'h' } else { 'l' }));
                cursor = c;
            }
            unsafe { CloseHandle(hout) };
            if !s.is_empty() {
                out.write_all(s.as_bytes())?;
                out.flush()?;
                s.clear();
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
    }

    fn type_in(h: HANDLE, b: &[u8]) {
        let key = |vk: u16, ch: u16, state: u32| {
            let rec = |down: i32| INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: down,
                        wRepeatCount: 1,
                        wVirtualKeyCode: vk,
                        wVirtualScanCode: unsafe { MapVirtualKeyW(vk as u32, 0) } as u16,
                        uChar: KEY_EVENT_RECORD_0 { UnicodeChar: ch },
                        dwControlKeyState: state,
                    },
                },
            };
            let r = [rec(1), rec(0)];
            let mut n = 0;
            unsafe { WriteConsoleInputW(h, r.as_ptr(), 2, &mut n) };
        };
        let s = String::from_utf8_lossy(b);
        let mut i = s.chars().peekable();
        while let Some(c) = i.next() {
            match c {
                '\x1b' => {
                    // Escape sequence of an arrow / function key, Alt+key, or Esc alone.
                    let Some(k) = i.next() else { key(VK_ESCAPE, 27, 0); continue };
                    if k != '[' && k != 'O' {
                        key(0, k as u16, LEFT_ALT_PRESSED);
                        continue;
                    }
                    let mut p = String::new();
                    let mut end = ' ';
                    for x in i.by_ref() {
                        if x.is_ascii_digit() || x == ';' { p.push(x) } else { end = x; break }
                    }
                    let mut p = p.split(';').map(|x| x.parse::<u32>().unwrap_or(1));
                    let (n, m) = (p.next().unwrap_or(1), p.next().unwrap_or(1).max(1) - 1);
                    let st = if m & 1 != 0 { SHIFT_PRESSED } else { 0 } | if m & 2 != 0 { LEFT_ALT_PRESSED } else { 0 } | if m & 4 != 0 { LEFT_CTRL_PRESSED } else { 0 };
                    let vk = match (end, n) {
                        ('A', _) => VK_UP,
                        ('B', _) => VK_DOWN,
                        ('C', _) => VK_RIGHT,
                        ('D', _) => VK_LEFT,
                        ('H', _) => VK_HOME,
                        ('F', _) => VK_END,
                        ('P', _) => VK_F1,
                        ('Q', _) => VK_F2,
                        ('R', _) => VK_F3,
                        ('S', _) => VK_F4,
                        ('~', 2) => VK_INSERT,
                        ('~', 3) => VK_DELETE,
                        ('~', 5) => VK_PRIOR,
                        ('~', 6) => VK_NEXT,
                        ('~', n @ 15) => VK_F5 + (n - 15) as u16,
                        ('~', n @ 17..=21) => VK_F6 + (n - 17) as u16,
                        ('~', n @ 23..=24) => VK_F11 + (n - 23) as u16,
                        _ => continue,
                    };
                    key(vk, 0, st | ENHANCED_KEY);
                }
                '\x03' => unsafe {
                    let mut mode = 0;
                    GetConsoleMode(h, &mut mode);
                    if mode & ENABLE_PROCESSED_INPUT != 0 {
                        GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0);
                    } else {
                        key(b'C' as u16, 3, LEFT_CTRL_PRESSED);
                    }
                },
                '\r' | '\n' => key(VK_RETURN, 13, 0),
                '\t' => key(VK_TAB, 9, 0),
                '\x7f' | '\x08' => key(VK_BACK, 8, 0),
                c if (c as u32) < 32 => key(c as u16 + 64, c as u16, LEFT_CTRL_PRESSED),
                c => {
                    for u in c.encode_utf16(&mut [0; 2]) {
                        let v = unsafe { VkKeyScanW(*u) };
                        let (vk, st) = if v == -1 { (0, 0) } else { ((v & 0xFF) as u16, if v & 0x100 != 0 { SHIFT_PRESSED } else { 0 }) };
                        key(vk, *u, st);
                    }
                }
            }
        }
    }
}
