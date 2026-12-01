//! Drives the client against a local HTTP server that answers like the Drive API, to check
//! the requests sent (URLs, headers, bodies) and how responses are interpreted.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use lindrive_core::remote::{Change, RemoteDrive};
use lindrive_core::{Error, RemoteErrorKind};
use lindrive_gdrive::{ClientCredentials, DriveClient, Endpoints, TokenSource};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
struct Req {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn json_resp(status: u16, v: Value) -> Resp {
    Resp {
        status,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: v.to_string().into_bytes(),
    }
}

type Handler = dyn Fn(&Req, usize) -> Resp + Send + Sync;

struct Server {
    base: String,
    log: Arc<Mutex<Vec<Req>>>,
}

impl Server {
    fn start(handler: impl Fn(&Req, usize) -> Resp + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let (log2, base2) = (log.clone(), base.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (log, handler, base) = (log2.clone(), handler.clone(), base2.clone());
                std::thread::spawn(move || serve(stream.unwrap(), &log, &*handler, &base));
            }
        });
        Self { base, log }
    }

    fn requests(&self) -> Vec<Req> {
        self.log.lock().unwrap().clone()
    }

    fn client(&self) -> DriveClient {
        let ep = Endpoints {
            auth_url: format!("{}/auth", self.base),
            token_url: format!("{}/token", self.base),
            api_base: format!("{}/drive/v3", self.base),
            upload_base: format!("{}/upload/drive/v3", self.base),
        };
        let creds = ClientCredentials {
            client_id: "cid".into(),
            client_secret: "secret".into(),
        };
        DriveClient::new(ep.clone(), TokenSource::new(ep, creds, "refresh-1".into()))
    }
}

fn serve(stream: TcpStream, log: &Mutex<Vec<Req>>, handler: &Handler, base: &str) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut out = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let target = parts.next().unwrap_or("/").to_owned();
        let mut headers = HashMap::new();
        loop {
            let mut h = String::new();
            reader.read_line(&mut h).unwrap();
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).unwrap();
        let url = url::Url::parse(&format!("http://x{target}")).unwrap();
        let req = Req {
            method,
            path: url.path().to_owned(),
            query: url.query_pairs().into_owned().collect(),
            headers,
            body,
        };
        let n = {
            let mut l = log.lock().unwrap();
            l.push(req.clone());
            l.iter()
                .filter(|r| r.path == req.path && r.method == req.method)
                .count()
        };
        let mut resp = handler(&req, n);
        for (_, v) in &mut resp.headers {
            *v = v.replace("{base}", base);
        }
        let mut head = format!(
            "HTTP/1.1 {} X\r\nContent-Length: {}\r\n",
            resp.status,
            resp.body.len()
        );
        for (k, v) in &resp.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        out.write_all(head.as_bytes()).unwrap();
        out.write_all(&resp.body).unwrap();
    }
}

fn token_ok() -> Resp {
    json_resp(
        200,
        json!({"access_token": "tok", "expires_in": 3600, "token_type": "Bearer"}),
    )
}

fn file_json(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "parents": ["root1"], "mimeType": "text/plain", "size": "3",
           "md5Checksum": "abc", "headRevisionId": "r1", "modifiedTime": "2026-01-02T03:04:05Z"})
}

