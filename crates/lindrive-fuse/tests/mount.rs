//! Mounts the file system for real (over the in-memory FakeDrive) and exercises it with
//! ordinary file APIs, reproducing how applications open and save files.
//!
//! Requires /dev/fuse and `fusermount3`; the tests are skipped when FUSE is unavailable.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lindrive_core::cache::ContentCache;
use lindrive_core::fake::{FAKE_ROOT_ID, FakeDrive};
use lindrive_core::store::Store;
use lindrive_core::sync::{SyncConfig, SyncEngine};
use lindrive_core::vfs::{Vfs, VfsConfig};
use tempfile::TempDir;

struct Mounted {
    fake: Arc<FakeDrive>,
    sync: SyncEngine,
    mnt: PathBuf,
    session: Option<lindrive_fuse::BackgroundSession>,
    _dir: TempDir,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(s) = self.session.take() {
            let _ = s.umount_and_join();
        }
    }
}

fn fuse_available() -> bool {
    Path::new("/dev/fuse").exists()
        && std::process::Command::new("fusermount3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
}

fn mount(fake: FakeDrive) -> Option<Mounted> {
    if !fuse_available() {
        eprintln!("FUSE not available: test skipped");
        return None;
    }
    let dir = TempDir::new().unwrap();
    let fake = Arc::new(fake);
    let store = Store::open(&dir.path().join("meta.db")).unwrap();
    let cache = ContentCache::new(&dir.path().join("cache")).unwrap();
    let config = VfsConfig {
        chunk_size: 64 * 1024,
        readahead: 128 * 1024,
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
    let mnt = dir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    let session = lindrive_fuse::spawn_mount(vfs, &mnt, 4).unwrap();
    // Wait until the kernel serves the mount.
    for _ in 0..100 {
        if mnt.join("Meu Drive").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(Mounted {
        fake,
        sync,
        mnt,
        session: Some(session),
        _dir: dir,
    })
}

impl Mounted {
    fn p(&self, rel: &str) -> PathBuf {
        self.mnt.join(rel)
    }

    fn push(&self) {
        // close(2) returns before the kernel sends RELEASE: wait until every handle is
        // released, as the daemon's loop would on its next pass.
        for _ in 0..200 {
            if self.sync.vfs().open_handles() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(self.sync.vfs().open_handles(), 0, "handles still open");
        self.sync.push_local().unwrap();
        self.sync.poll_remote().unwrap();
    }

    fn cloud(&self, name: &str) -> Vec<u8> {
        let item = self
            .fake
            .find(FAKE_ROOT_ID, name)
            .unwrap_or_else(|| panic!("{name} not in cloud"));
        self.fake.content(&item.id).unwrap()
    }
}

/// Compares byte buffers with a readable message (length and first difference).
#[track_caller]
fn same(actual: &[u8], expected: &[u8], what: &str) {
    if actual == expected {
        return;
    }
    let first = actual
        .iter()
        .zip(expected)
        .position(|(a, b)| a != b)
        .unwrap_or(actual.len().min(expected.len()));
    panic!(
        "{what}: content differs: actual {} bytes, expected {} bytes, first difference at byte {first}",
        actual.len(),
        expected.len()
    );
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn lists_and_reads_with_streaming() {
    let fake = FakeDrive::new();
    let data = pattern(1_000_000, 1);
    fake.ext_create_file(FAKE_ROOT_ID, "foto.jpg", &data);
    let Some(m) = mount(fake) else { return };
    let names: Vec<_> = fs::read_dir(m.p("Meu Drive"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec!["foto.jpg"]);
    assert_eq!(
        fs::metadata(m.p("Meu Drive/foto.jpg")).unwrap().len(),
        1_000_000
    );
    assert_eq!(
        m.fake.downloaded_bytes(),
        0,
        "listing and stat do not download"
    );

    let f = File::open(m.p("Meu Drive/foto.jpg")).unwrap();
    let mut buf = [0u8; 100];
    f.read_exact_at(&mut buf, 500_000).unwrap();
    same(&buf[..], &data[500_000..500_100], "&buf[..]");
    assert!(
        m.fake.downloaded_bytes() < 1_000_000,
        "random read is partial: {}",
        m.fake.downloaded_bytes()
    );
    drop(f);
    same(
        &fs::read(m.p("Meu Drive/foto.jpg")).unwrap(),
        &data,
        "fs::read(m.p('Meu Drive/foto.jpg')).unwrap()",
    );
}

#[test]
fn gio_style_save_temp_then_rename() {
    // GIO (Inkscape, GNOME): write ".goutputstream-XXXX", fsync, rename over the target.
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "arte.svg", b"<svg>v1</svg>");
    let Some(m) = mount(fake) else { return };
    let new = pattern(300_000, 7);
    {
        let mut tmp = File::create(m.p("Meu Drive/.goutputstream-Q1W2E3")).unwrap();
        tmp.write_all(&new).unwrap();
        tmp.sync_all().unwrap();
    }
    fs::rename(
        m.p("Meu Drive/.goutputstream-Q1W2E3"),
        m.p("Meu Drive/arte.svg"),
    )
    .unwrap();
    same(
        &fs::read(m.p("Meu Drive/arte.svg")).unwrap(),
        &new,
        "fs::read(m.p('Meu Drive/arte.svg')).unwrap()",
    );
    m.push();
    assert_eq!(
        m.fake.content(&orig.id).unwrap(),
        new,
        "same cloud file, new revision"
    );
    assert_eq!(
        m.fake.children(FAKE_ROOT_ID).len(),
        1,
        "no temp file left in the cloud"
    );
}

#[test]
fn save_by_truncate_and_rewrite() {
    let fake = FakeDrive::new();
    fake.ext_create_file(FAKE_ROOT_ID, "a.txt", &pattern(200_000, 3));
    let Some(m) = mount(fake) else { return };
    fs::write(m.p("Meu Drive/a.txt"), b"short").unwrap();
    m.push();
    same(&m.cloud("a.txt"), b"short", "m.cloud('a.txt')");
}

#[test]
fn in_place_patch_of_large_file() {
    let fake = FakeDrive::new();
    let data = pattern(700_000, 9);
    fake.ext_create_file(FAKE_ROOT_ID, "proj.tdr", &data);
    let Some(m) = mount(fake) else { return };
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(m.p("Meu Drive/proj.tdr"))
            .unwrap();
        f.seek(SeekFrom::Start(123_456)).unwrap();
        f.write_all(b"EDITED").unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(b"APPENDED").unwrap();
    }
    let mut expected = data.clone();
    expected[123_456..123_462].copy_from_slice(b"EDITED");
    expected.extend_from_slice(b"APPENDED");
    same(
        &fs::read(m.p("Meu Drive/proj.tdr")).unwrap(),
        &expected,
        "fs::read(m.p('Meu Drive/proj.tdr')).unwrap()",
    );
    m.push();
    same(&m.cloud("proj.tdr"), &expected, "m.cloud('proj.tdr')");
}

#[test]
fn backup_rename_then_new_file() {
    let fake = FakeDrive::new();
    fake.ext_create_file(FAKE_ROOT_ID, "doc.odt", b"one");
    let Some(m) = mount(fake) else { return };
    fs::rename(m.p("Meu Drive/doc.odt"), m.p("Meu Drive/doc.odt~")).unwrap();
    fs::write(m.p("Meu Drive/doc.odt"), b"two").unwrap();
    fs::remove_file(m.p("Meu Drive/doc.odt~")).unwrap();
    m.push();
    let live = m.fake.children(FAKE_ROOT_ID);
    assert_eq!(live.len(), 1);
    same(&m.cloud("doc.odt"), b"two", "m.cloud('doc.odt')");
}

#[test]
fn directories_and_moves() {
    let Some(m) = mount(FakeDrive::new()) else {
        return;
    };
    fs::create_dir_all(m.p("Meu Drive/a/b/c")).unwrap();
    fs::write(m.p("Meu Drive/a/b/c/f.txt"), b"deep").unwrap();
    fs::rename(m.p("Meu Drive/a/b"), m.p("Meu Drive/b-movido")).unwrap();
    assert_eq!(
        fs::read(m.p("Meu Drive/b-movido/c/f.txt")).unwrap(),
        b"deep"
    );
    assert!(
        fs::remove_dir(m.p("Meu Drive/b-movido")).is_err(),
        "not empty"
    );
    m.push();
    let moved = m.fake.find(FAKE_ROOT_ID, "b-movido").unwrap();
    let c = m.fake.find(&moved.id, "c").unwrap();
    let f = m.fake.find(&c.id, "f.txt").unwrap();
    same(
        &m.fake.content(&f.id).unwrap(),
        b"deep",
        "m.fake.content(&f.id).unwrap()",
    );
}

#[test]
fn many_files_copied_in() {
    let Some(m) = mount(FakeDrive::new()) else {
        return;
    };
    fs::create_dir(m.p("Meu Drive/lote")).unwrap();
    for i in 0..40 {
        fs::write(
            m.p(&format!("Meu Drive/lote/{i}.bin")),
            pattern(10_000 + i, i as u8),
        )
        .unwrap();
    }
    m.push();
    let lote = m.fake.find(FAKE_ROOT_ID, "lote").unwrap();
    for i in 0..40usize {
        let f = m.fake.find(&lote.id, &format!("{i}.bin")).unwrap();
        same(
            &m.fake.content(&f.id).unwrap(),
            &pattern(10_000 + i, i as u8),
            "m.fake.content(&f.id).unwrap()",
        );
    }
}

#[test]
fn google_doc_link_and_pin_xattr() {
    let fake = FakeDrive::new();
    fake.ext_create_google_doc(FAKE_ROOT_ID, "Orçamento");
    fake.ext_create_file(FAKE_ROOT_ID, "offline.bin", &pattern(1000, 2));
    let Some(m) = mount(fake) else { return };
    let mut s = String::new();
    File::open(m.p("Meu Drive/Orçamento.gdoc"))
        .unwrap()
        .read_to_string(&mut s)
        .unwrap();
    assert!(s.contains("docs.google.com"), "{s}");
    assert!(
        OpenOptions::new()
            .write(true)
            .open(m.p("Meu Drive/Orçamento.gdoc"))
            .is_err()
    );

    let out = std::process::Command::new("setfattr")
        .args(["-n", "user.lindrive.pinned", "-v", "1"])
        .arg(m.p("Meu Drive/offline.bin"))
        .output();
    if let Ok(out) = out {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        m.sync.fetch_pinned().unwrap();
        let st = std::process::Command::new("getfattr")
            .args(["--only-values", "-n", "user.lindrive.state"])
            .arg(m.p("Meu Drive/offline.bin"))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&st.stdout), "cached");
    }
}

#[test]
fn concurrent_readers_and_writer() {
    let fake = FakeDrive::new();
    let data = pattern(2_000_000, 4);
    fake.ext_create_file(FAKE_ROOT_ID, "shared.bin", &data);
    let Some(m) = mount(fake) else { return };
    let path = m.p("Meu Drive/shared.bin");
    std::thread::scope(|s| {
        for t in 0..6 {
            let path = path.clone();
            let data = &data;
            s.spawn(move || {
                let mut f = File::open(&path).unwrap();
                let mut buf = Vec::new();
                f.read_to_end(&mut buf).unwrap();
                same(&buf, data, &format!("reader {t}"));
            });
        }
    });
    fs::write(m.p("Meu Drive/novo.bin"), &data).unwrap();
    m.push();
    same(&m.cloud("novo.bin"), &data, "m.cloud('novo.bin')");
}

#[test]
fn tracedraw_style_save() {
    // Same sequence as TraceDraw's files.rs (replace_with).
    let fake = FakeDrive::new();
    let orig = fake.ext_create_file(FAKE_ROOT_ID, "logo.cdr", &pattern(80_000, 5));
    let Some(m) = mount(fake) else { return };
    let new = pattern(120_000, 77);
    let part = m.p("Meu Drive/logo.cdr.part");
    {
        let mut w = std::io::BufWriter::new(File::create(&part).unwrap());
        w.write_all(&new).unwrap();
        w.flush().unwrap();
        w.get_ref().sync_all().unwrap();
    }
    {
        let mut from = File::open(&part).unwrap();
        let mut to = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(m.p("Meu Drive/logo.cdr"))
            .unwrap();
        std::io::copy(&mut from, &mut to).unwrap();
        to.flush().unwrap();
        to.sync_all().unwrap();
    }
    fs::remove_file(&part).unwrap();
    same(&fs::read(m.p("Meu Drive/logo.cdr")).unwrap(), &new, "local");
    m.push();
    same(&m.fake.content(&orig.id).unwrap(), &new, "cloud");
    assert_eq!(m.fake.children(FAKE_ROOT_ID).len(), 1);
}
