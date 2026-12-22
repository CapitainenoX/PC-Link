//! What a PC is made of and how busy it is, measured only while somebody looks.

use crate::common::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use sysinfo::{Disks, Networks, System};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Info {
    pub name: String,
    pub os: String,
    /// Version of PC-Link.
    pub version: String,
    pub processor: String,
    pub cores: usize,
    pub graphics: Vec<String>,
    /// Seconds since Windows started.
    pub uptime: u64,
    pub cpu: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub disks: Vec<Volume>,
    /// Bytes per second on the busiest network card.
    pub down: u64,
    pub up: u64,
    pub top: Vec<Program>,
    /// The code used does not show disks, network and programs.
    pub partial: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    pub free: u64,
    pub total: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Program {
    pub name: String,
    pub cpu: f32,
    pub mem: u64,
}

#[derive(Default)]
pub struct Meter {
    load: Load,
    #[cfg(not(windows))]
    sys: System,
    /// Processor time used by each process at the last measure.
    times: HashMap<u32, u64>,
    nets: Networks,
    at: Option<Instant>,
    last: Info,
}

impl Meter {
    /// Blocking: takes a third of a second after a pause (a rate needs two measures).
    pub fn read(&mut self, name: &str, all: bool) -> Info {
        if self.at.is_none_or(|t| t.elapsed() > Duration::from_millis(700)) {
            // An average since the last visitor, maybe hours ago, would say nothing about now.
            if self.at.is_none_or(|t| t.elapsed() > Duration::from_secs(8)) {
                self.sample();
                std::thread::sleep(Duration::from_millis(300));
            }
            self.sample();
        }
        let mut i = Info { name: name.into(), ..self.last.clone() };
        if !all {
            i = Info { partial: true, disks: vec![], top: vec![], down: 0, up: 0, ..i };
        }
        i
    }

    fn sample(&mut self) {
        let dt = self.at.replace(Instant::now()).map_or(1.0, |t| t.elapsed().as_secs_f64()).max(0.05);
        let i = &mut self.last;
        if i.os.is_empty() {
            i.os = System::long_os_version().unwrap_or_else(|| std::env::consts::OS.into());
            i.version = VERSION.into();
            i.processor = processor().split_whitespace().collect::<Vec<_>>().join(" ");
            i.cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            i.graphics = graphics();
        }
        i.uptime = System::uptime();
        (i.cpu, i.mem_used, i.mem_total) = self.load.read();
        i.disks = Disks::new_with_refreshed_list().iter().filter(|d| d.total_space() > 0).map(|d| Volume { name: d.mount_point().to_string_lossy().trim_end_matches('\\').into(), free: d.available_space(), total: d.total_space() }).collect();
        i.disks.sort_by(|a, b| a.name.cmp(&b.name));
        self.nets.refresh(true);
        (i.down, i.up) = self.nets.iter().map(|(_, n)| ((n.received() as f64 / dt) as u64, (n.transmitted() as f64 / dt) as u64)).max_by_key(|n| n.0 + n.1).unwrap_or_default();
        #[cfg(windows)]
        let list = processes();
        #[cfg(not(windows))]
        let list: Vec<(u32, String, u64, u64)> = {
            self.sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            self.sys.processes().values().map(|p| (p.pid().as_u32(), p.name().to_string_lossy().into(), p.accumulated_cpu_time() * 10_000, p.memory())).collect()
        };
        // One line per program: a browser is dozens of processes.
        let mut by: HashMap<String, Program> = HashMap::new();
        let mut times = HashMap::new();
        for (pid, n, time, mem) in list {
            times.insert(pid, time);
            let n = n.trim_end_matches(".exe").to_string();
            let e = by.entry(n.clone()).or_insert(Program { name: n, ..Default::default() });
            // Time is in units of 100 ns.
            let used = self.times.get(&pid).map_or(0, |t| time.saturating_sub(*t));
            e.cpu += (used as f64 / 1e5 / dt / i.cores as f64) as f32;
            e.mem += mem;
        }
        self.times = times;
        let mut v: Vec<Program> = by.into_values().collect();
        // Half processor, half memory: what really weighs on this PC.
        let weight = |p: &Program| p.cpu as f64 / 100.0 + p.mem as f64 / i.mem_total.max(1) as f64;
        v.sort_by(|a, b| weight(b).total_cmp(&weight(a)));
        v.truncate(6);
        i.top = v;
    }
}

/// Every process in one system call: (id, name, processor time, private memory). Asking them one by
/// one takes up to a second on a busy PC.
#[cfg(windows)]
fn processes() -> Vec<(u32, String, u64, u64)> {
    use windows_sys::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
    let mut buf: Vec<u64> = vec![0; 64 * 1024];
    let mut n = 0u32;
    // The list can grow between two calls.
    let ok = (0..6).any(|_| {
        let r = unsafe { NtQuerySystemInformation(SystemProcessInformation, buf.as_mut_ptr() as _, (buf.len() * 8) as u32, &mut n) };
        if r != 0 {
            buf = vec![0; (n as usize / 8 + 16 * 1024).max(buf.len())];
        }
        r == 0
    });
    let mut v = vec![];
    if !ok {
        return v;
    }
    // SYSTEM_PROCESS_INFORMATION, 64-bit, the same since Windows Vista: 0x00 next, 0x08 private memory,
    // 0x28 user time, 0x30 kernel time, 0x38 name (length in bytes, then pointer at 0x40), 0x50 id.
    let base = buf.as_ptr() as *const u8;
    let mut at = 0usize;
    while at + 0x100 <= buf.len() * 8 {
        unsafe {
            let p = base.add(at);
            let u = |o: usize| (p.add(o) as *const u64).read_unaligned();
            let (len, name) = ((p.add(0x38) as *const u16).read_unaligned() as usize / 2, u(0x40) as *const u16);
            // Without a name: the idle time of Windows.
            if u(0x50) != 0 && len > 0 && !name.is_null() {
                v.push((u(0x50) as u32, String::from_utf16_lossy(std::slice::from_raw_parts(name, len)), u(0x28) + u(0x30), u(0x08)));
            }
            match (p as *const u32).read_unaligned() {
                0 => break,
                next => at += next as usize,
            }
        }
    }
    v
}

#[cfg(windows)]
fn processor() -> String {
    use windows_sys::Win32::System::Registry::*;
    let w = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let mut b = [0u16; 128];
    let mut n = std::mem::size_of_val(&b) as u32;
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, w(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0").as_ptr(), w("ProcessorNameString").as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), b.as_mut_ptr() as _, &mut n) };
    if r != 0 { String::new() } else { String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]) }
}
#[cfg(not(windows))]
fn processor() -> String {
    let mut s = System::new();
    s.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing());
    s.cpus().first().map(|c| c.brand().to_string()).unwrap_or_default()
}

