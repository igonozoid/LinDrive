//! End-to-end rules of the core, against the in-memory FakeDrive (no FUSE, no network).

use std::sync::Arc;
use std::time::Duration;

use lindrive_core::RemoteErrorKind;
use lindrive_core::cache::ContentCache;
use lindrive_core::fake::{FAKE_ROOT_ID, FakeDrive};
use lindrive_core::model::{Kind, MY_DRIVE_INO, SHARED_DRIVES_INO};
use lindrive_core::store::Store;
use lindrive_core::sync::{SyncConfig, SyncEngine};
use lindrive_core::vfs::{OpenFlags, Vfs, VfsConfig};
use tempfile::TempDir;

const RO: OpenFlags = OpenFlags {
    write: false,
    truncate: false,
};
const RW: OpenFlags = OpenFlags {
    write: true,
    truncate: false,
};
const TRUNC: OpenFlags = OpenFlags {
    write: true,
    truncate: true,
};

struct World {
    fake: Arc<FakeDrive>,
    vfs: Arc<Vfs>,
    sync: SyncEngine,
    dir: TempDir,
}

fn world_with(fake: FakeDrive, chunk_size: u64) -> World {
    let dir = TempDir::new().unwrap();
    let fake = Arc::new(fake);
    let store = Store::open(&dir.path().join("meta.db")).unwrap();
    let cache = ContentCache::new(&dir.path().join("cache")).unwrap();
    let config = VfsConfig {
        chunk_size,
        readahead: 0,
        upload_delay: Duration::ZERO,
        lost_and_found: dir.path().join("lost+found"),
    };
    let vfs = Arc::new(Vfs::new(store, cache, fake.clone(), config));
    let sync = SyncEngine::new(
        vfs.clone(),
        SyncConfig {
            retry_delay: Duration::ZERO,
            ..SyncConfig::default()
        },
    );
    sync.initial_load().unwrap();
    World {
        fake,
        vfs,
        sync,
        dir,
    }
}

fn world(fake: FakeDrive) -> World {
    world_with(fake, 1 << 20)
}

impl World {
    fn ino(&self, path: &str) -> u64 {
        self.vfs
            .resolve(path)
            .unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn read_all(&self, path: &str) -> Vec<u8> {
        let fh = self.vfs.open(self.ino(path), RO).unwrap();
        let mut out = Vec::new();
        loop {
            let chunk = self.vfs.read(fh, out.len() as u64, 65536).unwrap();
            if chunk.is_empty() {
                break;
            }
            out.extend(chunk);
        }
        self.vfs.release(fh).unwrap();
        out
    }

    fn write_new(&self, dir: &str, name: &str, data: &[u8]) {
        let (_, fh) = self.vfs.create(self.ino(dir), name, RW).unwrap();
        self.vfs.write(fh, 0, data).unwrap();
        self.vfs.release(fh).unwrap();
    }

    fn sync(&self) {
        self.sync.push_local().unwrap();
        self.sync.poll_remote().unwrap();
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

#[test]
fn initial_listing_builds_the_tree() {
    let fake = FakeDrive::new();
    let docs = fake.ext_create_folder(FAKE_ROOT_ID, "Docs");
    fake.ext_create_file(&docs.id, "a.txt", b"hello");
    fake.ext_create_file(&docs.id, "a.txt", b"other"); // duplicate name, allowed in Drive
    fake.ext_create_file(FAKE_ROOT_ID, "x/y", b"slash");
    fake.ext_create_google_doc(FAKE_ROOT_ID, "Relatório");
    let d = fake.ext_add_shared_drive("Equipe");
    fake.ext_create_file(&d.id, "plano.txt", b"team");
    let w = world(fake);

    let names: Vec<String> = w
        .vfs
        .readdir(w.ino("Meu Drive/Docs"))
        .unwrap()
        .into_iter()
        .map(|(_, n, _)| n)
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"a.txt".to_owned()));
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("a (") && n.ends_with(").txt")),
        "{names:?}"
    );
    assert_eq!(w.read_all("Meu Drive/x\u{2215}y"), b"slash");

    let doc = w.read_all("Meu Drive/Relatório.gdoc");
    let json: serde_json::Value = serde_json::from_slice(&doc).unwrap();
    assert!(
        json["url"]
            .as_str()
            .unwrap()
            .starts_with("https://docs.google.com/")
    );
    assert_eq!(
        w.vfs
            .getattr(w.ino("Meu Drive/Relatório.gdoc"))
            .unwrap()
            .kind,
        Kind::GoogleDoc
    );
    assert!(
        w.vfs.open(w.ino("Meu Drive/Relatório.gdoc"), RW).is_err(),
        "Google Docs are read-only links"
    );

    assert_eq!(w.vfs.readdir(SHARED_DRIVES_INO).unwrap()[0].1, "Equipe");
    assert_eq!(
        w.read_all("Drives compartilhados/Equipe/plano.txt"),
        b"team"
    );
}

