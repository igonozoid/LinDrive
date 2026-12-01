//! Synchronization engine: applies cloud changes to the store and pushes local changes.
//!
//! Everything runs on one thread (see [`SyncEngine::run`]) so cloud changes and local
//! pushes never interleave. File system operations only touch the store and the cache.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tracing::{debug, info, warn};

use crate::error::{Error, RemoteErrorKind, Result};
use crate::model::{
    Entry, Ino, Kind, LocalState, MY_DRIVE_INO, SHARED_DRIVES_INO, display_name,
    google_doc_extension, local_name_from_remote, name_variant, now_ns, remote_name_from_local,
    to_ns,
};
use crate::remote::{Change, RemoteItem, SharedDrive};
use crate::store::Store;
use crate::vfs::Vfs;

const KV_CHANGES_TOKEN: &str = "changes_token";

#[derive(Debug, Clone)]
pub struct SyncConfig {
    pub poll_interval: Duration,
    /// Maximum size of the content cache (pinned and modified files are never evicted).
    pub cache_limit: u64,
    /// Wait before retrying a failed upload.
    pub retry_delay: Duration,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(15),
            cache_limit: 10 << 30,
            retry_delay: Duration::from_secs(30),
        }
    }
}

/// Snapshot of the engine state for the UI.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub online: bool,
    pub initial_load_done: bool,
    pub pending_items: u64,
    pub pending_deletions: u64,
    pub last_error: Option<String>,
    /// Paths with synchronization errors and the message.
    pub errors: Vec<(String, String)>,
    /// Files saved to the lost-and-found folder since start.
    pub lost_and_found: Vec<PathBuf>,
}

pub struct SyncEngine {
    vfs: Arc<Vfs>,
    config: SyncConfig,
    status: Mutex<Status>,
}

impl SyncEngine {
    pub fn new(vfs: Arc<Vfs>, config: SyncConfig) -> Self {
        Self {
            vfs,
            config,
            status: Mutex::new(Status::default()),
        }
    }

    pub fn vfs(&self) -> &Arc<Vfs> {
        &self.vfs
    }

    pub fn status(&self) -> Status {
        let mut st = self.status.lock().clone();
        if let Ok((p, t)) = self.vfs.with_store(|s| s.count_by_state()) {
            st.pending_items = p;
            st.pending_deletions = t;
        }
        if let Ok(list) = self.vfs.with_store(|s| s.with_errors()) {
            st.errors = list
                .into_iter()
                .map(|e| {
                    (
                        self.vfs.path_of(e.ino).unwrap_or_else(|_| e.name.clone()),
                        e.error.unwrap_or_default(),
                    )
                })
                .collect();
        }
        st
    }