#[cfg(windows)]
fn graphics() -> Vec<String> {
    use windows_sys::Win32::Graphics::Gdi::*;
    let mut v: Vec<String> = vec![];
    for n in 0..16 {
        let mut d: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        d.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), n, &mut d, 0) } == 0 {
            break;
        }
        let s = String::from_utf16_lossy(&d.DeviceString).trim_end_matches('\0').trim().to_string();
        if !s.is_empty() && !v.contains(&s) {
            v.push(s);
        }
    }
    v
}
#[cfg(not(windows))]
fn graphics() -> Vec<String> {
    vec![]
}

/// CPU and memory use. Plain system calls: performance counters take seconds to open.
#[derive(Default)]
pub struct Load {
    last: (u64, u64),
    cpu: f32,
    #[cfg(not(windows))]
    sys: sysinfo::System,
}
impl Load {
    #[cfg(windows)]
    pub fn read(&mut self) -> (f32, u64, u64) {
        use windows_sys::Win32::{Foundation::FILETIME, System::SystemInformation::*, System::Threading::GetSystemTimes};
        unsafe {
            let (mut i, mut k, mut u): (FILETIME, FILETIME, FILETIME) = std::mem::zeroed();
            GetSystemTimes(&mut i, &mut k, &mut u);
            let n = |t: FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
            let (idle, all) = (n(i), n(k) + n(u)); // kernel time includes idle time
            let (di, da) = (idle - self.last.0.min(idle), all - self.last.1.min(all));
            if da > 1_000_000 {
                self.cpu = 100.0 * (1.0 - di as f32 / da as f32);
                self.last = (idle, all);
            }
            let mut m: MEMORYSTATUSEX = std::mem::zeroed();
            m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            GlobalMemoryStatusEx(&mut m);
            (self.cpu, m.ullTotalPhys - m.ullAvailPhys, m.ullTotalPhys)
        }
    }
    #[cfg(not(windows))]
    pub fn read(&mut self) -> (f32, u64, u64) {
        self.sys.refresh_memory();
        self.sys.refresh_cpu_usage();
        self.cpu = self.sys.global_cpu_usage();
        (self.cpu, self.sys.used_memory(), self.sys.total_memory())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn measures_this_pc_and_hides_what_a_files_only_code_may_not_see() {
        let mut m = super::Meter::default();
        let i = m.read("X", true);
        assert!(i.name == "X" && !i.processor.is_empty() && i.uptime > 0 && i.mem_total > i.mem_used && i.mem_used > 0, "{i:?}");
        assert!((0.0..=100.0).contains(&i.cpu) && !i.disks.is_empty() && !i.top.is_empty() && i.top.iter().all(|p| p.cpu <= 101.0), "{i:?}");
        // Something that works hard shows up, with a plausible share.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s2 = stop.clone();
        let t = std::thread::spawn(move || while !s2.load(std::sync::atomic::Ordering::Relaxed) {});
        std::thread::sleep(std::time::Duration::from_millis(800));
        m.read("X", true);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        t.join().unwrap();
        let me = std::process::id();
        #[cfg(windows)]
        assert!(super::processes().iter().any(|p| p.0 == me && p.1.starts_with("pclink") && p.2 > 2_000_000 && p.3 > 0));
        let t = std::time::Instant::now();
        m.sample();
        assert!(t.elapsed() < std::time::Duration::from_millis(600), "{:?}", t.elapsed());
        let p = m.read("X", false);
        assert!(p.partial && p.disks.is_empty() && p.top.is_empty() && p.mem_total == i.mem_total);
    }
}
