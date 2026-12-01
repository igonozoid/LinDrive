//! FUSE adapter: translates kernel requests into [`lindrive_core::vfs::Vfs`] calls.
//! All file system rules live in the core; this crate only converts types.

use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr,
    Request, TimeOrNow, WriteFlags,
};
use lindrive_core::Error;
use lindrive_core::model::Kind;
use lindrive_core::vfs::{self, Attr, Vfs};
use tracing::debug;

pub use fuser::BackgroundSession;

/// How long the kernel may cache names and attributes. Short, because the cloud can change
/// them at any time.
const TTL: Duration = Duration::from_secs(1);

pub struct LinDriveFs {
    vfs: Arc<Vfs>,
    uid: u32,
    gid: u32,
}

impl LinDriveFs {
    pub fn new(vfs: Arc<Vfs>, uid: u32, gid: u32) -> Self {
        Self { vfs, uid, gid }
    }

    fn file_attr(&self, a: &Attr) -> FileAttr {
        let (kind, perm) = match a.kind {
            Kind::Dir => (FileType::Directory, if a.writable { 0o755 } else { 0o555 }),
            Kind::Shortcut => (FileType::Symlink, 0o777),
            Kind::File | Kind::GoogleDoc => (
                FileType::RegularFile,
                if a.writable { 0o644 } else { 0o444 },
            ),
        };
        FileAttr {
            ino: INodeNo(a.ino),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: a.mtime,
            mtime: a.mtime,
            ctime: a.mtime,
            crtime: a.mtime,
            kind,
            perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

fn errno(e: &Error) -> Errno {
    debug!("fuse error: {e}");
    Errno::from_i32(e.errno())
}

fn name_str(name: &OsStr) -> Result<&str, Errno> {
    name.to_str().ok_or(Errno::EINVAL)
}

fn open_flags(flags: i32) -> vfs::OpenFlags {
    let write = OpenFlags(flags).acc_mode() != OpenAccMode::O_RDONLY;
    vfs::OpenFlags {
        write,
        truncate: write && flags & libc::O_TRUNC != 0,
    }
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::Dir => FileType::Directory,
        Kind::Shortcut => FileType::Symlink,
        Kind::File | Kind::GoogleDoc => FileType::RegularFile,
    }
}

impl Filesystem for LinDriveFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let r = name_str(name).and_then(|n| self.vfs.lookup(parent.0, n).map_err(|e| errno(&e)));
        match r {
            Ok(a) => reply.entry(&TTL, &self.file_attr(&a), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.vfs.getattr(ino.0) {
            Ok(a) => reply.attr(&TTL, &self.file_attr(&a)),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        // Mode and ownership have no meaning in Drive: accepted and ignored, because
        // refusing them makes `cp -p` and some save dialogs fail.
        let mut result = self.vfs.getattr(ino.0);
        if let Some(size) = size {
            result = self.vfs.set_size(ino.0, size);
        }
        if result.is_ok()
            && let Some(t) = mtime
        {
            let t = match t {
                TimeOrNow::SpecificTime(t) => t,
                TimeOrNow::Now => SystemTime::now(),
            };
            result = self.vfs.set_mtime(ino.0, t);
        }
        match result {
            Ok(a) => reply.attr(&TTL, &self.file_attr(&a)),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.vfs.readlink(ino.0) {
            Ok(target) => reply.data(target.as_bytes()),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let r = name_str(name).and_then(|n| self.vfs.mkdir(parent.0, n).map_err(|e| errno(&e)));
        match r {
            Ok(a) => reply.entry(&TTL, &self.file_attr(&a), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match name_str(name).and_then(|n| self.vfs.unlink(parent.0, n).map_err(|e| errno(&e))) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match name_str(name).and_then(|n| self.vfs.rmdir(parent.0, n).map_err(|e| errno(&e))) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        if flags.contains(RenameFlags::RENAME_EXCHANGE)
            || flags.contains(RenameFlags::RENAME_WHITEOUT)
        {
            reply.error(Errno::EINVAL);
            return;
        }
        let no_replace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let r = name_str(name).and_then(|n| {
            let nn = name_str(newname)?;
            self.vfs
                .rename(parent.0, n, newparent.0, nn, no_replace)
                .map_err(|e| errno(&e))
        });
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        match self.vfs.open(ino.0, open_flags(flags.0)) {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.vfs.read(fh.0, offset, size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.vfs.write(fh.0, offset, data) {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        match self.vfs.release(fh.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.vfs.fsync(fh.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let entries = match self.vfs.readdir(ino.0) {
            Ok(v) => v,
            Err(e) => return reply.error(errno(&e)),
        };
        let parent = self
            .vfs
            .entry(ino.0)
            .ok()
            .and_then(|e| e.parent)
            .unwrap_or(ino.0);
        let all = [
            (ino.0, ".".to_owned(), Kind::Dir),
            (parent, "..".to_owned(), Kind::Dir),
        ]
        .into_iter()
        .chain(entries);
        for (i, (child, name, kind)) in all
            .enumerate()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        {
            if reply.add(INodeNo(child), i as u64 + 1, file_type(kind), name) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        // Real quota is not reported yet; values large enough for save dialogs.
        let blocks = 1u64 << 32;
        reply.statfs(
            blocks,
            blocks / 2,
            blocks / 2,
            1 << 24,
            1 << 23,
            4096,
            255,
            4096,
        );
    }

    fn setxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        match name_str(name).and_then(|n| self.vfs.setxattr(ino.0, n, value).map_err(|e| errno(&e)))
        {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let value = match name_str(name)
            .and_then(|n| self.vfs.getxattr(ino.0, n).map_err(|_| Errno::NO_XATTR))
        {
            Ok(v) => v,
            Err(e) => return reply.error(e),
        };
        reply_xattr(reply, size, &value);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        let mut buf = Vec::new();
        for n in self.vfs.listxattr() {
            buf.extend_from_slice(n.as_bytes());
            buf.push(0);
        }
        reply_xattr(reply, size, &buf);
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match name_str(name).and_then(|n| self.vfs.removexattr(ino.0, n).map_err(|e| errno(&e))) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let exclusive = flags & libc::O_EXCL != 0;
        let r = name_str(name).and_then(|n| {
            self.vfs
                .create_or_open(parent.0, n, open_flags(flags), exclusive)
                .map_err(|e| errno(&e))
        });
        match r {
            Ok((a, fh)) => reply.created(
                &TTL,
                &self.file_attr(&a),
                Generation(0),
                FileHandle(fh),
                FopenFlags::empty(),
            ),
            Err(e) => reply.error(e),
        }
    }

    fn fallocate(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        // Only plain allocation (mode 0) is supported: it may grow the file.
        if mode != 0 {
            return reply.error(Errno::from_i32(libc::EOPNOTSUPP));
        }
        let r = self.vfs.getattr(ino.0).and_then(|a| {
            let end = offset + length;
            if end > a.size {
                self.vfs.set_size(ino.0, end).map(|_| ())
            } else {
                Ok(())
            }
        });
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }
}

fn reply_xattr(reply: ReplyXattr, size: u32, value: &[u8]) {
    let len = u32::try_from(value.len()).unwrap_or(u32::MAX);
    if size == 0 {
        reply.size(len);
    } else if len > size {
        reply.error(Errno::ERANGE);
    } else {
        reply.data(value);
    }
}

/// Mount options used by LinDrive.
pub fn mount_config(threads: usize) -> Config {
    let mut c = Config::default();
    c.mount_options = vec![
        MountOption::FSName("lindrive".into()),
        MountOption::Subtype("lindrive".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
    ];
    c.n_threads = Some(threads.max(1));
    c.clone_fd = threads > 1;
    c
}

/// Mounts in background threads. The file system is unmounted when the returned session is
/// dropped (or with [`BackgroundSession::umount_and_join`]).
pub fn spawn_mount(
    vfs: Arc<Vfs>,
    mountpoint: &Path,
    threads: usize,
) -> io::Result<BackgroundSession> {
    let meta = std::fs::metadata(mountpoint)?;
    let fs = LinDriveFs::new(vfs, meta.uid(), meta.gid());
    fuser::spawn_mount(fs, mountpoint, &mount_config(threads))
}