#[test]
fn streaming_read_downloads_only_what_is_read() {
    let fake = FakeDrive::new();
    let data = pattern(10 * 4096);
    fake.ext_create_file(FAKE_ROOT_ID, "big.bin", &data);
    let w = world_with(fake, 4096);
    let fh = w.vfs.open(w.ino("Meu Drive/big.bin"), RO).unwrap();
    assert_eq!(w.fake.downloaded_bytes(), 0, "open does not download");
    let got = w.vfs.read(fh, 5 * 4096 + 10, 100).unwrap();
    assert_eq!(got, &data[5 * 4096 + 10..5 * 4096 + 110]);
    assert_eq!(w.fake.downloaded_bytes(), 4096, "only one chunk");
    w.vfs.read(fh, 5 * 4096 + 200, 100).unwrap();
    assert_eq!(w.fake.downloaded_bytes(), 4096, "cached chunk is reused");
    w.vfs.release(fh).unwrap();
    assert_eq!(w.read_all("Meu Drive/big.bin"), data);
    assert_eq!(w.fake.downloaded_bytes(), data.len() as u64);
    assert!(w.vfs.entry(w.ino("Meu Drive/big.bin")).unwrap().complete);
}

#[test]
fn corrupted_download_is_rejected() {
    let fake = FakeDrive::new();
    fake.ext_create_file(FAKE_ROOT_ID, "f.bin", b"good content");
    let w = world(fake);
    let ino = w.ino("Meu Drive/f.bin");
    w.vfs
        .with_store(|s| {
            let mut e = s.get(ino)?.unwrap();
            e.md5 = Some("00000000000000000000000000000000".into());
            s.update(&e)
        })
        .unwrap();
    let fh = w.vfs.open(ino, RO).unwrap();
    assert!(
        w.vfs.read(fh, 0, 100).is_err(),
        "MD5 mismatch must not be served as valid data"
    );
    assert!(!w.vfs.entry(ino).unwrap().complete);
}

#[test]
fn new_file_is_uploaded_with_verified_content() {
    let w = world(FakeDrive::new());
    let data = pattern(300_000);
    w.write_new("Meu Drive", "novo.bin", &data);
    w.sync();
    let item = w.fake.find(FAKE_ROOT_ID, "novo.bin").expect("uploaded");
    assert_eq!(w.fake.content(&item.id).unwrap(), data);
    let e = w.vfs.entry(w.ino("Meu Drive/novo.bin")).unwrap();
    assert_eq!(e.remote_id.as_deref(), Some(item.id.as_str()));
    assert!(!e.has_local_changes());
    // The echo of our own upload must not invalidate the cache.
    assert!(e.complete);
}

#[test]
fn atomic_save_becomes_new_revision_of_same_file() {
    // How GIO (Inkscape, GNOME apps) and many editors save: temp file + rename over target.
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "desenho.svg", b"<svg>v1</svg>");
    let w = world(fake);
    assert_eq!(w.read_all("Meu Drive/desenho.svg"), b"<svg>v1</svg>");
    w.write_new(
        "Meu Drive",
        ".goutputstream-ABC123",
        b"<svg>v2 much longer</svg>",
    );
    w.vfs
        .rename(
            MY_DRIVE_INO,
            ".goutputstream-ABC123",
            MY_DRIVE_INO,
            "desenho.svg",
            false,
        )
        .unwrap();
    assert_eq!(
        w.read_all("Meu Drive/desenho.svg"),
        b"<svg>v2 much longer</svg>"
    );
    w.fake.clear_calls();
    w.sync();

    let calls = w.fake.calls();
    assert!(
        !calls.contains(&"create_file".to_owned()),
        "temp file never uploaded: {calls:?}"
    );
    assert!(
        !calls.contains(&"trash".to_owned()),
        "original not deleted: {calls:?}"
    );
    assert_eq!(
        w.fake.content(&orig.id).unwrap(),
        b"<svg>v2 much longer</svg>"
    );
    assert_eq!(w.fake.children(FAKE_ROOT_ID).len(), 1);
    let e = w.vfs.entry(w.ino("Meu Drive/desenho.svg")).unwrap();
    assert_eq!(e.remote_id.as_deref(), Some(orig.id.as_str()));
    assert!(!e.has_local_changes());
}

