//! File system rules, independent of the platform adapter (FUSE, Dokan, File Provider...).
//!
//! Everything is local-first: metadata comes from the store, content from the cache, and
//! changes are recorded locally and pushed by [`crate::sync::SyncEngine`]. The only network
//! access done here is downloading content that is not cached yet.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;
use tracing::{debug, warn};

use crate::cache::{ContentCache, OffsetWriter};
use crate::error::{Error, Result};
use crate::model::{
    Entry, Ino, Kind, LocalState, MY_DRIVE_INO, ROOT_INO, SHARED_DRIVES_INO, now_ns, to_ns,
    validate_local_name,
};
use crate::remote::RemoteDrive;
use crate::store::Store;

pub type Fh = u64;

pub const XATTR_PINNED: &str = "user.lindrive.pinned";
pub const XATTR_STATE: &str = "user.lindrive.state";
pub const XATTR_ID: &str = "user.lindrive.id";

#[derive(Debug, Clone)]
pub struct VfsConfig {
    /// Download granularity for streaming reads.
    pub chunk_size: u64,
    /// Extra bytes fetched after a read that continues the previous one.
    pub readahead: u64,
    /// Quiet time after the last writer closes before uploading.
    pub upload_delay: Duration,
    /// Where content of failed uploads is preserved.
    pub lost_and_found: PathBuf,
}

impl Default for VfsConfig {
    fn default() -> Self {
        Self {
            chunk_size: 1 << 20,
            readahead: 4 << 20,
            upload_delay: Duration::from_secs(3),
            lost_and_found: PathBuf::from("lost+found"),
        }
    }
}

/// Attributes reported to the platform adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    pub ino: Ino,
    pub kind: Kind,
    pub size: u64,
    pub mtime: SystemTime,
    pub writable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFlags {
    pub write: bool,
    pub truncate: bool,
}

enum HandleData {
    /// Regular file: the cache file.
    File(File),
    /// Google Doc link file: synthetic content.
    Synthetic(Vec<u8>),
}

struct Handle {
    ino: Ino,
    write: bool,
    data: HandleData,
    /// End of the last read, to detect sequential access.
    last_read_end: u64,
    /// Cloud revision the cache file belonged to when it was opened.
    revision: Option<String>,
}

pub struct Vfs {
    store: Mutex<Store>,
    cache: ContentCache,
    remote: Arc<dyn RemoteDrive>,
    config: VfsConfig,
    handles: Mutex<HashMap<Fh, Handle>>,
    next_fh: AtomicU64,
    /// Serializes downloads per entry.
    download_locks: Mutex<HashMap<Ino, Arc<Mutex<()>>>>,
}

