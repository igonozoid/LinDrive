//! [`RemoteDrive`] over the public Google Drive API v3.
//! Reference: <https://developers.google.com/workspace/drive/api/reference/rest/v3>

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

use lindrive_core::RemoteErrorKind as K;
use lindrive_core::remote::{
    Change, ChangePage, MIME_FOLDER, RemoteDrive, RemoteItem, SharedDrive,
};
use lindrive_core::{Error, Result};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tracing::{debug, warn};
use ureq::http::Response;
use ureq::{Agent, Body};

use crate::Endpoints;
use crate::auth::TokenSource;

const FILE_FIELDS: &str = "id,name,parents,mimeType,size,md5Checksum,headRevisionId,version,modifiedTime,trashed,\
    driveId,shortcutDetails(targetId),webViewLink,capabilities(canEdit)";
const PAGE_SIZE: &str = "1000";
const MAX_JSON: u64 = 256 << 20;
/// Attempts for requests that fail with a transient error (rate limit, 5xx, network).
const ATTEMPTS: u32 = 4;

pub(crate) fn new_agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(120)))
        .user_agent(concat!("LinDrive/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiFile {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(default)]
    mime_type: String,
    size: Option<String>,
    md5_checksum: Option<String>,
    head_revision_id: Option<String>,
    version: Option<String>,
    modified_time: Option<String>,
    #[serde(default)]
    trashed: bool,
    drive_id: Option<String>,
    shortcut_details: Option<ShortcutDetails>,
    web_view_link: Option<String>,
    capabilities: Option<Capabilities>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShortcutDetails {
    target_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    can_edit: Option<bool>,
}

impl From<ApiFile> for RemoteItem {
    fn from(f: ApiFile) -> Self {
        let modified = f
            .modified_time
            .as_deref()
            .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
            .map_or(SystemTime::UNIX_EPOCH, SystemTime::from);
        RemoteItem {
            id: f.id,
            name: f.name,
            parents: f.parents,
            size: f.size.and_then(|s| s.parse().ok()),
            md5: f.md5_checksum,
            // Binary files have revisions; Google Docs only a version counter.
            revision: f.head_revision_id.or(f.version),
            modified,
            trashed: f.trashed,
            drive_id: f.drive_id,
            shortcut_target: f.shortcut_details.and_then(|s| s.target_id),
            web_view_link: f.web_view_link,
            can_edit: f.capabilities.and_then(|c| c.can_edit).unwrap_or(true),
            mime_type: f.mime_type,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileList {
    next_page_token: Option<String>,
    #[serde(default)]
    files: Vec<ApiFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveList {
    next_page_token: Option<String>,
    #[serde(default)]
    drives: Vec<ApiDrive>,
}

#[derive(Deserialize)]
struct ApiDrive {
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiChangeList {
    next_page_token: Option<String>,
    new_start_page_token: Option<String>,
    #[serde(default)]
    changes: Vec<ApiChange>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiChange {
    change_type: Option<String>,
    #[serde(default)]
    removed: bool,
    file_id: Option<String>,
    file: Option<ApiFile>,
    drive_id: Option<String>,
    drive: Option<ApiDrive>,
}

fn rfc3339(t: SystemTime) -> String {
    OffsetDateTime::from(t).format(&Rfc3339).unwrap_or_default()
}

/// Maps an HTTP error response to a core error.
fn status_error(status: u16, body: &str) -> Error {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let reason = v["error"]["errors"][0]["reason"].as_str().unwrap_or("");
    let message = v["error"]["message"]
        .as_str()
        .map_or_else(|| body.chars().take(300).collect(), str::to_owned);
    let kind = match (status, reason) {
        (403, "rateLimitExceeded" | "userRateLimitExceeded" | "sharingRateLimitExceeded") => {
            K::Transient
        }
        (403, "storageQuotaExceeded") => K::QuotaExceeded,
        (401 | 403, _) => K::PermissionDenied,
        (404, _) => K::NotFound,
        (408 | 429 | 500..=599, _) => K::Transient,
        _ => K::Permanent,
    };
    Error::remote(kind, format!("HTTP {status} {reason}: {message}"))
}

pub struct DriveClient {
    endpoints: Endpoints,
    tokens: TokenSource,
    agent: Agent,
}

impl DriveClient {
    pub fn new(endpoints: Endpoints, tokens: TokenSource) -> Self {
        Self {
            endpoints,
            tokens,
            agent: new_agent(),
        }
    }

    fn api(&self, path: &str) -> String {
        format!("{}/{path}", self.endpoints.api_base)
    }

    /// Sends a request (built by `make` with a fresh access token), refreshing the token once
    /// on 401 and retrying transient failures with exponential back-off.
    fn call(
        &self,
        what: &str,
        make: &dyn Fn(&Agent, &str) -> std::result::Result<Response<Body>, ureq::Error>,
    ) -> Result<Response<Body>> {
        let mut refreshed = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let token = self.tokens.access_token()?;
            let err = match make(&self.agent, &token) {
                Ok(resp) if resp.status().is_success() || resp.status().as_u16() == 308 => {
                    return Ok(resp);
                }
                Ok(mut resp) => {
                    let status = resp.status().as_u16();
                    let body = resp.body_mut().read_to_string().unwrap_or_default();
                    if status == 401 && !refreshed {
                        self.tokens.invalidate();
                        refreshed = true;
                        attempt -= 1;
                        continue;
                    }
                    status_error(status, &body)
                }
                Err(e) => Error::remote(K::Transient, format!("{what}: {e}")),
            };
            if !err.is_transient() || attempt >= ATTEMPTS {
                return Err(err);
            }
            let wait = Duration::from_millis(500 * 2u64.pow(attempt));
            warn!(%what, ?wait, "retrying after: {err}");
            std::thread::sleep(wait);
        }
    }

    fn get_json<T: DeserializeOwned>(
        &self,
        what: &str,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let url = self.api(path);
        let resp = self.call(what, &|a, tok| {
            let mut r = a.get(&url).header("Authorization", format!("Bearer {tok}"));
            for (k, v) in query {
                r = r.query(*k, *v);
            }
            r.call()
        })?;
        read_json(resp)
    }

    fn send_json<T: DeserializeOwned>(
        &self,
        what: &str,
        method: &str,
        url: &str,
        query: &[(&str, &str)],
        body: &Value,
    ) -> Result<T> {
        let resp = self.call(what, &|a, tok| {
            let mut r = match method {
                "POST" => a.post(url),
                _ => a.patch(url),
            }
            .header("Authorization", format!("Bearer {tok}"));
            for (k, v) in query {
                r = r.query(*k, *v);
            }
            r.send_json(body)
        })?;
        read_json(resp)
    }

    fn list_files(&self, extra: &[(&str, &str)]) -> Result<Vec<RemoteItem>> {
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut q: Vec<(&str, &str)> = vec![
                ("q", "trashed = false"),
                ("fields", &fields),
                ("pageSize", PAGE_SIZE),
            ];
            q.extend_from_slice(extra);
            if let Some(p) = &page {
                q.push(("pageToken", p));
            }
            let list: FileList = self.get_json("files.list", "files", &q)?;
            out.extend(list.files.into_iter().map(RemoteItem::from));
            debug!(total = out.len(), "files.list page");
            match list.next_page_token {
                Some(t) => page = Some(t),
                None => return Ok(out),
            }
        }
    }

    /// Resumable upload (create when `id` is `None`, new revision otherwise).
    fn upload(&self, id: Option<&str>, metadata: &Value, content: &Path) -> Result<RemoteItem> {
        let size = std::fs::metadata(content)?.len().to_string();
        let fields = FILE_FIELDS;
        let (method, url) = match id {
            None => ("POST", format!("{}/files", self.endpoints.upload_base)),
            Some(id) => (
                "PATCH",
                format!("{}/files/{id}", self.endpoints.upload_base),
            ),
        };
        // A failed transfer restarts from a new session (simple and safe; partial resume of
        // very large files is a future improvement).
        let mut attempt = 0;
        loop {
            attempt += 1;
            let start = self.call("upload.start", &|a, tok| {
                let r = match method {
                    "POST" => a.post(&url),
                    _ => a.patch(&url),
                };
                r.header("Authorization", format!("Bearer {tok}"))
                    .header("X-Upload-Content-Length", &size)
                    .query("uploadType", "resumable")
                    .query("supportsAllDrives", "true")
                    .query("fields", fields)
                    .send_json(metadata)
            })?;
            let session = start
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Error::remote(K::Transient, "upload session without Location"))?
                .to_owned();
            let result = self.call("upload.put", &|a, tok| {
                let file = File::open(content).map_err(ureq::Error::Io)?;
                a.put(&session)
                    .header("Authorization", format!("Bearer {tok}"))
                    .header("Content-Length", &size)
                    .send(file)
            });
            match result {
                Ok(resp) if resp.status().as_u16() != 308 => {
                    return read_json::<ApiFile>(resp).map(Into::into);
                }
                Ok(_) => {
                    if attempt >= ATTEMPTS {
                        return Err(Error::remote(K::Transient, "upload incomplete"));
                    }
                }
                Err(e) if e.is_transient() && attempt < ATTEMPTS => {
                    warn!("upload failed, restarting: {e}")
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn read_json<T: DeserializeOwned>(mut resp: Response<Body>) -> Result<T> {
    let text = resp
        .body_mut()
        .with_config()
        .limit(MAX_JSON)
        .read_to_string()
        .map_err(|e| Error::remote(K::Transient, format!("reading response: {e}")))?;
    serde_json::from_str(&text)
        .map_err(|e| Error::remote(K::Transient, format!("invalid JSON from Google: {e}")))
}

impl RemoteDrive for DriveClient {
    fn my_drive_root(&self) -> Result<RemoteItem> {
        let f: ApiFile =
            self.get_json("files.get(root)", "files/root", &[("fields", FILE_FIELDS)])?;
        Ok(f.into())
    }

    fn list_shared_drives(&self) -> Result<Vec<SharedDrive>> {
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut q = vec![
                ("pageSize", "100"),
                ("fields", "nextPageToken,drives(id,name)"),
            ];
            if let Some(p) = &page {
                q.push(("pageToken", p));
            }
            let list: DriveList = self.get_json("drives.list", "drives", &q)?;
            out.extend(list.drives.into_iter().map(|d| SharedDrive {
                id: d.id,
                name: d.name,
            }));
            match list.next_page_token {
                Some(t) => page = Some(t),
                None => return Ok(out),
            }
        }
    }

    fn list_all(&self, drive_id: Option<&str>) -> Result<Vec<RemoteItem>> {
        match drive_id {
            None => self.list_files(&[("corpora", "user")]),
            Some(d) => self.list_files(&[
                ("corpora", "drive"),
                ("driveId", d),
                ("includeItemsFromAllDrives", "true"),
                ("supportsAllDrives", "true"),
            ]),
        }
    }

    fn start_page_token(&self) -> Result<String> {
        let v: Value = self.get_json(
            "changes.getStartPageToken",
            "changes/startPageToken",
            &[("supportsAllDrives", "true")],
        )?;
        v["startPageToken"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::remote(K::Transient, "no startPageToken"))
    }

    fn changes(&self, page_token: &str) -> Result<ChangePage> {
        let fields = format!(
            "nextPageToken,newStartPageToken,changes(changeType,removed,fileId,file({FILE_FIELDS}),driveId,drive(id,name))"
        );
        let list: ApiChangeList = self.get_json(
            "changes.list",
            "changes",
            &[
                ("pageToken", page_token),
                ("pageSize", PAGE_SIZE),
                ("includeItemsFromAllDrives", "true"),
                ("supportsAllDrives", "true"),
                ("fields", &fields),
            ],
        )?;
        let changes = list
            .changes
            .into_iter()
            .filter_map(|c| match c.change_type.as_deref() {
                Some("drive") => {
                    let id = c
                        .drive_id
                        .or_else(|| c.drive.as_ref().map(|d| d.id.clone()))?;
                    let name = if c.removed {
                        None
                    } else {
                        c.drive.map(|d| d.name)
                    };
                    Some(Change::SharedDrive { id, name })
                }
                _ => match (c.removed, c.file) {
                    (false, Some(f)) => Some(Change::Upsert(f.into())),
                    _ => c.file_id.map(Change::Removed),
                },
            })
            .collect();
        Ok(ChangePage {
            changes,
            next_page_token: list.next_page_token,
            new_start_token: list.new_start_page_token,
        })
    }

    fn get(&self, id: &str) -> Result<RemoteItem> {
        let f: ApiFile = self.get_json(
            "files.get",
            &format!("files/{id}"),
            &[("fields", FILE_FIELDS), ("supportsAllDrives", "true")],
        )?;
        Ok(f.into())
    }

    fn download_range(&self, id: &str, offset: u64, len: u64, out: &mut dyn Write) -> Result<u64> {
        if len == 0 {
            return Ok(0);
        }
        let url = self.api(&format!("files/{id}"));
        let range = format!("bytes={}-{}", offset, offset + len - 1);
        let resp = self.call("files.get(media)", &|a, tok| {
            a.get(&url)
                .header("Authorization", format!("Bearer {tok}"))
                .header("Range", &range)
                .query("alt", "media")
                .query("supportsAllDrives", "true")
                .call()
        });
        let resp = match resp {
            // Asked past the end of the file.
            Err(Error::Remote { message, .. }) if message.starts_with("HTTP 416") => return Ok(0),
            r => r?,
        };
        let partial = resp.status().as_u16() == 206;
        let mut reader = resp.into_body().into_reader();
        if !partial && offset > 0 {
            // The server ignored the Range header: skip to the offset.
            io::copy(&mut (&mut reader).take(offset), &mut io::sink())
                .map_err(|e| Error::remote(K::Transient, format!("download: {e}")))?;
        }
        io::copy(&mut reader.take(len), out).map_err(|e| match e.kind() {
            io::ErrorKind::Other
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset => {
                Error::remote(K::Transient, format!("download: {e}"))
            }
            _ => Error::Io(e),
        })
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<RemoteItem> {
        let f: ApiFile = self.send_json(
            "files.create(folder)",
            "POST",
            &self.api("files"),
            &[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)],
            &json!({ "name": name, "mimeType": MIME_FOLDER, "parents": [parent_id] }),
        )?;
        Ok(f.into())
    }

    fn create_file(
        &self,
        parent_id: &str,
        name: &str,
        content: &Path,
        modified: SystemTime,
    ) -> Result<RemoteItem> {
        self.upload(
            None,
            &json!({ "name": name, "parents": [parent_id], "modifiedTime": rfc3339(modified) }),
            content,
        )
    }

    fn update_content(&self, id: &str, content: &Path, modified: SystemTime) -> Result<RemoteItem> {
        self.upload(
            Some(id),
            &json!({ "modifiedTime": rfc3339(modified) }),
            content,
        )
    }

    fn update_metadata(
        &self,
        id: &str,
        new_name: Option<&str>,
        new_parent: Option<(&str, &str)>,
    ) -> Result<RemoteItem> {
        let mut q = vec![("supportsAllDrives", "true"), ("fields", FILE_FIELDS)];
        if let Some((old, new)) = new_parent {
            q.push(("addParents", new));
            if !old.is_empty() {
                q.push(("removeParents", old));
            }
        }
        let body = match new_name {
            Some(n) => json!({ "name": n }),
            None => json!({}),
        };
        let f: ApiFile = self.send_json(
            "files.update",
            "PATCH",
            &self.api(&format!("files/{id}")),
            &q,
            &body,
        )?;
        Ok(f.into())
    }

    fn trash(&self, id: &str) -> Result<()> {
        let _: Value = self.send_json(
            "files.update(trash)",
            "PATCH",
            &self.api(&format!("files/{id}")),
            &[("supportsAllDrives", "true"), ("fields", "id")],
            &json!({ "trashed": true }),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_file_conversion() {
        let f: ApiFile = serde_json::from_value(json!({
            "id": "abc", "name": "a.txt", "parents": ["p"], "mimeType": "text/plain",
            "size": "12", "md5Checksum": "d41d", "headRevisionId": "r9", "version": "33",
            "modifiedTime": "2026-11-30T12:34:56.789Z", "capabilities": {"canEdit": false}
        }))
        .unwrap();
        let i: RemoteItem = f.into();
        assert_eq!(i.size, Some(12));
        assert_eq!(i.revision.as_deref(), Some("r9"));
        assert!(!i.can_edit);
        assert!(i.modified > SystemTime::UNIX_EPOCH);
    }

    #[test]
    fn error_mapping() {
        let quota = r#"{"error":{"errors":[{"reason":"storageQuotaExceeded"}],"message":"full"}}"#;
        assert!(matches!(
            status_error(403, quota),
            Error::Remote {
                kind: K::QuotaExceeded,
                ..
            }
        ));
        let rate = r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#;
        assert!(status_error(403, rate).is_transient());
        assert!(matches!(
            status_error(403, "{}"),
            Error::Remote {
                kind: K::PermissionDenied,
                ..
            }
        ));
        assert!(matches!(
            status_error(404, ""),
            Error::Remote {
                kind: K::NotFound,
                ..
            }
        ));
        assert!(status_error(503, "").is_transient());
        assert!(matches!(
            status_error(400, ""),
            Error::Remote {
                kind: K::Permanent,
                ..
            }
        ));
    }
}