    /// Runs until `stop` is set. Errors are recorded in [`Status`] and retried.
    pub fn run(&self, stop: &AtomicBool) {
        let mut last_poll: Option<Instant> = None;
        let mut last_maintenance = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let mut ok = true;
            if !self.status.lock().initial_load_done {
                ok &= self.record(self.initial_load());
            }
            if self.status.lock().initial_load_done {
                if last_poll.is_none_or(|t| t.elapsed() >= self.config.poll_interval) {
                    ok &= self.record(self.poll_remote().map(|_| ()));
                    last_poll = Some(Instant::now());
                }
                ok &= self.record(self.push_local().map(|_| ()));
                if last_maintenance.elapsed() >= Duration::from_secs(60) {
                    ok &= self.record(self.fetch_pinned());
                    ok &= self.record(self.evict_to_limit().map(|_| ()));
                    last_maintenance = Instant::now();
                }
            }
            self.status.lock().online = ok;
            std::thread::sleep(Duration::from_millis(if ok { 1000 } else { 5000 }));
        }
    }

    fn record(&self, r: Result<()>) -> bool {
        match r {
            Ok(()) => true,
            Err(e) => {
                warn!("sync: {e}");
                self.status.lock().last_error = Some(e.to_string());
                false
            }
        }
    }

    /// Triggers the next poll immediately (e.g. after the network comes back).
    pub fn force_maintenance(&self) -> Result<()> {
        self.fetch_pinned()?;
        self.evict_to_limit()?;
        Ok(())
    }

    // --- cloud → local ----------------------------------------------------------------

    /// Lists everything once (only on the first run; later runs use the changes feed).
    pub fn initial_load(&self) -> Result<()> {
        if self
            .vfs
            .with_store(|s| s.kv_get(KV_CHANGES_TOKEN))?
            .is_some()
        {
            self.status.lock().initial_load_done = true;
            return Ok(());
        }
        let remote = self.vfs.remote().clone();
        // Take the token first: changes made while listing are replayed afterwards.
        let token = remote.start_page_token()?;
        let root = remote.my_drive_root()?;
        let items = remote.list_all(None)?;
        let drives = remote.list_shared_drives()?;
        let mut drive_items = Vec::new();
        for d in &drives {
            drive_items.push((d.clone(), remote.list_all(Some(&d.id))?));
        }
        info!(
            my_drive = items.len(),
            shared_drives = drives.len(),
            "initial listing done"
        );
        self.vfs.with_store(|store| {
            store.transaction(|s| {
                let mut my = s.get(MY_DRIVE_INO)?.ok_or(Error::NotFound)?;
                my.remote_id = Some(root.id.clone());
                my.can_edit = true;
                s.update(&my)?;
                for item in &items {
                    apply_item(s, &self.vfs, item)?;
                }
                for (d, list) in &drive_items {
                    upsert_shared_drive(s, d)?;
                    for item in list {
                        apply_item(s, &self.vfs, item)?;
                    }
                }
                attach_orphans(s)?;
                s.kv_set(KV_CHANGES_TOKEN, &token)
            })
        })?;
        self.status.lock().initial_load_done = true;
        Ok(())
    }

    /// Applies all pending cloud changes. Returns how many were applied.
    pub fn poll_remote(&self) -> Result<usize> {
        let remote = self.vfs.remote().clone();
        let mut token = self
            .vfs
            .with_store(|s| s.kv_get(KV_CHANGES_TOKEN))?
            .ok_or(Error::NotFound)?;
        let mut applied = 0;
        loop {
            let page = remote.changes(&token)?;
            // New shared drives need a full listing (outside the store lock).
            let mut new_drives = Vec::new();
            for c in &page.changes {
                if let Change::SharedDrive {
                    id,
                    name: Some(name),
                } = c
                {
                    let known = self.vfs.with_store(|s| s.by_remote_id(id))?.is_some();
                    if !known {
                        new_drives.push((
                            SharedDrive {
                                id: id.clone(),
                                name: name.clone(),
                            },
                            remote.list_all(Some(id))?,
                        ));
                    }
                }
            }
            let next = page
                .next_page_token
                .clone()
                .or(page.new_start_token.clone())
                .ok_or(Error::Invalid)?;
            let removed_cache = self.vfs.with_store(|store| {
                store.transaction(|s| {
                    let mut drop_cache = Vec::new();
                    for (d, list) in &new_drives {
                        upsert_shared_drive(s, d)?;
                        for item in list {
                            drop_cache.extend(apply_item(s, &self.vfs, item)?);
                        }
                    }
                    for c in &page.changes {
                        drop_cache.extend(match c {
                            Change::Upsert(item) => apply_item(s, &self.vfs, item)?,
                            Change::Removed(id) => apply_removed(s, &self.vfs, id)?,
                            Change::SharedDrive {
                                id,
                                name: Some(name),
                            } => {
                                upsert_shared_drive(
                                    s,
                                    &SharedDrive {
                                        id: id.clone(),
                                        name: name.clone(),
                                    },
                                )?;
                                Vec::new()
                            }
                            Change::SharedDrive { id, name: None } => {
                                apply_removed(s, &self.vfs, id)?
                            }
                        });
                    }
                    attach_orphans(s)?;
                    s.kv_set(KV_CHANGES_TOKEN, &next)?;
                    Ok(drop_cache)
                })
            })?;
            for ino in removed_cache {
                self.vfs.cache().remove(ino)?;
            }
            applied += page.changes.len();
            token = next;
            if page.next_page_token.is_none() {
                break;
            }
        }
        if applied > 0 {
            debug!(applied, "cloud changes applied");
        }
        Ok(applied)
    }

    // --- local → cloud ----------------------------------------------------------------

    /// Pushes local changes: new folders, renames/moves, file contents, deletions.
    /// Returns the number of operations done.
    pub fn push_local(&self) -> Result<usize> {
        let mut done = 0;
        done += self.push_new_folders()?;
        done += self.push_metadata()?;
        done += self.push_contents()?;
        done += self.push_deletions()?;
        Ok(done)
    }

    fn push_new_folders(&self) -> Result<usize> {
        let mut done = 0;
        // Parents before children: repeat while progress is made.
        loop {
            let dirs: Vec<Entry> = self
                .vfs
                .with_store(|s| s.pending_content())?
                .into_iter()
                .filter(|e| e.kind == Kind::Dir && e.state == LocalState::LocalOnly)
                .collect();
            let mut progress = false;
            for d in dirs {
                let Some(parent_rid) = self.parent_remote_id(&d)? else {
                    continue;
                };
                let item = match self
                    .vfs
                    .remote()
                    .create_folder(&parent_rid, &remote_name_from_local(&d.name))
                {
                    Ok(i) => i,
                    Err(e) => {
                        self.set_error(d.ino, &e)?;
                        continue;
                    }
                };
                self.vfs.with_store(|s| {
                    let Some(mut cur) = s.get(d.ino)? else {
                        return Ok(());
                    };
                    cur.remote_id = Some(item.id.clone());
                    cur.remote_parent = item.parents.first().cloned();
                    cur.state = LocalState::Clean;
                    cur.error = None;
                    // Renamed while being created: push the new name later.
                    cur.meta_dirty = cur.name != d.name || cur.parent != d.parent;
                    s.update(&cur)
                })?;
                progress = true;
                done += 1;
            }
            if !progress {
                return Ok(done);
            }
        }
    }

    fn push_metadata(&self) -> Result<usize> {
        let mut done = 0;
        for e in self.vfs.with_store(|s| s.meta_dirty())? {
            let Some(rid) = e.remote_id.clone() else {
                continue;
            };
            let Some(parent_rid) = self.parent_remote_id(&e)? else {
                continue;
            };
            let name = remote_name_for(&e);
            let new_parent = match e.remote_parent.as_deref() {
                Some(old) if old != parent_rid => Some((old.to_owned(), parent_rid.clone())),
                None => Some((String::new(), parent_rid.clone())),
                _ => None,
            };
            let res = self.vfs.remote().update_metadata(
                &rid,
                Some(&name),
                new_parent.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
            );
            match res {
                Ok(item) => {
                    self.vfs.with_store(|s| {
                        let Some(mut cur) = s.get(e.ino)? else {
                            return Ok(());
                        };
                        cur.remote_parent = item.parents.first().cloned();
                        cur.meta_dirty = cur.name != e.name || cur.parent != e.parent;
                        cur.error = None;
                        s.update(&cur)
                    })?;
                    done += 1;
                }
                Err(err) => self.set_error(e.ino, &err)?,
            }
        }
        Ok(done)
    }

    fn push_contents(&self) -> Result<usize> {
        let now = now_ns();
        let mut done = 0;
        let files: Vec<Entry> = self
            .vfs
            .with_store(|s| s.pending_content())?
            .into_iter()
            .filter(|e| e.kind == Kind::File && e.upload_after_ns.is_none_or(|t| t <= now))
            .collect();
        for e in files {
            if self.vfs.has_writer(e.ino) {
                continue;
            }
            match self.upload_one(&e) {
                Ok(true) => done += 1,
                Ok(false) => {}
                Err(err) => self.handle_upload_error(&e, &err)?,
            }
        }
        Ok(done)
    }

    /// Uploads one file. Returns `false` if it had to be postponed.
    fn upload_one(&self, e: &Entry) -> Result<bool> {
        let Some(parent_rid) = self.parent_remote_id(e)? else {
            return Ok(false);
        };
        if !e.complete {
            return Err(Error::Integrity(format!(
                "{} is not complete in the cache",
                e.name
            )));
        }
        let generation = e.content_gen;
        let (snap, md5, size) = self.vfs.cache().snapshot(e.ino, generation)?;
        let result = self.upload_snapshot(e, &parent_rid, &snap, &md5, size);
        let _ = std::fs::remove_file(&snap);
        result?;
        Ok(true)
    }

    fn upload_snapshot(
        &self,
        e: &Entry,
        parent_rid: &str,
        snap: &std::path::Path,
        md5: &str,
        size: u64,
    ) -> Result<()> {
        let remote = self.vfs.remote().clone();
        let name = remote_name_for(e);
        let mtime = e.mtime();
        let item = match &e.remote_id {
            None => remote.create_file(parent_rid, &name, snap, mtime)?,
            Some(rid) => match remote.get(rid) {
                Err(Error::Remote {
                    kind: RemoteErrorKind::NotFound,
                    ..
                }) => {
                    // Deleted in the cloud meanwhile: keep the local work as a new file.
                    remote.create_file(parent_rid, &name, snap, mtime)?
                }
                Err(err) => return Err(err),
                Ok(cur) if cur.trashed => remote.create_file(parent_rid, &name, snap, mtime)?,
                Ok(cur) if cur.revision != e.base_revision && cur.md5.as_deref() != Some(md5) => {
                    return self.upload_conflict_copy(e, &cur, parent_rid, snap, md5);
                }
                Ok(_) => remote.update_content(rid, snap, mtime)?,
            },
        };
        verify_upload(&item, md5, size)?;
        self.vfs.with_store(|s| {
            let Some(mut cur) = s.get(e.ino)? else {
                // Deleted locally during the upload: delete the uploaded copy too.
                s.add_tombstone(&item.id)?;
                return Ok(());
            };
            cur.remote_id = Some(item.id.clone());
            if cur.state == LocalState::LocalOnly {
                cur.remote_parent = item.parents.first().cloned();
                cur.meta_dirty = cur.name != e.name || cur.parent != e.parent;
            }
            cur.revision = item.revision.clone();
            cur.error = None;
            if cur.content_gen == e.content_gen {
                cur.state = LocalState::Clean;
                cur.md5 = item.md5.clone();
                cur.base_revision = None;
                cur.upload_after_ns = None;
            } else {
                // Changed again during the upload: the new base is what we just sent.
                cur.state = LocalState::Dirty;
                cur.base_revision = item.revision.clone();
            }
            s.update(&cur)
        })?;
        info!(name = %e.name, size, "uploaded");
        Ok(())
    }

    /// The cloud copy changed since the local edit started: keep both. The local version is
    /// uploaded as a conflict copy and the original name keeps the cloud version.
    fn upload_conflict_copy(
        &self,
        e: &Entry,
        cloud: &RemoteItem,
        parent_rid: &str,
        snap: &std::path::Path,
        md5: &str,
    ) -> Result<()> {
        let name = conflict_name(&remote_name_for(e));
        warn!(file = %e.name, copy = %name, "conflict: cloud copy changed during local edit");
        let target_parent = cloud.parents.first().map_or(parent_rid, String::as_str);
        let item = self
            .vfs
            .remote()
            .create_file(target_parent, &name, snap, e.mtime())?;
        verify_upload(&item, md5, std::fs::metadata(snap)?.len())?;
        let still_editing = self.vfs.is_open(e.ino);
        let drop_cache = self.vfs.with_store(|store| {
            store.transaction(|s| {
                // The conflict copy becomes a regular entry (its content is in the cloud).
                apply_item(s, &self.vfs, &item)?;
                attach_orphans(s)?;
                let Some(mut cur) = s.get(e.ino)? else {
                    return Ok(false);
                };
                if cur.content_gen != e.content_gen || still_editing {
                    // Still being edited: the next upload is based on the current cloud copy.
                    cur.base_revision = cloud.revision.clone();
                    s.update(&cur)?;
                    return Ok(false);
                }
                cur.state = LocalState::Clean;
                cur.revision = cloud.revision.clone();
                cur.md5 = cloud.md5.clone();
                cur.size = cloud.size.unwrap_or(0);
                cur.mtime_ns = to_ns(cloud.modified);
                cur.base_revision = None;
                cur.upload_after_ns = None;
                cur.complete = false;
                s.clear_chunks(cur.ino)?;
                s.update(&cur)?;
                Ok(true)
            })
        })?;
        if drop_cache {
            self.vfs.cache().remove(e.ino)?;
        }
        Ok(())
    }

    fn handle_upload_error(&self, e: &Entry, err: &Error) -> Result<()> {
        let permanent = matches!(
            err,
            Error::Remote {
                kind: RemoteErrorKind::PermissionDenied | RemoteErrorKind::Permanent,
                ..
            }
        );
        if !permanent {
            self.set_error(e.ino, err)?;
            let retry =
                now_ns() + i64::try_from(self.config.retry_delay.as_nanos()).unwrap_or(i64::MAX);
            return self.vfs.with_store(|s| {
                if let Some(mut cur) = s.get(e.ino)? {
                    cur.upload_after_ns = Some(retry);
                    s.update(&cur)?;
                }
                Ok(())
            });
        }
        // The cloud refuses this content for good: preserve it, then return the entry to
        // the cloud state (or remove it, if it never existed there).
        let dest = self.save_to_lost_and_found(e)?;
        warn!(file = %e.name, saved = %dest.display(), "upload refused: {err}");
        self.status.lock().lost_and_found.push(dest);
        let remove = self.vfs.with_store(|s| {
            let Some(mut cur) = s.get(e.ino)? else {
                return Ok(false);
            };
            if cur.remote_id.is_none() {
                s.delete(cur.ino)?;
                return Ok(true);
            }
            cur.state = LocalState::Clean;
            cur.base_revision = None;
            cur.upload_after_ns = None;
            cur.complete = false;
            cur.error = Some(format!(
                "alteração recusada pela nuvem ({err}); cópia salva em perdidos e achados"
            ));
            s.clear_chunks(cur.ino)?;
            s.update(&cur)?;
            Ok(true)
        })?;
        if remove {
            self.vfs.cache().remove(e.ino)?;
        }
        Ok(())
    }

    fn save_to_lost_and_found(&self, e: &Entry) -> Result<PathBuf> {
        let rel = self.vfs.path_of(e.ino).unwrap_or_else(|_| e.name.clone());
        let dest = self.vfs.config().lost_and_found.join(format!(
            "{}-{}",
            now_ns(),
            rel.replace('/', "_")
        ));
        self.vfs.cache().copy_out(e.ino, &dest)?;
        Ok(dest)
    }

    fn push_deletions(&self) -> Result<usize> {
        let mut done = 0;
        for rid in self.vfs.with_store(|s| s.tombstones())? {
            // Never trash an item that is still in use locally (identity was taken over).
            if self.vfs.with_store(|s| s.by_remote_id(&rid))?.is_some() {
                self.vfs.with_store(|s| s.remove_tombstone(&rid))?;
                continue;
            }
            match self.vfs.remote().trash(&rid) {
                Ok(())
                | Err(Error::Remote {
                    kind: RemoteErrorKind::NotFound,
                    ..
                }) => {
                    self.vfs.with_store(|s| s.remove_tombstone(&rid))?;
                    done += 1;
                }
                Err(Error::Remote {
                    kind: RemoteErrorKind::PermissionDenied,
                    ..
                }) => {
                    warn!(id = %rid, "no permission to delete; it will reappear");
                    self.vfs.with_store(|s| s.remove_tombstone(&rid))?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }

    fn parent_remote_id(&self, e: &Entry) -> Result<Option<String>> {
        let Some(p) = e.parent else { return Ok(None) };
        Ok(self.vfs.with_store(|s| s.get(p))?.and_then(|p| p.remote_id))
    }

    fn set_error(&self, ino: Ino, err: &Error) -> Result<()> {
        warn!(ino, "sync error: {err}");
        self.vfs.with_store(|s| {
            if let Some(mut cur) = s.get(ino)? {
                cur.error = Some(err.to_string());
                s.update(&cur)?;
            }
            Ok(())
        })
    }

    // --- offline files and cache size -------------------------------------------------

    /// Downloads every pinned file (and everything inside pinned folders).
    pub fn fetch_pinned(&self) -> Result<()> {
        let mut stack: Vec<Ino> = self
            .vfs
            .with_store(|s| s.pinned())?
            .into_iter()
            .map(|e| e.ino)
            .collect();
        while let Some(ino) = stack.pop() {
            let e = self.vfs.entry(ino)?;
            match e.kind {
                Kind::Dir => stack.extend(
                    self.vfs
                        .with_store(|s| s.children(ino))?
                        .into_iter()
                        .map(|c| c.ino),
                ),
                Kind::File if !e.complete && !e.has_local_changes() => {
                    if let Err(err) = self.vfs.ensure_complete(ino) {
                        self.set_error(ino, &err)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Evicts least recently used content until the cache is under its limit.
    pub fn evict_to_limit(&self) -> Result<u64> {
        let candidates = self.vfs.with_store(|s| s.eviction_candidates())?;
        let mut usage: u64 = candidates
            .iter()
            .map(|e| self.vfs.cache().disk_usage(e.ino))
            .sum();
        let mut freed = 0;
        for e in candidates {
            if usage <= self.config.cache_limit {
                break;
            }
            let n = self.vfs.evict(e.ino)?;
            usage = usage.saturating_sub(n);
            freed += n;
        }
        Ok(freed)
    }
}

fn verify_upload(item: &RemoteItem, md5: &str, size: u64) -> Result<()> {
    if let Some(remote_md5) = &item.md5 {
        if remote_md5 != md5 {
            return Err(Error::Integrity(format!(
                "uploaded MD5 {remote_md5} differs from local {md5}"
            )));
        }
    }
    if let Some(remote_size) = item.size {
        if remote_size != size {
            return Err(Error::Integrity(format!(
                "uploaded size {remote_size} differs from local {size}"
            )));
        }
    }
    Ok(())
}

/// Name to send to the cloud for a local entry.
fn remote_name_for(e: &Entry) -> String {
    let mut name = e.name.as_str();
    if e.kind == Kind::GoogleDoc {
        name = name
            .strip_suffix(google_doc_extension(&e.mime))
            .unwrap_or(name);
    }
    remote_name_from_local(name)
}

/// `relatório.odt` → `relatório (conflito LinDrive 2026-11-30 2215).odt` (UTC).
pub fn conflict_name(name: &str) -> String {
    let secs = now_ns() / 1_000_000_000;
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let sod = secs.rem_euclid(86_400);
    let tag = format!(
        "conflito LinDrive {y:04}-{mo:02}-{d:02} {:02}{:02}",
        sod / 3600,
        (sod % 3600) / 60
    );
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} ({tag}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} ({tag})"),
    }
}

/// Days since 1970-01-01 → (year, month, day). Algorithm by Howard Hinnant.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn upsert_shared_drive(s: &Store, d: &SharedDrive) -> Result<()> {
    let name = local_name_from_remote(&d.name);
    if let Some(mut e) = s.by_remote_id(&d.id)? {
        if e.name != name {
            e.name = unique_name(s, Some(SHARED_DRIVES_INO), &name, &d.id, e.ino)?;
            s.update(&e)?;
        }
        return Ok(());
    }
    let mut e = Entry::new(s.alloc_ino()?, Some(SHARED_DRIVES_INO), "", Kind::Dir);
    e.name = unique_name(s, Some(SHARED_DRIVES_INO), &name, &d.id, e.ino)?;
    e.remote_id = Some(d.id.clone());
    e.drive_id = Some(d.id.clone());
    e.complete = true;
    s.insert(&e)
}

/// A free name in `parent`: `desired`, or a disambiguated variant.
fn unique_name(
    s: &Store,
    parent: Option<Ino>,
    desired: &str,
    remote_id: &str,
    self_ino: Ino,
) -> Result<String> {
    let Some(p) = parent else {
        return Ok(desired.to_owned());
    };
    for n in 0..u32::MAX {
        let name = name_variant(desired, remote_id, n);
        if s.child(p, &name)?.is_none_or(|c| c.ino == self_ino) {
            return Ok(name);
        }
    }
    Err(Error::Exists)
}

/// Whether `name` is one of the names [`unique_name`] can produce for `desired`.
fn is_variant(name: &str, desired: &str, remote_id: &str) -> bool {
    name == desired
        || name == name_variant(desired, remote_id, 1)
        || (2..64).any(|n| name == name_variant(desired, remote_id, n))
}

/// Applies one cloud item to the store. Returns inodes whose cache files must be deleted.
fn apply_item(s: &Store, vfs: &Vfs, item: &RemoteItem) -> Result<Vec<Ino>> {
    if item.trashed {
        return apply_removed(s, vfs, &item.id);
    }
    let parent_rid = item.parents.first().cloned();
    let parent_ino = match &parent_rid {
        Some(p) => s.by_remote_id(p)?.map(|e| e.ino),
        None => None,
    };
    let desired = display_name(item);
    let kind = Kind::from_mime(&item.mime_type);
    let mut drop_cache = Vec::new();
    let mut e = match s.by_remote_id(&item.id)? {
        Some(e) => e,
        None => {
            let mut e = Entry::new(s.alloc_ino()?, None, "", kind);
            e.remote_id = Some(item.id.clone());
            e.name = unique_name(s, parent_ino, &desired, &item.id, e.ino)?;
            e.parent = parent_ino;
            e.complete = kind == Kind::Dir;
            s.insert(&e)?;
            e
        }
    };
    if !e.meta_dirty {
        if e.parent != parent_ino || !is_variant(&e.name, &desired, &item.id) {
            e.name = unique_name(s, parent_ino, &desired, &item.id, e.ino)?;
            e.parent = parent_ino;
        }
    }
    e.remote_parent = parent_rid;
    if !e.has_local_changes() {
        if kind == Kind::File
            && e.revision != item.revision
            && (e.complete || s.chunk_count(e.ino)? > 0)
        {
            e.complete = false;
            s.clear_chunks(e.ino)?;
            drop_cache.push(e.ino);
        }
        e.size = item.size.unwrap_or(0);
        e.mtime_ns = to_ns(item.modified);
        e.md5 = item.md5.clone();
    }
    e.revision = item.revision.clone();
    e.kind = kind;
    e.mime = item.mime_type.clone();
    e.drive_id = item.drive_id.clone();
    e.web_link = item.web_view_link.clone();
    e.shortcut_target = item.shortcut_target.clone();
    e.can_edit = item.can_edit;
    s.update(&e)?;
    Ok(drop_cache)
}

/// The item is gone from the cloud. Local work is never lost: a modified file becomes
/// local-only (it will be uploaded again); modified files inside a removed folder are
/// copied to the lost-and-found folder.
fn apply_removed(s: &Store, vfs: &Vfs, id: &str) -> Result<Vec<Ino>> {
    let Some(mut e) = s.by_remote_id(id)? else {
        return Ok(Vec::new());
    };
    if e.ino == MY_DRIVE_INO {
        return Ok(Vec::new());
    }
    if e.kind == Kind::File && e.has_local_changes() {
        e.remote_id = None;
        e.remote_parent = None;
        e.revision = None;
        e.base_revision = None;
        e.state = LocalState::LocalOnly;
        e.meta_dirty = false;
        s.update(&e)?;
        return Ok(Vec::new());
    }
    let mut removed = Vec::new();
    let mut stack = vec![e.ino];
    let mut subtree = Vec::new();
    while let Some(ino) = stack.pop() {
        subtree.push(ino);
        stack.extend(s.children(ino)?.into_iter().map(|c| c.ino));
    }
    for ino in subtree.into_iter().rev() {
        let Some(c) = s.get(ino)? else { continue };
        if c.kind == Kind::File && c.has_local_changes() {
            let dest = vfs
                .config()
                .lost_and_found
                .join(format!("{}-{}", now_ns(), c.name));
            vfs.cache().copy_out(ino, &dest)?;
            warn!(file = %c.name, saved = %dest.display(), "folder deleted in the cloud; local changes preserved");
        }
        s.delete(ino)?;
        removed.push(ino);
    }
    Ok(removed)
}

fn attach_orphans(s: &Store) -> Result<()> {
    for (mut e, parent) in s.attachable_orphans()? {
        let desired = e.name.clone();
        let rid = e.remote_id.clone().unwrap_or_default();
        e.name = unique_name(s, Some(parent), &desired, &rid, e.ino)?;
        e.parent = Some(parent);
        s.update(&e)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_513), (2026, 3, 1));
    }

    #[test]
    fn conflict_name_keeps_extension() {
        let n = conflict_name("desenho.svg");
        assert!(n.starts_with("desenho (conflito LinDrive "), "{n}");
        assert!(n.ends_with(").svg"), "{n}");
    }
}