impl Vfs {
    pub fn new(
        store: Store,
        cache: ContentCache,
        remote: Arc<dyn RemoteDrive>,
        config: VfsConfig,
    ) -> Self {
        Self {
            store: Mutex::new(store),
            cache,
            remote,
            config,
            handles: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            download_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &VfsConfig {
        &self.config
    }

    pub fn remote(&self) -> &Arc<dyn RemoteDrive> {
        &self.remote
    }

    pub fn cache(&self) -> &ContentCache {
        &self.cache
    }

    /// Runs `f` with exclusive access to the store.
    pub fn with_store<T>(&self, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
        f(&mut self.store.lock())
    }

    // --- queries ----------------------------------------------------------------------

    pub fn entry(&self, ino: Ino) -> Result<Entry> {
        self.store.lock().get(ino)?.ok_or(Error::NotFound)
    }

    pub fn attr_of(&self, e: &Entry) -> Attr {
        let size = match e.kind {
            Kind::GoogleDoc => e.google_doc_content().len() as u64,
            Kind::Shortcut => self.shortcut_target_path(e).map_or(0, |p| p.len() as u64),
            _ => e.size,
        };
        Attr {
            ino: e.ino,
            kind: e.kind,
            size,
            mtime: e.mtime(),
            writable: e.can_edit && !e.is_virtual() && e.kind != Kind::GoogleDoc,
        }
    }

    pub fn getattr(&self, ino: Ino) -> Result<Attr> {
        let e = self.entry(ino)?;
        Ok(self.attr_of(&e))
    }

    pub fn lookup(&self, parent: Ino, name: &str) -> Result<Attr> {
        let e = self
            .store
            .lock()
            .child(parent, name)?
            .ok_or(Error::NotFound)?;
        Ok(self.attr_of(&e))
    }

    pub fn readdir(&self, ino: Ino) -> Result<Vec<(Ino, String, Kind)>> {
        let store = self.store.lock();
        let e = store.get(ino)?.ok_or(Error::NotFound)?;
        if e.kind != Kind::Dir {
            return Err(Error::NotDir);
        }
        Ok(store
            .children(ino)?
            .into_iter()
            .map(|c| (c.ino, c.name, c.kind))
            .collect())
    }

    /// Path of an entry relative to the mount root, e.g. `Meu Drive/a/b.txt`.
    pub fn path_of(&self, ino: Ino) -> Result<String> {
        let store = self.store.lock();
        Self::path_in(&store, ino)
    }

    fn path_in(store: &Store, ino: Ino) -> Result<String> {
        let mut parts = Vec::new();
        let mut cur = ino;
        while cur != ROOT_INO {
            let e = store.get(cur)?.ok_or(Error::NotFound)?;
            parts.push(e.name);
            cur = e.parent.ok_or(Error::NotFound)?;
        }
        parts.reverse();
        Ok(parts.join("/"))
    }

    /// Resolves a path relative to the mount root.
    pub fn resolve(&self, path: &str) -> Result<Ino> {
        let store = self.store.lock();
        let mut cur = ROOT_INO;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            cur = store.child(cur, part)?.ok_or(Error::NotFound)?.ino;
        }
        Ok(cur)
    }

    /// Relative symlink target of a Drive shortcut, if its target is known.
    fn shortcut_target_path(&self, e: &Entry) -> Option<String> {
        let store = self.store.lock();
        let target = store.by_remote_id(e.shortcut_target.as_deref()?).ok()??;
        let target_path = Self::path_in(&store, target.ino).ok()?;
        let link_dir = Self::path_in(&store, e.parent?).ok()?;
        let depth = link_dir.split('/').filter(|p| !p.is_empty()).count();
        Some(format!("{}{}", "../".repeat(depth), target_path))
    }

    pub fn readlink(&self, ino: Ino) -> Result<String> {
        let e = self.entry(ino)?;
        if e.kind != Kind::Shortcut {
            return Err(Error::Invalid);
        }
        self.shortcut_target_path(&e).ok_or(Error::NotFound)
    }

    /// Whether the entry or one of its ancestors is pinned (available offline).
    pub fn is_pinned_effective(&self, ino: Ino) -> Result<bool> {
        let store = self.store.lock();
        let mut cur = Some(ino);
        while let Some(i) = cur {
            let Some(e) = store.get(i)? else { break };
            if e.pinned {
                return Ok(true);
            }
            cur = e.parent;
        }
        Ok(false)
    }

    fn writable_dir(store: &Store, ino: Ino) -> Result<Entry> {
        let e = store.get(ino)?.ok_or(Error::NotFound)?;
        if e.kind != Kind::Dir {
            return Err(Error::NotDir);
        }
        if e.is_virtual() || !e.can_edit {
            return Err(Error::NotPermitted);
        }
        Ok(e)
    }

    fn is_protected(ino: Ino) -> bool {
        matches!(ino, ROOT_INO | MY_DRIVE_INO | SHARED_DRIVES_INO)
    }

    // --- creating ---------------------------------------------------------------------

    pub fn mkdir(&self, parent: Ino, name: &str) -> Result<Attr> {
        if !validate_local_name(name) {
            return Err(Error::InvalidName);
        }
        let mut store = self.store.lock();
        let e = store.transaction(|s| {
            let p = Self::writable_dir(s, parent)?;
            if s.child(parent, name)?.is_some() {
                return Err(Error::Exists);
            }
            let mut e = Entry::new(s.alloc_ino()?, Some(parent), name, Kind::Dir);
            e.state = LocalState::LocalOnly;
            e.complete = true;
            e.drive_id = p.drive_id;
            s.insert(&e)?;
            Ok(e)
        })?;
        drop(store);
        Ok(self.attr_of(&e))
    }

    /// Creates a new empty file and opens it.
    pub fn create(&self, parent: Ino, name: &str, flags: OpenFlags) -> Result<(Attr, Fh)> {
        if !validate_local_name(name) {
            return Err(Error::InvalidName);
        }
        let mut store = self.store.lock();
        let e = store.transaction(|s| {
            let p = Self::writable_dir(s, parent)?;
            if s.child(parent, name)?.is_some() {
                return Err(Error::Exists);
            }
            let mut e = Entry::new(s.alloc_ino()?, Some(parent), name, Kind::File);
            e.state = LocalState::LocalOnly;
            e.complete = true;
            e.drive_id = p.drive_id;
            e.last_access_ns = now_ns();
            s.insert(&e)?;
            Ok(e)
        })?;
        drop(store);
        let file = self.cache.create_sparse(e.ino, 0)?;
        let fh = self.add_handle(e.ino, flags.write, HandleData::File(file));
        Ok((self.attr_of(&e), fh))
    }

    /// `open(2)` with `O_CREAT`: creates the file, or opens the existing one unless
    /// `exclusive` (`O_EXCL`) is set. The kernel sends this when the name is not in its
    /// cache, so it is how `fopen(path, "w")` usually arrives for existing files.
    pub fn create_or_open(
        &self,
        parent: Ino,
        name: &str,
        flags: OpenFlags,
        exclusive: bool,
    ) -> Result<(Attr, Fh)> {
        let existing = self.store.lock().child(parent, name)?;
        match existing {
            Some(_) if exclusive => Err(Error::Exists),
            Some(e) => {
                let fh = self.open(e.ino, flags)?;
                Ok((self.getattr(e.ino)?, fh))
            }
            None => match self.create(parent, name, flags) {
                // Created concurrently by another thread: open it.
                Err(Error::Exists) if !exclusive => {
                    let ino = self.lookup(parent, name)?.ino;
                    let fh = self.open(ino, flags)?;
                    Ok((self.getattr(ino)?, fh))
                }
                r => r,
            },
        }
    }

    // --- opening and I/O --------------------------------------------------------------

    fn add_handle(&self, ino: Ino, write: bool, data: HandleData) -> Fh {
        let revision = self
            .store
            .lock()
            .get(ino)
            .ok()
            .flatten()
            .and_then(|e| e.revision);
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles.lock().insert(
            fh,
            Handle {
                ino,
                write,
                data,
                last_read_end: 0,
                revision,
            },
        );
        fh
    }

    pub fn open(&self, ino: Ino, flags: OpenFlags) -> Result<Fh> {
        let e = self.entry(ino)?;
        match e.kind {
            Kind::Dir => return Err(Error::IsDir),
            Kind::Shortcut => return Err(Error::Invalid),
            Kind::GoogleDoc => {
                if flags.write {
                    return Err(Error::NotPermitted);
                }
                return Ok(self.add_handle(
                    ino,
                    false,
                    HandleData::Synthetic(e.google_doc_content()),
                ));
            }
            Kind::File => {}
        }
        if flags.write && !e.can_edit {
            return Err(Error::NotPermitted);
        }
        if flags.write {
            if flags.truncate {
                self.truncate_local(ino, 0)?;
            } else {
                // Editing needs the whole file: an upload must never contain holes.
                self.ensure_complete(ino)?;
            }
        }
        let file = if self.cache.exists(ino) {
            self.cache.open(ino)?
        } else {
            self.cache.create_sparse(ino, e.size)?
        };
        self.touch(ino)?;
        Ok(self.add_handle(ino, flags.write, HandleData::File(file)))
    }

    fn touch(&self, ino: Ino) -> Result<()> {
        let store = self.store.lock();
        if let Some(mut e) = store.get(ino)? {
            e.last_access_ns = now_ns();
            store.update(&e)?;
        }
        Ok(())
    }

    pub fn read(&self, fh: Fh, offset: u64, size: u32) -> Result<Vec<u8>> {
        let (ino, synthetic, sequential) = {
            let handles = self.handles.lock();
            let h = handles.get(&fh).ok_or(Error::Invalid)?;
            let synthetic = match &h.data {
                HandleData::Synthetic(d) => Some(d.clone()),
                HandleData::File(_) => None,
            };
            (h.ino, synthetic, h.last_read_end == offset && offset > 0)
        };
        if let Some(data) = synthetic {
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(data.len());
            let end = start.saturating_add(size as usize).min(data.len());
            return Ok(data[start..end].to_vec());
        }
        let e = self.entry(ino)?;
        let end = offset.saturating_add(u64::from(size)).min(e.size);
        if offset >= end {
            return Ok(Vec::new());
        }
        if !e.complete && !e.has_local_changes() {
            let extra = if sequential { self.config.readahead } else { 0 };
            self.ensure_range(ino, offset, end - offset, extra)?;
        }
        let mut buf = vec![0u8; usize::try_from(end - offset).map_err(|_| Error::Invalid)?];
        let n = {
            let mut handles = self.handles.lock();
            let h = handles.get_mut(&fh).ok_or(Error::Invalid)?;
            if !h.write && h.revision != e.revision {
                // A new cloud revision replaced the cache file: read from the new one.
                h.data = HandleData::File(self.cache.open(ino)?);
                h.revision = e.revision.clone();
            }
            let HandleData::File(f) = &h.data else {
                return Err(Error::Invalid);
            };
            read_full_at(f, &mut buf, offset)?
        };
        buf.truncate(n);
        if let Some(h) = self.handles.lock().get_mut(&fh) {
            h.last_read_end = offset + n as u64;
        }
        Ok(buf)
    }

    pub fn write(&self, fh: Fh, offset: u64, data: &[u8]) -> Result<u32> {
        let ino = {
            let handles = self.handles.lock();
            let h = handles.get(&fh).ok_or(Error::Invalid)?;
            if !h.write {
                return Err(Error::NotPermitted);
            }
            let HandleData::File(f) = &h.data else {
                return Err(Error::NotPermitted);
            };
            f.write_all_at(data, offset)?;
            h.ino
        };
        let end = offset + data.len() as u64;
        let store = self.store.lock();
        let mut e = store.get(ino)?.ok_or(Error::NotFound)?;
        e.size = e.size.max(end);
        mark_content_changed(&mut e);
        store.update(&e)?;
        Ok(u32::try_from(data.len()).unwrap_or(u32::MAX))
    }

    pub fn fsync(&self, fh: Fh) -> Result<()> {
        let handles = self.handles.lock();
        let h = handles.get(&fh).ok_or(Error::Invalid)?;
        if let HandleData::File(f) = &h.data {
            f.sync_data()?;
        }
        Ok(())
    }

    pub fn release(&self, fh: Fh) -> Result<()> {
        let Some(h) = self.handles.lock().remove(&fh) else {
            return Ok(());
        };
        if h.write && !self.has_writer(h.ino) {
            let store = self.store.lock();
            if let Some(mut e) = store.get(h.ino)?
                && e.has_local_changes()
            {
                e.upload_after_ns = Some(now_ns() + to_ns_duration(self.config.upload_delay));
                store.update(&e)?;
            }
        }
        Ok(())
    }

    pub fn has_writer(&self, ino: Ino) -> bool {
        self.handles
            .lock()
            .values()
            .any(|h| h.ino == ino && h.write)
    }

    /// Number of open file handles. The kernel releases handles asynchronously after
    /// `close(2)` returns, so this can stay above zero for a moment after a program closes.
    pub fn open_handles(&self) -> usize {
        self.handles.lock().len()
    }

    pub fn is_open(&self, ino: Ino) -> bool {
        self.handles.lock().values().any(|h| h.ino == ino)
    }

    // --- attributes -------------------------------------------------------------------

    pub fn set_size(&self, ino: Ino, size: u64) -> Result<Attr> {
        let e = self.entry(ino)?;
        match e.kind {
            Kind::Dir => return Err(Error::IsDir),
            Kind::File => {}
            _ => return Err(Error::NotPermitted),
        }
        if !e.can_edit {
            return Err(Error::NotPermitted);
        }
        if size > 0 {
            // Keep the bytes before `size`: they must be present before the file is cut.
            self.ensure_complete(ino)?;
        }
        self.truncate_local(ino, size)?;
        self.getattr(ino)
    }

    fn truncate_local(&self, ino: Ino, size: u64) -> Result<()> {
        let f = self.cache.open(ino)?;
        f.set_len(size)?;
        let store = self.store.lock();
        let mut e = store.get(ino)?.ok_or(Error::NotFound)?;
        e.size = size;
        e.complete = true;
        mark_content_changed(&mut e);
        // A writer may not be open (plain truncate(2)): schedule the upload anyway.
        e.upload_after_ns = Some(now_ns() + to_ns_duration(self.config.upload_delay));
        store.clear_chunks(ino)?;
        store.update(&e)?;
        Ok(())
    }

    pub fn set_mtime(&self, ino: Ino, mtime: SystemTime) -> Result<Attr> {
        let store = self.store.lock();
        let mut e = store.get(ino)?.ok_or(Error::NotFound)?;
        if e.is_virtual() {
            return Err(Error::NotPermitted);
        }
        e.mtime_ns = to_ns(mtime);
        store.update(&e)?;
        drop(store);
        self.getattr(ino)
    }

    // --- removing and renaming --------------------------------------------------------

    pub fn unlink(&self, parent: Ino, name: &str) -> Result<()> {
        let mut store = self.store.lock();
        let e = store.transaction(|s| {
            Self::writable_dir(s, parent)?;
            let e = s.child(parent, name)?.ok_or(Error::NotFound)?;
            if e.kind == Kind::Dir {
                return Err(Error::IsDir);
            }
            if let Some(rid) = &e.remote_id {
                s.add_tombstone(rid)?;
            }
            s.delete(e.ino)?;
            Ok(e)
        })?;
        drop(store);
        // Open descriptors keep their own handle to the cache file (POSIX semantics).
        self.cache.remove(e.ino)?;
        Ok(())
    }

    pub fn rmdir(&self, parent: Ino, name: &str) -> Result<()> {
        let mut store = self.store.lock();
        store.transaction(|s| {
            Self::writable_dir(s, parent)?;
            let e = s.child(parent, name)?.ok_or(Error::NotFound)?;
            if e.kind != Kind::Dir {
                return Err(Error::NotDir);
            }
            if Self::is_protected(e.ino) || e.parent == Some(SHARED_DRIVES_INO) {
                return Err(Error::NotPermitted);
            }
            if s.has_children(e.ino)? {
                return Err(Error::NotEmpty);
            }
            if let Some(rid) = &e.remote_id {
                s.add_tombstone(rid)?;
            }
            s.delete(e.ino)
        })
    }

    /// POSIX rename. When a file replaces another file that exists in the cloud (the way
    /// editors save: write a temporary file, then rename it over the original), the result
    /// keeps the cloud identity of the replaced file, so the save becomes a new revision of
    /// the same Drive file (sharing and version history preserved).
    pub fn rename(
        &self,
        parent: Ino,
        name: &str,
        new_parent: Ino,
        new_name: &str,
        no_replace: bool,
    ) -> Result<()> {
        if !validate_local_name(new_name) {
            return Err(Error::InvalidName);
        }
        // If a cloud file is about to replace another cloud file, its content will be
        // uploaded under the other file's identity: it must be fully local first.
        let pre = {
            let store = self.store.lock();
            match (
                store.child(parent, name)?,
                store.child(new_parent, new_name)?,
            ) {
                (Some(src), Some(dst))
                    if src.kind == Kind::File
                        && dst.kind == Kind::File
                        && dst.remote_id.is_some()
                        && !no_replace =>
                {
                    Some(src.ino)
                }
                _ => None,
            }
        };
        if let Some(ino) = pre {
            self.ensure_complete(ino)?;
        }
        let mut store = self.store.lock();
        let removed = store.transaction(|s| {
            Self::writable_dir(s, parent)?;
            let np = Self::writable_dir(s, new_parent)?;
            let mut src = s.child(parent, name)?.ok_or(Error::NotFound)?;
            if Self::is_protected(src.ino) {
                return Err(Error::NotPermitted);
            }
            if src.kind == Kind::Dir && Self::is_ancestor(s, src.ino, new_parent)? {
                return Err(Error::Invalid);
            }
            let mut removed = None;
            if let Some(dst) = s.child(new_parent, new_name)? {
                if dst.ino == src.ino {
                    return Ok(None);
                }
                if no_replace {
                    return Err(Error::Exists);
                }
                match (src.kind == Kind::Dir, dst.kind == Kind::Dir) {
                    (true, false) => return Err(Error::NotDir),
                    (false, true) => return Err(Error::IsDir),
                    (true, true) if s.has_children(dst.ino)? => return Err(Error::NotEmpty),
                    _ => {}
                }
                if src.kind == Kind::File && dst.kind == Kind::File && dst.remote_id.is_some() {
                    take_over_identity(s, &mut src, &dst)?;
                } else if let Some(rid) = &dst.remote_id {
                    s.add_tombstone(rid)?;
                }
                s.delete(dst.ino)?;
                removed = Some(dst.ino);
            }
            if src.remote_id.is_some() {
                src.meta_dirty = true;
            }
            if src.drive_id != np.drive_id && src.state == LocalState::LocalOnly {
                src.drive_id = np.drive_id;
            }
            src.parent = Some(new_parent);
            src.name = new_name.to_owned();
            s.update(&src)?;
            Ok(removed)
        })?;
        drop(store);
        if let Some(ino) = removed {
            self.cache.remove(ino)?;
        }
        Ok(())
    }

    fn is_ancestor(s: &Store, ancestor: Ino, mut ino: Ino) -> Result<bool> {
        loop {
            if ino == ancestor {
                return Ok(true);
            }
            match s.get(ino)?.and_then(|e| e.parent) {
                Some(p) => ino = p,
                None => return Ok(false),
            }
        }
    }

    // --- pinning and extended attributes ----------------------------------------------

    pub fn set_pinned(&self, ino: Ino, pinned: bool) -> Result<()> {
        let store = self.store.lock();
        let mut e = store.get(ino)?.ok_or(Error::NotFound)?;
        if e.ino == ROOT_INO || e.ino == SHARED_DRIVES_INO {
            return Err(Error::NotPermitted);
        }
        e.pinned = pinned;
        store.update(&e)
    }

    pub fn getxattr(&self, ino: Ino, name: &str) -> Result<Vec<u8>> {
        let e = self.entry(ino)?;
        let v = match name {
            XATTR_PINNED => {
                if self.is_pinned_effective(ino)? {
                    "1"
                } else {
                    "0"
                }
            }
            XATTR_STATE => {
                if e.error.is_some() {
                    "error"
                } else if e.has_local_changes() || e.meta_dirty {
                    "pending"
                } else if e.kind == Kind::File && e.complete {
                    "cached"
                } else {
                    "synced"
                }
            }
            XATTR_ID => e.remote_id.as_deref().ok_or(Error::NotFound)?,
            _ => return Err(Error::NotFound),
        };
        Ok(v.as_bytes().to_vec())
    }

    pub fn listxattr(&self) -> Vec<&'static str> {
        vec![XATTR_PINNED, XATTR_STATE, XATTR_ID]
    }