#[test]
fn lists_all_pages_with_bearer_token() {
    let s = Server::start(|r, n| match (r.path.as_str(), n) {
        ("/token", _) => token_ok(),
        ("/drive/v3/files", 1) => json_resp(
            200,
            json!({"nextPageToken": "p2", "files": [file_json("a", "a.txt")]}),
        ),
        ("/drive/v3/files", _) => json_resp(200, json!({"files": [file_json("b", "b.txt")]})),
        _ => json_resp(404, json!({})),
    });
    let items = s.client().list_all(None).unwrap();
    assert_eq!(
        items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    let reqs = s.requests();
    let token_req = reqs.iter().find(|r| r.path == "/token").unwrap();
    let form = String::from_utf8_lossy(&token_req.body);
    assert!(
        form.contains("grant_type=refresh_token") && form.contains("refresh_token=refresh-1"),
        "{form}"
    );
    let lists: Vec<_> = reqs
        .iter()
        .filter(|r| r.path == "/drive/v3/files")
        .collect();
    assert_eq!(lists.len(), 2);
    assert_eq!(lists[0].headers["authorization"], "Bearer tok");
    assert_eq!(lists[0].query["q"], "trashed = false");
    assert_eq!(lists[0].query["corpora"], "user");
    assert_eq!(lists[1].query["pageToken"], "p2");
    assert_eq!(
        reqs.iter().filter(|r| r.path == "/token").count(),
        1,
        "token is cached"
    );
}

#[test]
fn expired_token_is_refreshed_once() {
    let s = Server::start(|r, n| match (r.path.as_str(), n) {
        ("/token", _) => token_ok(),
        ("/drive/v3/files/x", 1) => json_resp(401, json!({"error": {"message": "expired"}})),
        ("/drive/v3/files/x", _) => json_resp(200, file_json("x", "x.txt")),
        _ => json_resp(404, json!({})),
    });
    let item = s.client().get("x").unwrap();
    assert_eq!(item.name, "x.txt");
    assert_eq!(
        s.requests().iter().filter(|r| r.path == "/token").count(),
        2
    );
}

#[test]
fn errors_are_classified() {
    let s = Server::start(|r, _| match r.path.as_str() {
        "/token" => token_ok(),
        "/drive/v3/files/gone" => json_resp(404, json!({"error": {"message": "nope"}})),
        "/drive/v3/files/full" => json_resp(
            403,
            json!({"error": {"errors": [{"reason": "storageQuotaExceeded"}], "message": "full"}}),
        ),
        _ => json_resp(400, json!({})),
    });
    let c = s.client();
    assert!(matches!(
        c.get("gone"),
        Err(Error::Remote {
            kind: RemoteErrorKind::NotFound,
            ..
        })
    ));
    assert!(matches!(
        c.trash("full"),
        Err(Error::Remote {
            kind: RemoteErrorKind::QuotaExceeded,
            ..
        })
    ));
}

#[test]
fn changes_are_mapped() {
    let s = Server::start(|r, _| match r.path.as_str() {
        "/token" => token_ok(),
        "/drive/v3/changes" => json_resp(
            200,
            json!({"newStartPageToken": "next", "changes": [
                {"changeType": "file", "removed": false, "fileId": "a", "file": file_json("a", "a.txt")},
                {"changeType": "file", "removed": true, "fileId": "gone"},
                {"changeType": "drive", "driveId": "d1", "drive": {"id": "d1", "name": "Equipe"}},
                {"changeType": "drive", "removed": true, "driveId": "d2"}
            ]}),
        ),
        _ => json_resp(404, json!({})),
    });
    let page = s.client().changes("tok-1").unwrap();
    assert_eq!(page.new_start_token.as_deref(), Some("next"));
    assert!(matches!(&page.changes[0], Change::Upsert(i) if i.id == "a"));
    assert!(matches!(&page.changes[1], Change::Removed(id) if id == "gone"));
    assert!(
        matches!(&page.changes[2], Change::SharedDrive { id, name: Some(n) } if id == "d1" && n == "Equipe")
    );
    assert!(matches!(&page.changes[3], Change::SharedDrive { id, name: None } if id == "d2"));
    let req = s
        .requests()
        .into_iter()
        .find(|r| r.path == "/drive/v3/changes")
        .unwrap();
    assert_eq!(req.query["pageToken"], "tok-1");
    assert_eq!(req.query["includeItemsFromAllDrives"], "true");
}

#[test]
fn download_uses_range_and_handles_servers_that_ignore_it() {
    let data: Vec<u8> = (0..=255u8).collect();
    let d = data.clone();
    let s = Server::start(move |r, _| match r.path.as_str() {
        "/token" => token_ok(),
        "/drive/v3/files/ranged" => {
            let range = r.headers["range"].trim_start_matches("bytes=").to_owned();
            let (a, b) = range.split_once('-').unwrap();
            let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
            Resp {
                status: 206,
                headers: vec![],
                body: d[a..=b].to_vec(),
            }
        }
        "/drive/v3/files/whole" => Resp {
            status: 200,
            headers: vec![],
            body: d.clone(),
        },
        _ => json_resp(404, json!({})),
    });
    let c = s.client();
    let mut out = Vec::new();
    assert_eq!(c.download_range("ranged", 10, 20, &mut out).unwrap(), 20);
    assert_eq!(out, &data[10..30]);
    let mut out = Vec::new();
    assert_eq!(c.download_range("whole", 100, 50, &mut out).unwrap(), 50);
    assert_eq!(out, &data[100..150]);
    let req = s
        .requests()
        .into_iter()
        .find(|r| r.path == "/drive/v3/files/ranged")
        .unwrap();
    assert_eq!(req.headers["range"], "bytes=10-29");
    assert_eq!(req.query["alt"], "media");
}

#[test]
fn resumable_upload_sends_exact_bytes() {
    let s = Server::start(|r, _| match (r.method.as_str(), r.path.as_str()) {
        (_, "/token") => token_ok(),
        ("POST", "/upload/drive/v3/files") => Resp {
            status: 200,
            headers: vec![("Location".into(), "{base}/session/1".into())],
            body: vec![],
        },
        ("PUT", "/session/1") => json_resp(200, file_json("new", "n.bin")),
        _ => json_resp(404, json!({})),
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("n.bin");
    let content: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &content).unwrap();
    let item = s
        .client()
        .create_file("parent9", "n.bin", &path, SystemTime::UNIX_EPOCH)
        .unwrap();
    assert_eq!(item.id, "new");
    let reqs = s.requests();
    let start = reqs
        .iter()
        .find(|r| r.method == "POST" && r.path == "/upload/drive/v3/files")
        .unwrap();
    assert_eq!(start.query["uploadType"], "resumable");
    assert_eq!(start.headers["x-upload-content-length"], "100000");
    let meta: Value = serde_json::from_slice(&start.body).unwrap();
    assert_eq!(meta["name"], "n.bin");
    assert_eq!(meta["parents"][0], "parent9");
    assert_eq!(meta["modifiedTime"], "1970-01-01T00:00:00Z");
    let put = reqs.iter().find(|r| r.method == "PUT").unwrap();
    assert_eq!(put.body, content);
}

#[test]
fn rename_and_move_use_add_and_remove_parents() {
    let s = Server::start(|r, _| match r.path.as_str() {
        "/token" => token_ok(),
        "/drive/v3/files/f1" => json_resp(200, file_json("f1", "novo.txt")),
        _ => json_resp(404, json!({})),
    });
    s.client()
        .update_metadata("f1", Some("novo.txt"), Some(("old", "new")))
        .unwrap();
    let req = s
        .requests()
        .into_iter()
        .find(|r| r.path == "/drive/v3/files/f1")
        .unwrap();
    assert_eq!(req.method, "PATCH");
    assert_eq!(req.query["addParents"], "new");
    assert_eq!(req.query["removeParents"], "old");
    assert_eq!(
        serde_json::from_slice::<Value>(&req.body).unwrap()["name"],
        "novo.txt"
    );
}
