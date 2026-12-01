//! Content cache: one sparse file per entry. Which parts are present is tracked in the
//! store (`chunks` table, or `complete` for the whole file).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use md5::{Digest, Md5};

use crate::model::Ino;

pub struct ContentCache {
    content_dir: PathBuf,
    staging_dir: PathBuf,
}

impl ContentCache {
    pub fn new(root: &Path) -> io::Result<Self> {
        let content_dir = root.join("content");
        let staging_dir = root.join("staging");
        fs::create_dir_all(&content_dir)?;
        fs::create_dir_all(&staging_dir)?;
        // Snapshots left by an interrupted upload are useless: the content is still in the
        // cache and the entry still marked for upload.
        for e in fs::read_dir(&staging_dir)? {
            let _ = fs::remove_file(e?.path());
        }
        Ok(Self {
            content_dir,
            staging_dir,
        })
    }

    pub fn path(&self, ino: Ino) -> PathBuf {
        self.content_dir.join(ino.to_string())
    }

    /// Opens (creating if needed) the cache file of `ino` for reading and writing.
    pub fn open(&self, ino: Ino) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path(ino))
    }

    pub fn exists(&self, ino: Ino) -> bool {
        self.path(ino).exists()
    }

    /// Creates an empty file of `size` bytes (sparse: takes no disk space until written).
    pub fn create_sparse(&self, ino: Ino, size: u64) -> io::Result<File> {
        let f = self.open(ino)?;
        f.set_len(size)?;
        Ok(f)
    }

    pub fn remove(&self, ino: Ino) -> io::Result<()> {
        match fs::remove_file(self.path(ino)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Bytes actually used on disk by the cache file.
    pub fn disk_usage(&self, ino: Ino) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(self.path(ino))
            .map(|m| m.blocks() * 512)
            .unwrap_or(0)
    }

    /// Copies the cache file to the staging area and returns its path and MD5 (hex).
    /// Later writes to the cache do not affect the snapshot.
    pub fn snapshot(&self, ino: Ino, generation: i64) -> io::Result<(PathBuf, String, u64)> {
        let dest = self.staging_dir.join(format!("{ino}.{generation}"));
        let mut src = File::open(self.path(ino))?;
        let mut dst = File::create(&dest)?;
        let mut hasher = Md5::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut total = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n])?;
            total += n as u64;
        }
        dst.sync_all()?;
        Ok((dest, hex::encode(hasher.finalize()), total))
    }

    /// Copies the cache file of `ino` to `dest` (used for the lost-and-found folder).
    pub fn copy_out(&self, ino: Ino, dest: &Path) -> io::Result<()> {
        if let Some(dir) = dest.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::copy(self.path(ino), dest)?;
        Ok(())
    }
}

/// MD5 (hex) of a whole file.
pub fn md5_file(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// `Write` adapter that writes sequentially into a file starting at an offset.
pub struct OffsetWriter<'a> {
    file: &'a File,
    offset: u64,
}

impl<'a> OffsetWriter<'a> {
    pub fn new(file: &'a File, offset: u64) -> Self {
        Self { file, offset }
    }
}

impl Write for OffsetWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write_all_at(buf, self.offset)?;
        self.offset += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