    pub fn setxattr(&self, ino: Ino, name: &str, value: &[u8]) -> Result<()> {
        match name {
            XATTR_PINNED => self.set_pinned(ino, matches!(value, b"1" | b"true" | b"yes")),
            _ => Err(Error::NotPermitted),
        }
    }

    pub fn removexattr(&self, ino: Ino, name: &str) -> Result<()> {
        match name {
            XATTR_PINNED => self.set_pinned(ino, false),
            _ => Err(Error::NotPermitted),
        }
    }

    // --- downloading ------------------------------------------------------------------

    fn download_lock(&self, ino: Ino) -> Arc<Mutex<()>> {
        self.download_locks.lock().entry(ino).or_default().clone()
    }

    /// Makes sure `[offset, offset+len)` (plus `extra` read-ahead) is in the cache.
    pub fn ensure_range(&self, ino: Ino, offset: u64, len: u64, extra: u64) -> Result<()> {
        let lock = self.download_lock(ino);
        let _guard = lock.lock();
        let e = self.entry(ino)?;
        if e.complete || e.has_local_changes() || e.size == 0 {
            return Ok(());
        }
        let cs = self.config.chunk_size;
        let first = offset / cs;
        let last_needed = (offset + len.max(1) - 1) / cs;
        let last = ((offset + len + extra).min(e.size).max(offset + 1) - 1) / cs;
        // Find maximal runs of missing chunks and fetch each run with one request.
        let missing: Vec<u64> = {
            let store = self.store.lock();
            let mut v = Vec::new();
            for idx in first..=last {
                if !store.has_chunk(ino, idx)? {
                    v.push(idx);
                } else if idx > last_needed {
                    break; // read-ahead stops at the first chunk already present
                }
            }
            v
        };
        for run in runs(&missing) {
            self.download_chunks(&e, run.0, run.1)?;
        }
        self.maybe_mark_complete(ino)?;
        Ok(())
    }

