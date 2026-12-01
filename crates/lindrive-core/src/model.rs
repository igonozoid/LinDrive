//! Domain model: entries of the local tree and the rules for their names.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::remote::{MIME_FOLDER, MIME_GOOGLE_PREFIX, MIME_SHORTCUT, RemoteItem};

pub type Ino = u64;

/// Virtual root of the mount: contains [`MY_DRIVE_INO`] and [`SHARED_DRIVES_INO`].
pub const ROOT_INO: Ino = 1;
pub const MY_DRIVE_INO: Ino = 2;
pub const SHARED_DRIVES_INO: Ino = 3;
/// First inode number handed out to real entries.
pub const FIRST_DYNAMIC_INO: Ino = 16;

pub const MY_DRIVE_NAME: &str = "Meu Drive";
pub const SHARED_DRIVES_NAME: &str = "Drives compartilhados";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    /// Google Docs/Sheets/Slides...: shown as a small JSON file that opens the browser.
    GoogleDoc,
    /// Drive shortcut: shown as a symbolic link to its target.
    Shortcut,
}

impl Kind {
    pub fn as_i64(self) -> i64 {
        match self {
            Kind::Dir => 0,
            Kind::File => 1,
            Kind::GoogleDoc => 2,
            Kind::Shortcut => 3,
        }
    }

    pub fn from_i64(v: i64) -> Self {
        match v {
            0 => Kind::Dir,
            2 => Kind::GoogleDoc,
            3 => Kind::Shortcut,
            _ => Kind::File,
        }
    }

    pub fn from_mime(mime: &str) -> Self {
        if mime == MIME_FOLDER {
            Kind::Dir
        } else if mime == MIME_SHORTCUT {
            Kind::Shortcut
        } else if mime.starts_with(MIME_GOOGLE_PREFIX) {
            Kind::GoogleDoc
        } else {
            Kind::File
        }
    }
}

/// Local state of an entry's content and metadata relative to the cloud.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalState {
    /// Same as the cloud.
    Clean,
    /// Content changed locally and must be uploaded.
    Dirty,
    /// Exists only locally (not created in the cloud yet).
    LocalOnly,
}

impl LocalState {
    pub fn as_i64(self) -> i64 {
        match self {
            LocalState::Clean => 0,
            LocalState::Dirty => 1,
            LocalState::LocalOnly => 2,
        }
    }

    pub fn from_i64(v: i64) -> Self {
        match v {
            1 => LocalState::Dirty,
            2 => LocalState::LocalOnly,
            _ => LocalState::Clean,
        }
    }
}

/// One entry of the local tree (a row of the `entries` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub ino: Ino,
    /// `None` for the root and for items whose parent is not known (yet).
    pub parent: Option<Ino>,
    /// Name shown in the file system (already disambiguated and escaped).
    pub name: String,
    pub kind: Kind,
    pub remote_id: Option<String>,
    /// Parent ID last seen in the cloud.
    pub remote_parent: Option<String>,
    pub mime: String,
    pub size: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    pub md5: Option<String>,
    /// Latest revision known in the cloud.
    pub revision: Option<String>,
    /// Revision local edits started from (set while `Dirty`). Used to detect conflicts.
    pub base_revision: Option<String>,
    pub state: LocalState,
    /// Name or parent changed locally and must be pushed.
    pub meta_dirty: bool,
    /// Incremented on every local content change.
    pub content_gen: i64,
    /// Upload once this time (ns since epoch) has passed and no writer is open.
    pub upload_after_ns: Option<i64>,
    pub pinned: bool,
    /// The whole content is in the cache.
    pub complete: bool,
    pub last_access_ns: i64,
    pub drive_id: Option<String>,
    pub web_link: Option<String>,
    pub shortcut_target: Option<String>,
    pub can_edit: bool,
    /// Last synchronization error, shown to the user.
    pub error: Option<String>,
}

impl Entry {
    /// A new entry with neutral defaults.
    pub fn new(ino: Ino, parent: Option<Ino>, name: impl Into<String>, kind: Kind) -> Self {
        Self {
            ino,
            parent,
            name: name.into(),
            kind,
            remote_id: None,
            remote_parent: None,
            mime: String::new(),
            size: 0,
            mtime_ns: now_ns(),
            md5: None,
            revision: None,
            base_revision: None,
            state: LocalState::Clean,
            meta_dirty: false,
            content_gen: 0,
            upload_after_ns: None,
            pinned: false,
            complete: false,
            last_access_ns: 0,
            drive_id: None,
            web_link: None,
            shortcut_target: None,
            can_edit: true,
            error: None,
        }
    }

    pub fn is_virtual(&self) -> bool {
        matches!(self.ino, ROOT_INO | SHARED_DRIVES_INO)
    }

