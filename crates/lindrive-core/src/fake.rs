//! In-memory [`RemoteDrive`] used by tests. It mimics the parts of Drive behaviour LinDrive
//! depends on (IDs, revisions, MD5, changes feed, trash) and can inject failures.
//! Methods prefixed with `ext_` simulate another client changing the cloud.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use md5::{Digest, Md5};
use parking_lot::Mutex;

use crate::error::{Error, RemoteErrorKind, Result};
use crate::remote::{Change, ChangePage, MIME_FOLDER, RemoteDrive, RemoteItem, SharedDrive};

pub const FAKE_ROOT_ID: &str = "root-id";
const PAGE_SIZE: usize = 50;

#[derive(Default)]
struct State {
    items: BTreeMap<String, RemoteItem>,
    content: BTreeMap<String, Vec<u8>>,
    drives: Vec<SharedDrive>,
    changes: Vec<Change>,
    next_id: u64,
    next_rev: u64,
    failures: VecDeque<(String, RemoteErrorKind)>,
    calls: Vec<String>,
    downloaded_bytes: u64,
}

pub struct FakeDrive {
    st: Mutex<State>,
}

impl Default for FakeDrive {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDrive {
    pub fn new() -> Self {
        let mut st = State::default();
        st.items.insert(
            FAKE_ROOT_ID.into(),
            folder(FAKE_ROOT_ID, "My Drive", None, None),
        );
        Self { st: Mutex::new(st) }
    }

    /// The next call of `method` fails with `kind` (calls are matched in order).
    pub fn fail_next(&self, method: &str, kind: RemoteErrorKind) {
        self.st.lock().failures.push_back((method.into(), kind));
    }

    /// Names of the methods called so far.
    pub fn calls(&self) -> Vec<String> {
        self.st.lock().calls.clone()
    }

    pub fn clear_calls(&self) {
        self.st.lock().calls.clear();
    }

    pub fn downloaded_bytes(&self) -> u64 {
        self.st.lock().downloaded_bytes
    }

    pub fn content(&self, id: &str) -> Option<Vec<u8>> {
        self.st.lock().content.get(id).cloned()
    }

    pub fn item(&self, id: &str) -> Option<RemoteItem> {
        self.st.lock().items.get(id).cloned()
    }

    /// Non-trashed children of a folder.
    pub fn children(&self, parent: &str) -> Vec<RemoteItem> {
        self.st
            .lock()
            .items
            .values()
            .filter(|i| !i.trashed && i.parents.first().map(String::as_str) == Some(parent))
            .cloned()
            .collect()
    }

    /// Finds a non-trashed child by name.
    pub fn find(&self, parent: &str, name: &str) -> Option<RemoteItem> {
        self.children(parent).into_iter().find(|i| i.name == name)
    }

    // --- simulated changes by another client -------------------------------------------

    pub fn ext_create_folder(&self, parent: &str, name: &str) -> RemoteItem {
        let mut st = self.st.lock();
        let id = new_id(&mut st);
        let drive = st.items.get(parent).and_then(|p| p.drive_id.clone());
        let item = folder(&id, name, Some(parent), drive);
        publish(&mut st, item.clone());
        item
    }

    pub fn ext_create_file(&self, parent: &str, name: &str, data: &[u8]) -> RemoteItem {
        let mut st = self.st.lock();
        create(
            &mut st,
            parent,
            name,
            data.to_vec(),
            "application/octet-stream",
        )
    }

    pub fn ext_create_google_doc(&self, parent: &str, name: &str) -> RemoteItem {
        let mut st = self.st.lock();
        let item = create(
            &mut st,
            parent,
            name,
            Vec::new(),
            "application/vnd.google-apps.document",
        );
        let mut i = item.clone();
        i.size = None;
        i.md5 = None;
        i.web_view_link = Some(format!("https://docs.google.com/document/d/{}/edit", i.id));
        publish(&mut st, i.clone());
        i
    }

    pub fn ext_update(&self, id: &str, data: &[u8]) {
        let mut st = self.st.lock();
        set_content(&mut st, id, data.to_vec()).expect("item exists");
    }