#[test]
fn backup_rename_dance_keeps_identity() {
    // gedit/LibreOffice-style: rename original to backup, write new, delete backup.
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "doc.odt", b"one");
    let w = world(fake);
    w.vfs
        .rename(MY_DRIVE_INO, "doc.odt", MY_DRIVE_INO, "doc.odt~", false)
        .unwrap();
    w.write_new("Meu Drive", "doc.odt", b"two");
    w.vfs.unlink(MY_DRIVE_INO, "doc.odt~").unwrap();
    w.sync();
    // The cloud ends with exactly one doc.odt holding "two"; the old one is in the trash.
    let live = w.fake.children(FAKE_ROOT_ID);
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!(live[0].name, "doc.odt");
    assert_eq!(w.fake.content(&live[0].id).unwrap(), b"two");
    assert!(w.fake.item(&orig.id).unwrap().trashed);
}

#[test]
fn truncate_and_rewrite_updates_same_file() {
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "t.txt", b"0123456789");
    let w = world(fake);
    let fh = w.vfs.open(w.ino("Meu Drive/t.txt"), TRUNC).unwrap();
    assert_eq!(w.fake.downloaded_bytes(), 0, "O_TRUNC needs no download");
    w.vfs.write(fh, 0, b"abc").unwrap();
    w.vfs.release(fh).unwrap();
    w.sync();
    assert_eq!(w.fake.content(&orig.id).unwrap(), b"abc");
}

#[test]
fn in_place_edit_of_streamed_file_keeps_untouched_bytes() {
    let fake = FakeDrive::new();
    let data = pattern(50_000);
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "img.raw", &data);
    let w = world_with(fake, 4096);
    let fh = w.vfs.open(w.ino("Meu Drive/img.raw"), RW).unwrap();
    w.vfs.write(fh, 20_000, b"PATCH").unwrap();
    w.vfs.write(fh, 50_000, b"TAIL").unwrap();
    w.vfs.release(fh).unwrap();
    w.sync();
    let mut expected = data.clone();
    expected[20_000..20_005].copy_from_slice(b"PATCH");
    expected.extend_from_slice(b"TAIL");
    assert_eq!(w.fake.content(&orig.id).unwrap(), expected);
}

#[test]
fn truncate_to_middle_keeps_prefix() {
    let fake = FakeDrive::new();
    let data = pattern(20_000);
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "cut.bin", &data);
    let w = world_with(fake, 4096);
    w.vfs.set_size(w.ino("Meu Drive/cut.bin"), 9_000).unwrap();
    w.sync();
    assert_eq!(w.fake.content(&orig.id).unwrap(), &data[..9_000]);
}

#[test]
fn nothing_is_uploaded_while_a_writer_is_open() {
    let w = world(FakeDrive::new());
    let (_, fh) = w.vfs.create(MY_DRIVE_INO, "aberto.txt", RW).unwrap();
    w.vfs.write(fh, 0, b"partial").unwrap();
    w.sync();
    assert!(w.fake.find(FAKE_ROOT_ID, "aberto.txt").is_none());
    w.vfs.write(fh, 7, b" done").unwrap();
    w.vfs.release(fh).unwrap();
    w.sync();
    let item = w.fake.find(FAKE_ROOT_ID, "aberto.txt").unwrap();
    assert_eq!(w.fake.content(&item.id).unwrap(), b"partial done");
}

#[test]
fn temp_file_deleted_before_upload_never_reaches_cloud() {
    let w = world(FakeDrive::new());
    w.write_new("Meu Drive", ".~lock.x#", b"lock");
    w.vfs.unlink(MY_DRIVE_INO, ".~lock.x#").unwrap();
    w.fake.clear_calls();
    w.sync();
    let calls = w.fake.calls();
    assert!(calls.iter().all(|c| c == "changes"), "{calls:?}");
}