    /// Downloads the whole content if it is not cached yet (and verifies its MD5).
    pub fn ensure_complete(&self, ino: Ino) -> Result<()> {
        let e = self.entry(ino)?;
        if e.complete || e.has_local_changes() || e.kind != Kind::File {
            return Ok(());
        }
        if e.size == 0 {
            self.cache.create_sparse(ino, 0)?;
            return self.maybe_mark_complete(ino);
        }
        self.ensure_range(ino, 0, e.size, 0)?;
        if !self.entry(ino)?.complete {
            return Err(Error::Integrity("download incomplete".into()));
        }
        Ok(())
    }

    fn download_chunks(&self, e: &Entry, first: u64, last: u64) -> Result<()> {
        let rid = e.remote_id.as_deref().ok_or(Error::NotFound)?;
        let cs = self.config.chunk_size;
        let start = first * cs;
        let len = ((last + 1) * cs).min(e.size) - start;
        debug!(ino = e.ino, start, len, "download");
        let file = if self.cache.exists(e.ino) {
            self.cache.open(e.ino)?
        } else {
            self.cache.create_sparse(e.ino, e.size)?
        };
        if file.metadata()?.len() != e.size {
            file.set_len(e.size)?;
        }
        let mut w = OffsetWriter::new(&file, start);
        let got = self.remote.download_range(rid, start, len, &mut w)?;
        if got != len {
            return Err(Error::Integrity(format!("expected {len} bytes, got {got}")));
        }
        let store = self.store.lock();
        // The entry may have changed (new revision) while downloading: only record the
        // chunks if it is still the same revision.
        let now = store.get(e.ino)?.ok_or(Error::NotFound)?;
        if now.revision != e.revision || now.has_local_changes() {
            return Err(Error::remote(
                crate::error::RemoteErrorKind::Transient,
                "changed while downloading",
            ));
        }
        for idx in first..=last {
            store.add_chunk(e.ino, idx)?;
        }
        Ok(())
    }