    pub fn ext_rename(&self, id: &str, name: &str) {
        let mut st = self.st.lock();
        let mut item = st.items.get(id).cloned().expect("item exists");
        item.name = name.into();
        publish(&mut st, item);
    }

    pub fn ext_trash(&self, id: &str) {
        let mut st = self.st.lock();
        trash_rec(&mut st, id);
    }

    pub fn ext_add_shared_drive(&self, name: &str) -> SharedDrive {
        let mut st = self.st.lock();
        let id = format!("drive-{}", new_id(&mut st));
        let d = SharedDrive {
            id: id.clone(),
            name: name.into(),
        };
        st.drives.push(d.clone());
        st.items
            .insert(id.clone(), folder(&id, name, None, Some(id.clone())));
        st.changes.push(Change::SharedDrive {
            id,
            name: Some(name.into()),
        });
        d
    }

    fn enter(&self, method: &str) -> Result<()> {
        let mut st = self.st.lock();
        st.calls.push(method.to_owned());
        if st.failures.front().is_some_and(|(m, _)| m == method) {
            let (_, kind) = st.failures.pop_front().expect("checked");
            return Err(Error::remote(kind, format!("injected failure in {method}")));
        }
        Ok(())
    }
}

fn folder(id: &str, name: &str, parent: Option<&str>, drive_id: Option<String>) -> RemoteItem {
    RemoteItem {
        id: id.into(),
        name: name.into(),
        parents: parent.map(|p| vec![p.to_owned()]).unwrap_or_default(),
        mime_type: MIME_FOLDER.into(),
        size: None,
        md5: None,
        revision: None,
        modified: SystemTime::now(),
        trashed: false,
        drive_id,
        shortcut_target: None,
        web_view_link: None,
        can_edit: true,
    }
}

fn new_id(st: &mut State) -> String {
    st.next_id += 1;
    format!("id{:06}", st.next_id)
}

fn md5_hex(data: &[u8]) -> String {
    hex::encode(Md5::digest(data))
}

fn publish(st: &mut State, item: RemoteItem) {
    st.items.insert(item.id.clone(), item.clone());
    st.changes.push(Change::Upsert(item));
}

fn create(st: &mut State, parent: &str, name: &str, data: Vec<u8>, mime: &str) -> RemoteItem {
    let id = new_id(st);
    st.next_rev += 1;
    let drive_id = st.items.get(parent).and_then(|p| p.drive_id.clone());
    let item = RemoteItem {
        id: id.clone(),
        name: name.into(),
        parents: vec![parent.to_owned()],
        mime_type: mime.into(),
        size: Some(data.len() as u64),
        md5: Some(md5_hex(&data)),
        revision: Some(format!("rev{}", st.next_rev)),
        modified: SystemTime::now(),
        trashed: false,
        drive_id,
        shortcut_target: None,
        web_view_link: None,
        can_edit: true,
    };
    st.content.insert(id, data);
    publish(st, item.clone());
    item
}

fn set_content(st: &mut State, id: &str, data: Vec<u8>) -> Result<RemoteItem> {
    let mut item = st
        .items
        .get(id)
        .cloned()
        .ok_or_else(|| Error::remote(RemoteErrorKind::NotFound, id))?;
    st.next_rev += 1;
    item.size = Some(data.len() as u64);
    item.md5 = Some(md5_hex(&data));
    item.revision = Some(format!("rev{}", st.next_rev));
    item.modified = SystemTime::now();
    st.content.insert(id.to_owned(), data);
    publish(st, item.clone());
    Ok(item)
}

fn trash_rec(st: &mut State, id: &str) {
    if let Some(mut item) = st.items.get(id).cloned() {
        item.trashed = true;
        publish(st, item);
    }
}

fn not_found(id: &str) -> Error {
    Error::remote(RemoteErrorKind::NotFound, format!("{id} not found"))
}

impl RemoteDrive for FakeDrive {
    fn my_drive_root(&self) -> Result<RemoteItem> {
        self.enter("my_drive_root")?;
        Ok(self.st.lock().items[FAKE_ROOT_ID].clone())
    }

    fn list_shared_drives(&self) -> Result<Vec<SharedDrive>> {
        self.enter("list_shared_drives")?;
        Ok(self.st.lock().drives.clone())
    }

