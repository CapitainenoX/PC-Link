//! Real space of a shared disk, and the most others may add to it.

use crate::common::{human_bytes, load_json, save_json};
use bytes::Bytes;
use dav_server::fs::*;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Never fill the disk to the last byte: Windows misbehaves when it is full.
const MARGIN: u64 = 100 << 20;

pub fn free_space(p: &Path) -> (u64, u64) {
    #[cfg(windows)]
    {
        let w: Vec<u16> = p.to_string_lossy().encode_utf16().chain([0]).collect();
        let (mut free, mut total) = (0u64, 0u64);
        unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) };
        (free, total)
    }
    #[cfg(not(windows))]
    {
        let d = sysinfo::Disks::new_with_refreshed_list();
        d.list().iter().filter(|d| p.starts_with(d.mount_point())).max_by_key(|d| d.mount_point().as_os_str().len()).map(|d| (d.available_space(), d.total_space())).unwrap_or_default()
    }
}

pub struct Quota {
    root: PathBuf,
    /// Name in quota.json: the same folder may be shared several times, each with its own count.
    tag: String,
    /// Bytes others may add; 0 = as much as the disk holds.
    pub limit: u64,
    /// What they have added so far (deleting gives room back). Survives restarts.
    used: Mutex<u64>,
}

impl Quota {
    pub fn new(root: &Path, access: &str, limit: u64) -> Arc<Quota> {
        let tag = if access.is_empty() { root.to_string_lossy().to_string() } else { format!("{access}|{}", root.display()) };
        let used = load_json::<BTreeMap<String, u64>>("quota.json").and_then(|m| m.get(&tag).copied()).unwrap_or(0);
        Arc::new(Quota { root: root.into(), tag, limit, used: Mutex::new(if limit > 0 { used } else { 0 }) })
    }

    fn save(&self, used: u64) {
        if self.limit > 0 {
            static L: Mutex<()> = Mutex::new(());
            let _g = L.lock();
            let mut m: BTreeMap<String, u64> = load_json("quota.json").unwrap_or_default();
            m.insert(self.tag.clone(), used);
            save_json("quota.json", &m);
        }
    }

    pub fn used(&self) -> u64 {
        *self.used.lock()
    }

    /// Room left: what the limit still allows, or what the disk really has when that is less.
    pub fn room(&self) -> u64 {
        let free = free_space(&self.root).0;
        if self.limit > 0 { free.min(self.limit.saturating_sub(self.used())) } else { free }
    }

    /// (used, total) as a drive should show it.
    pub fn space(&self) -> (u64, u64) {
        if self.limit > 0 {
            let u = self.used();
            return (u, u + self.room());
        }
        let (free, total) = free_space(&self.root);
        (total.saturating_sub(free), total)
    }

    pub fn fits(&self, n: u64) -> bool {
        n == 0 || (n <= self.room() && n + MARGIN <= free_space(&self.root).0)
    }

    pub fn why(&self) -> String {
        let r = human_bytes(self.room());
        if self.limit > 0 { format!("plus assez de place : il reste {r} sur les {} autorisés par ce PC", human_bytes(self.limit)) } else { format!("plus assez de place : il reste {r} sur ce disque") }
    }

    /// Count `n` more bytes, or refuse.
    pub fn take(&self, n: u64) -> bool {
        if !self.fits(n) {
            return false;
        }
        *self.used.lock() += n;
        true
    }
    pub fn give(&self, n: u64) {
        let u = {
            let mut u = self.used.lock();
            *u = u.saturating_sub(n);
            *u
        };
        self.save(u);
    }
    pub fn commit(&self) {
        self.save(self.used());
    }
}

/// A file being written: its growth counts against the quota as it happens.
#[derive(Debug)]
pub struct Counted {
    f: Box<dyn DavFile>,
    q: Arc<Quota>,
    pos: u64,
    len: u64,
}
impl std::fmt::Debug for Quota {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Quota")
    }
}
impl Counted {
    pub fn new(f: Box<dyn DavFile>, q: Arc<Quota>, len: u64) -> Box<dyn DavFile> {
        Box::new(Counted { f, q, pos: 0, len })
    }
    fn grow(&mut self, n: u64) -> FsResult<()> {
        let end = self.pos + n;
        if !self.q.take(end.saturating_sub(self.len)) {
            return Err(FsError::InsufficientStorage);
        }
        self.pos = end;
        self.len = self.len.max(end);
        Ok(())
    }
}
impl Drop for Counted {
    fn drop(&mut self) {
        self.q.commit();
    }
}
impl DavFile for Counted {
    fn metadata(&'_ mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        self.f.metadata()
    }
    fn write_buf(&'_ mut self, b: Box<dyn bytes::Buf + Send>) -> FsFuture<'_, ()> {
        let r = self.grow(b.remaining() as u64);
        Box::pin(async move {
            r?;
            self.f.write_buf(b).await
        })
    }
    fn write_bytes(&'_ mut self, b: Bytes) -> FsFuture<'_, ()> {
        let r = self.grow(b.len() as u64);
        Box::pin(async move {
            r?;
            self.f.write_bytes(b).await
        })
    }
    fn read_bytes(&'_ mut self, n: usize) -> FsFuture<'_, Bytes> {
        self.f.read_bytes(n)
    }
    fn seek(&'_ mut self, p: SeekFrom) -> FsFuture<'_, u64> {
        Box::pin(async move {
            self.pos = self.f.seek(p).await?;
            Ok(self.pos)
        })
    }
    fn flush(&'_ mut self) -> FsFuture<'_, ()> {
        self.f.flush()
    }
}