#[test]
fn concurrent_cloud_edit_creates_conflict_copy() {
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "notas.txt", b"base");
    let w = world(fake);
    let fh = w.vfs.open(w.ino("Meu Drive/notas.txt"), RW).unwrap();
    w.vfs.write(fh, 0, b"LOCAL").unwrap();
    w.vfs.release(fh).unwrap();
    w.fake.ext_update(&orig.id, b"cloud edit");
    w.sync();
    w.sync();
    assert_eq!(
        w.fake.content(&orig.id).unwrap(),
        b"cloud edit",
        "cloud version kept"
    );
    let copy = w
        .fake
        .children(FAKE_ROOT_ID)
        .into_iter()
        .find(|i| i.name.contains("conflito LinDrive"))
        .expect("conflict copy uploaded");
    assert_eq!(
        w.fake.content(&copy.id).unwrap(),
        b"LOCAL",
        "local version preserved"
    );
    assert_eq!(w.read_all("Meu Drive/notas.txt"), b"cloud edit");
    let names: Vec<String> = w
        .vfs
        .readdir(MY_DRIVE_INO)
        .unwrap()
        .into_iter()
        .map(|(_, n, _)| n)
        .collect();
    assert!(
        names.iter().any(|n| n.contains("conflito LinDrive")),
        "{names:?}"
    );
}

#[test]
fn cloud_update_invalidates_cached_content() {
    let fake = FakeDrive::new();
    let f = fake.ext_create_file(FAKE_ROOT_ID, "c.txt", b"old");
    let w = world(fake);
    assert_eq!(w.read_all("Meu Drive/c.txt"), b"old");
    w.fake.ext_update(&f.id, b"new and longer");
    w.sync();
    assert_eq!(w.read_all("Meu Drive/c.txt"), b"new and longer");
}

#[test]
fn cloud_rename_and_delete_are_applied() {
    let fake = FakeDrive::new();
    let a = fake.ext_create_file(FAKE_ROOT_ID, "a.txt", b"a");
    let b = fake.ext_create_file(FAKE_ROOT_ID, "b.txt", b"b");
    let w = world(fake);
    w.fake.ext_rename(&a.id, "renomeado.txt");
    w.fake.ext_trash(&b.id);
    w.sync();
    let names: Vec<String> = w
        .vfs
        .readdir(MY_DRIVE_INO)
        .unwrap()
        .into_iter()
        .map(|(_, n, _)| n)
        .collect();
    assert_eq!(names, vec!["renomeado.txt".to_owned()]);
}

#[test]
fn cloud_delete_of_locally_modified_file_keeps_local_work() {
    let fake = FakeDrive::new();
    let f = fake.ext_create_file(FAKE_ROOT_ID, "keep.txt", b"v1");
    let w = world(fake);
    let fh = w.vfs.open(w.ino("Meu Drive/keep.txt"), RW).unwrap();
    w.vfs.write(fh, 0, b"v2").unwrap();
    w.fake.ext_trash(&f.id);
    w.sync.poll_remote().unwrap();
    w.vfs.release(fh).unwrap();
    w.sync();
    let item = w.fake.find(FAKE_ROOT_ID, "keep.txt").expect("re-created");
    assert_ne!(item.id, f.id);
    assert_eq!(w.fake.content(&item.id).unwrap(), b"v2");
}