    fn list_all(&self, drive_id: Option<&str>) -> Result<Vec<RemoteItem>> {
        self.enter("list_all")?;
        let st = self.st.lock();
        Ok(st
            .items
            .values()
            .filter(|i| {
                !i.trashed
                    && i.id != FAKE_ROOT_ID
                    && i.drive_id.as_deref() == drive_id
                    && Some(i.id.as_str()) != drive_id
            })
            .cloned()
            .collect())
    }

    fn start_page_token(&self) -> Result<String> {
        self.enter("start_page_token")?;
        Ok(self.st.lock().changes.len().to_string())
    }

    fn changes(&self, page_token: &str) -> Result<ChangePage> {
        self.enter("changes")?;
        let st = self.st.lock();
        let start: usize = page_token.parse().map_err(|_| Error::Invalid)?;
        let end = (start + PAGE_SIZE).min(st.changes.len());
        let changes = st.changes[start.min(end)..end].to_vec();
        let more = end < st.changes.len();
        Ok(ChangePage {
            changes,
            next_page_token: more.then(|| end.to_string()),
            new_start_token: (!more).then(|| end.to_string()),
        })
    }

    fn get(&self, id: &str) -> Result<RemoteItem> {
        self.enter("get")?;
        self.st
            .lock()
            .items
            .get(id)
            .cloned()
            .ok_or_else(|| not_found(id))
    }

    fn download_range(&self, id: &str, offset: u64, len: u64, out: &mut dyn Write) -> Result<u64> {
        self.enter("download_range")?;
        let data = {
            let mut st = self.st.lock();
            let data = st.content.get(id).cloned().ok_or_else(|| not_found(id))?;
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(data.len());
            let end = start
                .saturating_add(usize::try_from(len).unwrap_or(usize::MAX))
                .min(data.len());
            st.downloaded_bytes += (end - start) as u64;
            data[start..end].to_vec()
        };
        out.write_all(&data)?;
        Ok(data.len() as u64)
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<RemoteItem> {
        self.enter("create_folder")?;
        let mut st = self.st.lock();
        if !st.items.contains_key(parent_id) {
            return Err(not_found(parent_id));
        }
        let id = new_id(&mut st);
        let drive = st.items.get(parent_id).and_then(|p| p.drive_id.clone());
        let item = folder(&id, name, Some(parent_id), drive);
        publish(&mut st, item.clone());
        Ok(item)
    }

    fn create_file(
        &self,
        parent_id: &str,
        name: &str,
        content: &Path,
        _modified: SystemTime,
    ) -> Result<RemoteItem> {
        self.enter("create_file")?;
        let data = std::fs::read(content)?;
        let mut st = self.st.lock();
        if !st.items.contains_key(parent_id) {
            return Err(not_found(parent_id));
        }
        Ok(create(
            &mut st,
            parent_id,
            name,
            data,
            "application/octet-stream",
        ))
    }

    fn update_content(
        &self,
        id: &str,
        content: &Path,
        _modified: SystemTime,
    ) -> Result<RemoteItem> {
        self.enter("update_content")?;
        let data = std::fs::read(content)?;
        set_content(&mut self.st.lock(), id, data)
    }

    fn update_metadata(
        &self,
        id: &str,
        new_name: Option<&str>,
        new_parent: Option<(&str, &str)>,
    ) -> Result<RemoteItem> {
        self.enter("update_metadata")?;
        let mut st = self.st.lock();
        let mut item = st.items.get(id).cloned().ok_or_else(|| not_found(id))?;
        if let Some(n) = new_name {
            item.name = n.into();
        }
        if let Some((_, to)) = new_parent {
            if !st.items.contains_key(to) {
                return Err(not_found(to));
            }
            item.parents = vec![to.to_owned()];
        }
        publish(&mut st, item.clone());
        Ok(item)
    }

    fn trash(&self, id: &str) -> Result<()> {
        self.enter("trash")?;
        let mut st = self.st.lock();
        if !st.items.contains_key(id) {
            return Err(not_found(id));
        }
        trash_rec(&mut st, id);
        Ok(())
    }
}