    /// Whether the content in the cache is authoritative (never re-downloaded).
    pub fn has_local_changes(&self) -> bool {
        self.state != LocalState::Clean
    }

    pub fn mtime(&self) -> SystemTime {
        from_ns(self.mtime_ns)
    }

    /// Content of the `.gdoc`-style link file of a Google Doc.
    pub fn google_doc_content(&self) -> Vec<u8> {
        let url = self.web_link.clone().unwrap_or_else(|| {
            format!(
                "https://drive.google.com/open?id={}",
                self.remote_id.as_deref().unwrap_or("")
            )
        });
        let value = serde_json::json!({
            "url": url,
            "doc_id": self.remote_id,
            "mime_type": self.mime,
        });
        let mut out = serde_json::to_vec_pretty(&value).unwrap_or_default();
        out.push(b'\n');
        out
    }
}

pub fn now_ns() -> i64 {
    to_ns(SystemTime::now())
}

pub fn to_ns(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX),
    }
}

pub fn from_ns(ns: i64) -> SystemTime {
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns.unsigned_abs())
    } else {
        UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
    }
}

/// Character used in place of `/`, which Drive allows in names and POSIX does not.
const SLASH_SUBSTITUTE: char = '\u{2215}';

/// Converts a Drive name to a name valid in the local file system.
pub fn local_name_from_remote(name: &str) -> String {
    let n = name
        .replace('/', &SLASH_SUBSTITUTE.to_string())
        .replace('\0', "");
    match n.as_str() {
        "" => "_".to_owned(),
        "." => "._".to_owned(),
        ".." => ".._".to_owned(),
        _ => n,
    }
}

/// Converts a local name back to the name stored in Drive.
pub fn remote_name_from_local(name: &str) -> String {
    name.replace(SLASH_SUBSTITUTE, "/")
}

/// Extension appended to Google Docs so desktop programs know how to open them.
pub fn google_doc_extension(mime: &str) -> &'static str {
    match mime.strip_prefix(MIME_GOOGLE_PREFIX).unwrap_or("") {
        "document" => ".gdoc",
        "spreadsheet" => ".gsheet",
        "presentation" => ".gslides",
        "drawing" => ".gdraw",
        "form" => ".gform",
        "map" => ".gmap",
        "site" => ".gsite",
        "script" => ".gscript",
        "jam" => ".gjam",
        _ => ".glink",
    }
}

/// Local display name of a remote item (before disambiguation).
pub fn display_name(item: &RemoteItem) -> String {
    let base = local_name_from_remote(&item.name);
    match Kind::from_mime(&item.mime_type) {
        Kind::GoogleDoc => format!("{base}{}", google_doc_extension(&item.mime_type)),
        _ => base,
    }
}

/// Variant `n` of a name that collides in its folder: `0` is the name itself, `1` inserts
/// a stable tag taken from the item ID before the extension, `n >= 2` adds a counter.
pub fn name_variant(name: &str, remote_id: &str, n: u32) -> String {
    let id_tag: String = remote_id.chars().take(8).collect();
    match n {
        0 => name.to_owned(),
        1 => disambiguated_name(name, &id_tag),
        _ => disambiguated_name(name, &format!("{id_tag}-{n}")),
    }
}

/// Inserts ` (tag)` before the extension.
pub fn disambiguated_name(name: &str, tag: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} ({tag}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} ({tag})"),
    }
}

/// Validates a name received from the local file system.
pub fn validate_local_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_round_trip() {
        let local = local_name_from_remote("a/b");
        assert!(!local.contains('/'));
        assert_eq!(remote_name_from_local(&local), "a/b");
    }

    #[test]
    fn special_names_are_never_dot_entries() {
        assert_eq!(local_name_from_remote(""), "_");
        assert_eq!(local_name_from_remote("."), "._");
        assert_eq!(local_name_from_remote(".."), ".._");
    }

    #[test]
    fn disambiguation_keeps_extension() {
        assert_eq!(
            name_variant("foto.png", "1234567890", 1),
            "foto (12345678).png"
        );
        assert_eq!(
            name_variant("foto.png", "1234567890", 2),
            "foto (12345678-2).png"
        );
        assert_eq!(name_variant("foto.png", "1234567890", 0), "foto.png");
        assert_eq!(disambiguated_name("README", "abc"), "README (abc)");
        assert_eq!(disambiguated_name(".bashrc", "abc"), ".bashrc (abc)");
    }

    #[test]
    fn time_round_trip() {
        let t = UNIX_EPOCH + Duration::new(1_700_000_000, 123);
        assert_eq!(from_ns(to_ns(t)), t);
    }
}