    fn maybe_mark_complete(&self, ino: Ino) -> Result<()> {
        let (e, total) = {
            let store = self.store.lock();
            let e = store.get(ino)?.ok_or(Error::NotFound)?;
            let n_chunks = e.size.div_ceil(self.config.chunk_size);
            if e.complete || store.chunk_count(ino)? < n_chunks {
                return Ok(());
            }
            (e, n_chunks)
        };
        // Verify before trusting the content.
        if let Some(expected) = &e.md5 {
            let actual = crate::cache::md5_file(&self.cache.path(ino))?;
            if &actual != expected {
                warn!(ino, %expected, %actual, total, "MD5 mismatch after download; discarding cache");
                self.store.lock().clear_chunks(ino)?;
                self.cache.remove(ino)?;
                return Err(Error::Integrity(format!("MD5 mismatch for {}", e.name)));
            }
        }
        let store = self.store.lock();
        let mut cur = store.get(ino)?.ok_or(Error::NotFound)?;
        if cur.revision == e.revision {
            cur.complete = true;
            store.clear_chunks(ino)?;
            store.update(&cur)?;
        }
        Ok(())
    }

    /// Drops the cached content of a clean, unopened file. Returns bytes freed.
    pub fn evict(&self, ino: Ino) -> Result<u64> {
        if self.is_open(ino) || self.is_pinned_effective(ino)? {
            return Ok(0);
        }
        let lock = self.download_lock(ino);
        let _guard = lock.lock();
        let store = self.store.lock();
        let mut e = store.get(ino)?.ok_or(Error::NotFound)?;
        if e.has_local_changes() || e.kind != Kind::File {
            return Ok(0);
        }
        let freed = self.cache.disk_usage(ino);
        e.complete = false;
        store.clear_chunks(ino)?;
        store.update(&e)?;
        self.cache.remove(ino)?;
        Ok(freed)
    }
}