#[test]
fn cloud_delete_of_folder_with_local_changes_saves_to_lost_and_found() {
    let fake = FakeDrive::new();
    let dir = fake.ext_create_folder(FAKE_ROOT_ID, "proj");
    fake.ext_create_file(&dir.id, "f.txt", b"v1");
    let w = world(fake);
    let fh = w.vfs.open(w.ino("Meu Drive/proj/f.txt"), RW).unwrap();
    w.vfs.write(fh, 0, b"mine").unwrap();
    w.vfs.release(fh).unwrap();
    w.fake.ext_trash(&dir.id);
    w.sync.poll_remote().unwrap();
    assert!(w.vfs.resolve("Meu Drive/proj").is_err());
    let saved: Vec<_> = std::fs::read_dir(w.dir.path().join("lost+found"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(saved.len(), 1);
    assert_eq!(std::fs::read(&saved[0]).unwrap(), b"mine");
}

#[test]
fn transient_upload_failure_is_retried() {
    let w = world(FakeDrive::new());
    w.write_new("Meu Drive", "retry.txt", b"data");
    w.fake.fail_next("create_file", RemoteErrorKind::Transient);
    w.sync();
    assert!(w.fake.find(FAKE_ROOT_ID, "retry.txt").is_none());
    assert!(
        w.vfs
            .entry(w.ino("Meu Drive/retry.txt"))
            .unwrap()
            .error
            .is_some()
    );
    w.sync();
    assert!(w.fake.find(FAKE_ROOT_ID, "retry.txt").is_some());
    assert!(
        w.vfs
            .entry(w.ino("Meu Drive/retry.txt"))
            .unwrap()
            .error
            .is_none()
    );
}

#[test]
fn refused_upload_goes_to_lost_and_found() {
    let fake = FakeDrive::new();
    let f = fake.ext_create_file(FAKE_ROOT_ID, "ro.txt", b"cloud");
    let w = world(fake);
    let fh = w.vfs.open(w.ino("Meu Drive/ro.txt"), RW).unwrap();
    w.vfs.write(fh, 0, b"MINE!").unwrap();
    w.vfs.release(fh).unwrap();
    w.fake.fail_next("get", RemoteErrorKind::PermissionDenied);
    w.sync();
    let saved: Vec<_> = std::fs::read_dir(w.dir.path().join("lost+found"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(saved.len(), 1);
    assert_eq!(std::fs::read(&saved[0]).unwrap(), b"MINE!");
    assert_eq!(w.read_all("Meu Drive/ro.txt"), b"cloud");
    assert_eq!(w.fake.content(&f.id).unwrap(), b"cloud");
}

#[test]
fn new_folders_files_renames_and_deletes_are_pushed() {
    let fake = FakeDrive::new();
    let old = fake.ext_create_file(FAKE_ROOT_ID, "apagar.txt", b"x");
    let w = world(fake);
    w.vfs.mkdir(MY_DRIVE_INO, "a").unwrap();
    w.vfs.mkdir(w.ino("Meu Drive/a"), "b").unwrap();
    w.write_new("Meu Drive/a/b", "f.txt", b"deep");
    w.vfs.unlink(MY_DRIVE_INO, "apagar.txt").unwrap();
    w.sync();
    let a = w.fake.find(FAKE_ROOT_ID, "a").unwrap();
    let b = w.fake.find(&a.id, "b").unwrap();
    let f = w.fake.find(&b.id, "f.txt").unwrap();
    assert_eq!(w.fake.content(&f.id).unwrap(), b"deep");
    assert!(w.fake.item(&old.id).unwrap().trashed);

    // Move b to the root with a new name.
    w.vfs
        .rename(w.ino("Meu Drive/a"), "b", MY_DRIVE_INO, "b2", false)
        .unwrap();
    w.sync();
    let moved = w.fake.item(&b.id).unwrap();
    assert_eq!(moved.name, "b2");
    assert_eq!(moved.parents, vec![FAKE_ROOT_ID.to_owned()]);
    assert_eq!(w.read_all("Meu Drive/b2/f.txt"), b"deep");
}

#[test]
fn pinned_content_is_downloaded_and_never_evicted() {
    let fake = FakeDrive::new();
    let dir = fake.ext_create_folder(FAKE_ROOT_ID, "offline");
    fake.ext_create_file(&dir.id, "p1.bin", &pattern(5000));
    fake.ext_create_file(FAKE_ROOT_ID, "other.bin", &pattern(5000));
    let w = world(fake);
    w.vfs.set_pinned(w.ino("Meu Drive/offline"), true).unwrap();
    w.sync.fetch_pinned().unwrap();
    assert!(
        w.vfs
            .entry(w.ino("Meu Drive/offline/p1.bin"))
            .unwrap()
            .complete
    );
    assert!(
        !w.vfs.entry(w.ino("Meu Drive/other.bin")).unwrap().complete,
        "not pinned: not fetched"
    );
    w.read_all("Meu Drive/other.bin");

    let sync = SyncEngine::new(
        w.vfs.clone(),
        SyncConfig {
            cache_limit: 0,
            ..SyncConfig::default()
        },
    );
    sync.evict_to_limit().unwrap();
    assert!(
        w.vfs
            .entry(w.ino("Meu Drive/offline/p1.bin"))
            .unwrap()
            .complete,
        "pinned kept"
    );
    assert!(
        !w.vfs.entry(w.ino("Meu Drive/other.bin")).unwrap().complete,
        "unpinned evicted"
    );
    assert_eq!(
        w.read_all("Meu Drive/other.bin"),
        pattern(5000),
        "evicted file streams again"
    );
}

#[test]
fn new_shared_drive_appears_through_changes() {
    let w = world(FakeDrive::new());
    let d = w.fake.ext_add_shared_drive("Marketing");
    w.fake.ext_create_file(&d.id, "logo.png", b"png");
    w.sync();
    assert_eq!(
        w.read_all("Drives compartilhados/Marketing/logo.png"),
        b"png"
    );
}

#[test]
fn virtual_folders_are_protected() {
    let w = world(FakeDrive::new());
    assert!(w.vfs.mkdir(1, "x").is_err());
    assert!(w.vfs.mkdir(SHARED_DRIVES_INO, "x").is_err());
    assert!(w.vfs.rename(1, "Meu Drive", 1, "Outro", false).is_err());
}

#[test]
fn kernel_style_truncate_then_open_then_write() {
    // Without FUSE_ATOMIC_O_TRUNC the kernel sends setattr(size=0), then open without O_TRUNC.
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "a.txt", &pattern(200_000));
    let w = world(fake);
    let ino = w.ino("Meu Drive/a.txt");
    w.vfs.set_size(ino, 0).unwrap();
    let fh = w.vfs.open(ino, RW).unwrap();
    w.vfs.write(fh, 0, b"short").unwrap();
    w.vfs.release(fh).unwrap();
    w.sync();
    assert_eq!(w.fake.content(&orig.id).unwrap(), b"short");
}

#[test]
fn open_then_truncate_with_handle_then_write() {
    // Newer kernels: open (O_TRUNC stripped), then setattr(size=0) with the handle.
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "a.txt", &pattern(200_000));
    let w = world(fake);
    let ino = w.ino("Meu Drive/a.txt");
    let fh = w.vfs.open(ino, RW).unwrap();
    w.vfs.set_size(ino, 0).unwrap();
    w.vfs.write(fh, 0, b"short").unwrap();
    w.vfs.release(fh).unwrap();
    w.sync();
    assert_eq!(w.fake.content(&orig.id).unwrap(), b"short");
}

#[test]
fn create_on_existing_file_opens_and_truncates() {
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "a.txt", &pattern(200_000));
    let w = world(fake);
    assert!(
        w.vfs
            .create_or_open(MY_DRIVE_INO, "a.txt", TRUNC, true)
            .is_err(),
        "O_EXCL"
    );
    let (attr, fh) = w
        .vfs
        .create_or_open(MY_DRIVE_INO, "a.txt", TRUNC, false)
        .unwrap();
    assert_eq!(attr.size, 0);
    w.vfs.write(fh, 0, b"short").unwrap();
    w.vfs.release(fh).unwrap();
    w.sync();
    assert_eq!(w.fake.content(&orig.id).unwrap(), b"short");
    assert_eq!(w.fake.children(FAKE_ROOT_ID).len(), 1);
}

#[test]
fn tracedraw_style_save_part_file_then_copy_over_original() {
    // TraceDraw (files.rs, replace_with): write "x.part" and sync it, open the original with
    // O_TRUNC and copy the bytes over it, then delete "x.part".
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "logo.cdr", &pattern(80_000));
    let w = world(fake);
    let new = pattern(120_000).into_iter().rev().collect::<Vec<u8>>();
    w.write_new("Meu Drive", "logo.cdr.part", &new);
    let (_, fh) = w
        .vfs
        .create_or_open(MY_DRIVE_INO, "logo.cdr", TRUNC, false)
        .unwrap();
    for (i, chunk) in new.chunks(8192).enumerate() {
        w.vfs.write(fh, (i * 8192) as u64, chunk).unwrap();
    }
    w.vfs.fsync(fh).unwrap();
    w.vfs.release(fh).unwrap();
    w.vfs.unlink(MY_DRIVE_INO, "logo.cdr.part").unwrap();
    w.fake.clear_calls();
    w.sync();
    assert_eq!(w.fake.content(&orig.id).unwrap(), new);
    assert_eq!(
        w.fake.children(FAKE_ROOT_ID).len(),
        1,
        ".part never reaches the cloud"
    );
    assert!(!w.fake.calls().contains(&"create_file".to_owned()));
}
