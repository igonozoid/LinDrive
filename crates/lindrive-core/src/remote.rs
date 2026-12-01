//! Abstraction over the cloud storage. `lindrive-gdrive` implements it for Google Drive;
//! [`crate::fake::FakeDrive`] implements it in memory for tests.

use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use crate::error::Result;

pub const MIME_FOLDER: &str = "application/vnd.google-apps.folder";
pub const MIME_SHORTCUT: &str = "application/vnd.google-apps.shortcut";
pub const MIME_GOOGLE_PREFIX: &str = "application/vnd.google-apps.";

/// Metadata of one item as the cloud reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteItem {
    pub id: String,
    pub name: String,
    /// Parent folder IDs. Drive items have at most one parent nowadays.
    pub parents: Vec<String>,
    pub mime_type: String,
    /// Size in bytes; `None` for folders and Google Docs.
    pub size: Option<u64>,
    pub md5: Option<String>,
    /// Identifies the current content revision. For binary files this is Drive's
    /// `headRevisionId`; for Google Docs it is the `version` counter.
    pub revision: Option<String>,
    pub modified: SystemTime,
    pub trashed: bool,
    /// Shared drive the item belongs to, if any.
    pub drive_id: Option<String>,
    /// Target of a Drive shortcut.
    pub shortcut_target: Option<String>,
    /// Link that opens the item in the browser.
    pub web_view_link: Option<String>,
    pub can_edit: bool,
}

impl RemoteItem {
    pub fn is_folder(&self) -> bool {
        self.mime_type == MIME_FOLDER
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDrive {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub enum Change {
    /// The item was created or changed (it may also have been trashed: check `trashed`).
    Upsert(RemoteItem),
    /// The item was removed or is no longer accessible.
    Removed(String),
    /// A shared drive was added, renamed or removed (`None` name = removed).
    SharedDrive { id: String, name: Option<String> },
}

#[derive(Debug, Clone, Default)]
pub struct ChangePage {
    pub changes: Vec<Change>,
    /// Token for the next page of this batch, if there is one.
    pub next_page_token: Option<String>,
    /// Present on the last page: token to use for the next poll.
    pub new_start_token: Option<String>,
}

/// Operations LinDrive needs from the cloud. All methods are blocking: callers run them on
/// worker threads.
pub trait RemoteDrive: Send + Sync {
    /// Root folder of "My Drive".
    fn my_drive_root(&self) -> Result<RemoteItem>;
    fn list_shared_drives(&self) -> Result<Vec<SharedDrive>>;
    /// Every non-trashed item of My Drive (`drive_id = None`) or of a shared drive.
    /// May also return items shared with the user whose parents are not visible.
    fn list_all(&self, drive_id: Option<&str>) -> Result<Vec<RemoteItem>>;
    fn start_page_token(&self) -> Result<String>;
    fn changes(&self, page_token: &str) -> Result<ChangePage>;
    fn get(&self, id: &str) -> Result<RemoteItem>;
    /// Writes `len` bytes of the item's content starting at `offset` into `out` and returns
    /// how many bytes were written (fewer only at the end of the file).
    fn download_range(&self, id: &str, offset: u64, len: u64, out: &mut dyn Write) -> Result<u64>;
    fn create_folder(&self, parent_id: &str, name: &str) -> Result<RemoteItem>;
    fn create_file(
        &self,
        parent_id: &str,
        name: &str,
        content: &Path,
        modified: SystemTime,
    ) -> Result<RemoteItem>;
    /// Uploads a new revision of an existing file.
    fn update_content(&self, id: &str, content: &Path, modified: SystemTime) -> Result<RemoteItem>;
    /// Renames and/or moves an item. `new_parent` is `(old_parent_id, new_parent_id)`.
    fn update_metadata(
        &self,
        id: &str,
        new_name: Option<&str>,
        new_parent: Option<(&str, &str)>,
    ) -> Result<RemoteItem>;
    /// Moves the item to the trash (recoverable by the user for 30 days).
    fn trash(&self, id: &str) -> Result<()>;
}