/// Marks content as changed locally (keeps the revision the edit started from).
fn mark_content_changed(e: &mut Entry) {
    if e.state == LocalState::Clean {
        e.state = if e.remote_id.is_some() {
            LocalState::Dirty
        } else {
            LocalState::LocalOnly
        };
        e.base_revision = e.revision.clone();
    }
    e.content_gen += 1;
    e.mtime_ns = now_ns();
    e.last_access_ns = e.mtime_ns;
    e.error = None;
}

/// `src` replaces `dst` (a cloud file): `src` inherits the cloud identity of `dst` and
/// its own cloud copy, if any, is deleted.
fn take_over_identity(s: &Store, src: &mut Entry, dst: &Entry) -> Result<()> {
    if let Some(old) = src.remote_id.take() {
        s.add_tombstone(&old)?;
    }
    // Free the unique remote_id before assigning it to `src`.
    let mut d = dst.clone();
    d.remote_id = None;
    s.update(&d)?;
    src.remote_id = dst.remote_id.clone();
    src.remote_parent = dst.remote_parent.clone();
    src.revision = dst.revision.clone();
    src.base_revision = if dst.state == LocalState::Dirty {
        dst.base_revision.clone()
    } else {
        dst.revision.clone()
    };
    src.md5 = None;
    src.state = LocalState::Dirty;
    src.content_gen += 1;
    src.pinned |= dst.pinned;
    src.drive_id = dst.drive_id.clone();
    src.can_edit = dst.can_edit;
    src.upload_after_ns.get_or_insert(now_ns());
    Ok(())
}

fn to_ns_duration(d: Duration) -> i64 {
    i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
}

/// Groups sorted indexes into inclusive runs of consecutive values.
fn runs(v: &[u64]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &i in v {
        match out.last_mut() {
            Some((_, end)) if *end + 1 == i => *end = i,
            _ => out.push((i, i)),
        }
    }
    out
}

fn read_full_at(f: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let n = f.read_at(&mut buf[done..], offset + done as u64)?;
        if n == 0 {
            break;
        }
        done += n;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::runs;

    #[test]
    fn runs_groups_consecutive() {
        assert_eq!(runs(&[1, 2, 3, 5, 7, 8]), vec![(1, 3), (5, 5), (7, 8)]);
        assert!(runs(&[]).is_empty());
    }
}
