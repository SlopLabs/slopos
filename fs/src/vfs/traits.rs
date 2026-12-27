//! VFS trait definitions — the abstractions every filesystem implementation
//! must adhere to.

use slopos_abi::fs::inode_flags::FS_IMMUTABLE_FL;
use slopos_ostd::authority::{Cap, Seal};
use slopos_ostd::{KArc, KBox, KVec};

use crate::blockdev::BlockDevice;

/// Each filesystem maintains its own inode number space.
pub type InodeId = u64;

/// Whether two references name the same filesystem instance.
///
/// Compares data addresses, not whole fat pointers: the same instance coerced
/// to `&dyn FileSystem` in two crates gets two vtables, so `ptr::eq` would
/// call the two references different. Every filesystem here is a `static`, so
/// its address is its identity.
#[inline]
pub fn same_filesystem(a: &dyn FileSystem, b: &dyn FileSystem) -> bool {
    core::ptr::addr_eq(a as *const dyn FileSystem, b as *const dyn FileSystem)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FileType {
    Regular = 1,
    Directory = 2,
    CharDevice = 3,
    BlockDevice = 4,
    Symlink = 5,
    Pipe = 6,
    Socket = 7,
}

impl FileType {
    /// The permission bits a node created without asking for any gets.
    pub const fn default_mode(self) -> u16 {
        match self {
            Self::Directory => 0o755,
            _ => 0o644,
        }
    }

    /// The `S_IFMT` field of a POSIX `st_mode`.
    pub const fn to_s_ifmt(self) -> u32 {
        use slopos_abi::fs::{S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFREG, S_IFSOCK};
        match self {
            Self::Regular => S_IFREG,
            Self::Directory => S_IFDIR,
            Self::CharDevice => S_IFCHR,
            Self::BlockDevice => S_IFBLK,
            Self::Symlink => S_IFLNK,
            Self::Pipe => S_IFIFO,
            Self::Socket => S_IFSOCK,
        }
    }

    /// `getdents64`'s `d_type`.
    pub const fn to_dt(self) -> u8 {
        use slopos_abi::fs::{DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK, DT_REG, DT_SOCK};
        match self {
            Self::Regular => DT_REG,
            Self::Directory => DT_DIR,
            Self::CharDevice => DT_CHR,
            Self::BlockDevice => DT_BLK,
            Self::Symlink => DT_LNK,
            Self::Pipe => DT_FIFO,
            Self::Socket => DT_SOCK,
        }
    }
}

/// A file time as `stat(2)` reports it: seconds from the Unix epoch and the
/// nanoseconds past them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timestamp {
    pub secs: i64,
    pub nanos: u32,
}

impl Timestamp {
    pub const UNSET: Self = Self { secs: 0, nanos: 0 };

    pub const fn from_secs(secs: i64) -> Self {
        Self { secs, nanos: 0 }
    }

    /// The wall clock, or `None` when the boot established none.
    pub fn now() -> Option<Self> {
        slopos_kernel_services::clock::realtime_timespec().map(|(secs, nanos)| Self { secs, nanos })
    }
}

#[derive(Debug, Clone)]
pub struct FileStat {
    pub inode: InodeId,
    pub file_type: FileType,
    pub size: u64,
    pub mode: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub atime: Timestamp,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
    pub dev_major: u32,
    pub dev_minor: u32,
    /// The inode refuses every mutation: write, truncate, unlink, rename,
    /// being renamed over, and any change to its mode. Every inode of the base
    /// is sealed; on a writable volume only the `Seal` capability moves it.
    pub sealed: bool,
}

impl FileStat {
    /// The single producer of a [`UserFsStat`] from a [`FileStat`]: one
    /// mapping of the type bits is what keeps a regular file from reporting as
    /// a directory.
    ///
    /// [`UserFsStat`]: slopos_abi::fs::UserFsStat
    pub fn fill_user_stat(&self, out: &mut slopos_abi::fs::UserFsStat) {
        use slopos_abi::syscall::types::Timespec;

        let secs = |t: Timestamp| Timespec {
            tv_sec: t.secs,
            tv_nsec: i64::from(t.nanos),
        };

        out.st_dev = 0;
        out.st_ino = self.inode;
        out.st_nlink = u64::from(self.nlink);
        out.st_mode = self.file_type.to_s_ifmt() | u32::from(self.mode & 0o7777);
        out.st_uid = self.uid;
        out.st_gid = self.gid;
        out._pad0 = 0;
        out.st_rdev = slopos_abi::fs::makedev(self.dev_major, self.dev_minor);
        out.st_size = i64::try_from(self.size).unwrap_or(i64::MAX);
        out.st_blksize = 4096;
        out.st_blocks = i64::try_from(self.size.div_ceil(512)).unwrap_or(i64::MAX);
        out.st_atim = secs(self.atime);
        out.st_mtim = secs(self.mtime);
        out.st_ctim = secs(self.ctime);
        out._reserved = [0; 3];
    }

    pub const fn new_file(inode: InodeId, size: u64) -> Self {
        Self {
            inode,
            file_type: FileType::Regular,
            size,
            mode: 0o644,
            nlink: 1,
            uid: 0,
            gid: 0,
            atime: Timestamp::UNSET,
            mtime: Timestamp::UNSET,
            ctime: Timestamp::UNSET,
            dev_major: 0,
            dev_minor: 0,
            sealed: false,
        }
    }

    pub const fn new_directory(inode: InodeId) -> Self {
        Self {
            inode,
            file_type: FileType::Directory,
            size: 0,
            mode: 0o755,
            nlink: 2,
            uid: 0,
            gid: 0,
            atime: Timestamp::UNSET,
            mtime: Timestamp::UNSET,
            ctime: Timestamp::UNSET,
            dev_major: 0,
            dev_minor: 0,
            sealed: false,
        }
    }

    pub const fn new_char_device(inode: InodeId, major: u32, minor: u32) -> Self {
        Self {
            inode,
            file_type: FileType::CharDevice,
            size: 0,
            mode: 0o666,
            nlink: 1,
            uid: 0,
            gid: 0,
            atime: Timestamp::UNSET,
            mtime: Timestamp::UNSET,
            ctime: Timestamp::UNSET,
            dev_major: major,
            dev_minor: minor,
            sealed: false,
        }
    }

    /// A block device node; `size` is the device's capacity in bytes.
    ///
    /// `0o660` rather than a character device's `0o666`: the raw disk bypasses
    /// every filesystem permission check above it.
    pub const fn new_block_device(inode: InodeId, size: u64, major: u32, minor: u32) -> Self {
        Self {
            inode,
            file_type: FileType::BlockDevice,
            size,
            mode: 0o660,
            nlink: 1,
            uid: 0,
            gid: 0,
            atime: Timestamp::UNSET,
            mtime: Timestamp::UNSET,
            ctime: Timestamp::UNSET,
            dev_major: major,
            dev_minor: minor,
            sealed: false,
        }
    }
}

/// What a filesystem knows about its own capacity, as `statfs(2)` asks for it.
/// Block counts are in units of [`Self::block_size`]; a filesystem with no
/// block accounting reports zeros rather than inventing a geometry.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsStats {
    pub magic: u64,
    pub block_size: u32,
    pub blocks: u64,
    pub blocks_free: u64,
    /// Free blocks an unprivileged caller can actually spend: `blocks_free`
    /// less whatever reserve the allocator enforces.
    pub blocks_available: u64,
    pub inodes: u64,
    pub inodes_free: u64,
    pub max_name_len: u32,
    /// The filesystem refuses mutation independently of its mount flags.
    pub read_only: bool,
}

pub type VfsResult<T> = Result<T, VfsError>;

/// Who a new inode belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

impl Owner {
    pub const ROOT: Self = Self { uid: 0, gid: 0 };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsError {
    NotFound,
    NotDirectory,
    NotFile,
    IsDirectory,
    /// The mode bits refuse the caller. `EACCES`.
    PermissionDenied,
    /// The caller is not the owner the operation needs. `EPERM`.
    NotPermitted,
    /// The mount, the filesystem or the device refuses every mutation.
    ReadOnly,
    NoSpace,
    IoError,
    InvalidPath,
    AlreadyExists,
    NotEmpty,
    CrossDevice,
    NotSupported,
    /// A hard-link count that cannot grow. `EMLINK`.
    TooManyLinks,
    /// Resolution hit the symlink budget. `ELOOP`, never to be confused with
    /// [`TooManyLinks`](Self::TooManyLinks)'s `EMLINK`.
    TooManySymlinks,
    NameTooLong,
    InvalidArgument,
    BadFileDescriptor,
    Busy,
    /// The calling task was aborted while waiting for the filesystem.
    Interrupted,
    /// The kernel had no memory for it; the device and the file are fine.
    NoMemory,
    /// The name no longer names the inode the caller looked up, and nothing was
    /// changed: the caller looks again.
    Renamed,
    /// The node is one no file can be opened on, a socket's. `ENXIO`.
    NoDevice,
}

impl VfsError {
    pub fn to_errno(self) -> slopos_abi::Errno {
        use slopos_abi::Errno;
        match self {
            Self::NotFound => Errno::ENOENT,
            Self::NotDirectory => Errno::ENOTDIR,
            Self::NotFile => Errno::EINVAL,
            Self::IsDirectory => Errno::EISDIR,
            Self::PermissionDenied => Errno::EACCES,
            Self::NotPermitted => Errno::EPERM,
            Self::ReadOnly => Errno::EROFS,
            Self::NoSpace => Errno::ENOSPC,
            Self::IoError => Errno::EIO,
            Self::InvalidPath => Errno::EINVAL,
            Self::AlreadyExists => Errno::EEXIST,
            Self::NotEmpty => Errno::ENOTEMPTY,
            Self::CrossDevice => Errno::EXDEV,
            Self::NotSupported => Errno::EOPNOTSUPP,
            Self::TooManyLinks => Errno::EMLINK,
            Self::TooManySymlinks => Errno::ELOOP,
            Self::NameTooLong => Errno::ENAMETOOLONG,
            Self::InvalidArgument => Errno::EINVAL,
            Self::BadFileDescriptor => Errno::EBADF,
            Self::Busy => Errno::EBUSY,
            Self::Interrupted => Errno::EINTR,
            Self::NoMemory => Errno::ENOMEM,
            Self::Renamed => Errno::EAGAIN,
            Self::NoDevice => Errno::ENXIO,
        }
    }
}

/// The inode a removal expects behind a name, and what losing its last name
/// does to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Victim {
    pub inode: InodeId,
    /// A descriptor or a mapping holds it: its contents outlive the name.
    pub held: bool,
}

/// What a removal made of the inode it took a name from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removed {
    /// It has another name, or no name was taken.
    Kept,
    /// It is gone, and its number may name another file by now.
    Freed,
    /// Its last name is gone, and [`FileSystem::release_detached`] is owed.
    Deferred,
}

/// A piece of a file that lies whole on its filesystem's device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileRun {
    /// The file byte it starts at.
    pub at: u64,
    /// The device byte it starts at.
    pub device_at: u64,
    pub len: u64,
}

/// Where a file's bytes lie on its filesystem's device, for a reader that
/// reads them there itself: [`FileSystem::file_runs`].
pub struct FileRuns {
    pub device: KArc<KBox<dyn BlockDevice + Send + Sync>>,
    /// Back to back from the file's first byte to its last.
    pub runs: KVec<FileRun>,
}

/// A filesystem implementation. Operations are inode-based; path resolution is
/// handled by the VFS layer above.
pub trait FileSystem: Send + Sync {
    fn name(&self) -> &'static str;

    fn root_inode(&self) -> InodeId;

    /// Look up a child of `parent`; `name` carries no path separators.
    fn lookup(&self, parent: InodeId, name: &[u8]) -> VfsResult<InodeId>;

    fn stat(&self, inode: InodeId) -> VfsResult<FileStat>;

    /// `buf` is always kernel memory: the [`FileOps`] layer above stages
    /// user-space I/O, so filesystem code never touches a user address. The
    /// count read may be short at EOF.
    fn read(&self, inode: InodeId, offset: u64, buf: &mut [u8]) -> VfsResult<usize>;

    /// [`Self::read`] from `offset` into `pages` back to back, as if they were
    /// one buffer: each is filled whole before the next is begun. Answers the
    /// bytes written counting from the start of `pages[0]`, short only at EOF;
    /// nothing past that count is touched. The page-set fill reads into frames
    /// the allocator did not scrub and zeroes exactly what lies past the count,
    /// so a count larger than what was written publishes stale memory.
    ///
    /// The default loops [`Self::read`]; a filesystem overrides it to take its
    /// lock once for the whole window.
    fn read_pages(&self, inode: InodeId, offset: u64, pages: &mut [&mut [u8]]) -> VfsResult<usize> {
        let mut done = 0usize;
        for page in pages.iter_mut() {
            let mut filled = 0usize;
            while filled < page.len() {
                let n = self.read(inode, offset + done as u64, &mut page[filled..])?;
                if n == 0 {
                    return Ok(done);
                }
                // The count is what the fill trusts; a read over-reporting must
                // not stretch it past the bytes actually written.
                let n = n.min(page.len() - filled);
                filled += n;
                done += n;
            }
        }
        Ok(done)
    }

    /// `buf` is always kernel memory: the [`FileOps`] layer above stages
    /// user-space I/O, so filesystem code never touches a user address.
    fn write(&self, inode: InodeId, offset: u64, buf: &[u8]) -> VfsResult<usize>;

    /// Create an entry under `parent`, owned by `owner`, with the permission
    /// bits `mode`. `file_type` is `Regular`, `Directory` or `Pipe`.
    fn create_owned(
        &self,
        parent: InodeId,
        name: &[u8],
        file_type: FileType,
        owner: Owner,
        mode: u16,
    ) -> VfsResult<InodeId>;

    /// [`Self::create_owned`] for uid 0, with the default mode.
    fn create(&self, parent: InodeId, name: &[u8], file_type: FileType) -> VfsResult<InodeId> {
        self.create_owned(
            parent,
            name,
            file_type,
            Owner::ROOT,
            file_type.default_mode(),
        )
    }

    /// Remove a non-directory entry. A directory is `EISDIR`; use
    /// [`Self::rmdir`].
    fn unlink(&self, parent: InodeId, name: &[u8]) -> VfsResult<()>;

    /// [`Self::unlink`] of a name the caller looked up, keeping the inode's
    /// contents when `victim` is held and the name was its last — POSIX's rule
    /// for a file still held by an open descriptor.
    ///
    /// Whether the inode is held was decided for the one looked up, so a name
    /// that names another by now is [`VfsError::Renamed`] with nothing changed,
    /// checked under the lock that removes it.
    ///
    /// The default checks before it removes and frees at once, which suits only
    /// a filesystem whose names cannot be rebound. One whose files can be
    /// removed must override this, or an `unlink` hands a live descriptor's
    /// blocks to the next allocation.
    fn unlink_victim(&self, parent: InodeId, name: &[u8], victim: Victim) -> VfsResult<Removed> {
        if self.lookup(parent, name)? != victim.inode {
            return Err(VfsError::Renamed);
        }
        self.unlink(parent, name).map(|()| Removed::Freed)
    }

    /// Complete the free a removal answered [`Removed::Deferred`] for.
    ///
    /// Must be idempotent and must refuse an inode that has regained a link:
    /// the record naming it is in-memory state that a crash loses, so this can
    /// be reached for an inode a previous boot's `e2fsck` already reclaimed.
    fn release_detached(&self, inode: InodeId) -> VfsResult<()> {
        let _ = inode;
        Ok(())
    }

    /// Whether [`Self::release_detached`] can block.
    ///
    /// This decides *where* the deferred free runs. A filesystem that answers
    /// `false` has its frees run inline at the last close, under whatever the
    /// closing context is — which for an in-memory filesystem is the only
    /// thing that reclaims the space at all, since nothing else drains it. One
    /// that answers `true` has them deferred to its own writeback thread,
    /// because the last close can be a descriptor dropping on the task-exit
    /// path, under a preempt guard, where a sleeping mutex and a park on block
    /// I/O are not available.
    ///
    /// The default is `true`: a filesystem that has not thought about it must
    /// not get its frees run somewhere they can deadlock.
    fn release_detached_blocks(&self) -> bool {
        true
    }

    /// Wake whatever thread runs this filesystem's deferred frees, answering
    /// whether there is one.
    ///
    /// Only consulted when [`Self::release_detached_blocks`] is `true`, and
    /// then it must be: a filesystem that defers a free with nothing to run it
    /// leaks the record. The default `false` is what makes that a reported
    /// wiring mistake instead of a silent leak — overriding `unlink_victim`
    /// alone, which the doc above invites, must not be able to produce one.
    fn wake_for_detached(&self) -> bool {
        false
    }

    /// Remove an empty directory entry, `rmdir(2)`'s semantics.
    ///
    /// Defaults to [`Self::unlink`] for filesystems that make no distinction;
    /// they already refuse a non-empty directory there.
    fn rmdir(&self, parent: InodeId, name: &[u8]) -> VfsResult<()> {
        self.unlink(parent, name)
    }

    /// Iterate directory entries from `offset`, stopping when the callback
    /// returns false; answers the number of entries visited.
    fn readdir(
        &self,
        inode: InodeId,
        offset: usize,
        callback: &mut dyn FnMut(&[u8], InodeId, FileType) -> bool,
    ) -> VfsResult<usize>;

    /// Iterate from an opaque cookie, handing the callback the cookie that
    /// resumes *after* each entry, and answering the cookie the walk reached.
    /// A cookie of 0 starts at the beginning.
    ///
    /// This is what a directory larger than one listing buffer is paged over.
    /// The value is the filesystem's own — ext4 uses a byte offset into the
    /// directory's data, which an unrelated create or unlink does not shift,
    /// where an ordinal would.
    ///
    /// The default counts ordinals through [`Self::readdir`], which is correct
    /// only for a filesystem whose entries do not move *and* whose `readdir`
    /// invokes the callback for every index it advances past. One that skips
    /// an entry silently leaves this cookie lagging its own index, so the next
    /// page repeats a name; such a filesystem must override this. It is also
    /// O(n²) over a paged walk, which is the other reason ext4 overrides it.
    fn readdir_cookie(
        &self,
        inode: InodeId,
        cookie: u64,
        callback: &mut dyn FnMut(u64, &[u8], InodeId, FileType) -> bool,
    ) -> VfsResult<u64> {
        let start = usize::try_from(cookie).map_err(|_| VfsError::InvalidArgument)?;
        let mut next = cookie;
        self.readdir(inode, start, &mut |name, ino, ft| {
            next += 1;
            callback(next, name, ino, ft)
        })?;
        Ok(next)
    }

    /// Truncate or extend a file; an extension zero-fills on the filesystems
    /// that support one.
    fn truncate(&self, inode: InodeId, size: u64) -> VfsResult<()> {
        let _ = (inode, size);
        Err(VfsError::NotSupported)
    }

    /// Rename/move an entry within the same filesystem.
    ///
    /// # Errors
    /// * `NotFound` - Source entry doesn't exist
    /// * `NotDirectory` - Parent is not a directory
    /// * `AlreadyExists` - Destination name already exists (overwrite not supported)
    /// * `NotSupported` - Filesystem doesn't support rename
    fn rename(
        &self,
        old_parent: InodeId,
        old_name: &[u8],
        new_parent: InodeId,
        new_name: &[u8],
    ) -> VfsResult<()> {
        let _ = (old_parent, old_name, new_parent, new_name);
        Err(VfsError::NotSupported)
    }

    /// [`Self::rename`] where the caller looked the destination up, and found
    /// `displaced` or no name: [`Self::unlink_victim`]'s rules for what the
    /// name displaces, and its answer.
    fn rename_over(
        &self,
        old_parent: InodeId,
        old_name: &[u8],
        new_parent: InodeId,
        new_name: &[u8],
        displaced: Option<Victim>,
    ) -> VfsResult<Removed> {
        let found = match self.lookup(new_parent, new_name) {
            Ok(inode) => Some(inode),
            Err(VfsError::NotFound) => None,
            Err(e) => return Err(e),
        };
        if found != displaced.map(|victim| victim.inode) {
            return Err(VfsError::Renamed);
        }
        self.rename(old_parent, old_name, new_parent, new_name)?;
        Ok(match displaced {
            Some(_) => Removed::Freed,
            None => Removed::Kept,
        })
    }

    fn readlink(&self, inode: InodeId, buf: &mut [u8]) -> VfsResult<usize> {
        let _ = (inode, buf);
        Err(VfsError::NotSupported)
    }

    fn symlink(
        &self,
        parent: InodeId,
        name: &[u8],
        target: &[u8],
        owner: Owner,
    ) -> VfsResult<InodeId> {
        let _ = (parent, name, target, owner);
        Err(VfsError::NotSupported)
    }

    /// A second directory entry for an existing inode. The resolver has
    /// already refused a directory and a cross-mount pair.
    fn link(&self, parent: InodeId, name: &[u8], target: InodeId) -> VfsResult<()> {
        let _ = (parent, name, target);
        Err(VfsError::NotSupported)
    }

    /// Set an inode's times; `None` leaves a field alone, which is
    /// `UTIME_OMIT`. A filesystem keeps what precision its format has.
    ///
    /// Refuses rather than no-opping: a build system that cannot set an mtime
    /// must find out.
    fn set_times(
        &self,
        inode: InodeId,
        atime: Option<Timestamp>,
        mtime: Option<Timestamp>,
    ) -> VfsResult<()> {
        let _ = (inode, atime, mtime);
        Err(VfsError::NotSupported)
    }

    /// Seal an inode against every future mutation. Only
    /// [`Self::set_inode_flags`], with the `Seal` capability, unseals.
    /// Defaults to a refusal rather than a no-op, so a filesystem that cannot
    /// store the bit says so instead of leaving the caller falsely reassured.
    fn set_sealed(&self, inode: InodeId) -> VfsResult<()> {
        let _ = inode;
        Err(VfsError::NotSupported)
    }

    /// Set an inode's permission bits: `chmod(2)`, and the initramfs loader
    /// restoring the executable bit `create` dropped (it defaults regular
    /// files to `0o644`).
    ///
    /// Defaults to a refusal rather than a no-op, for the reason
    /// [`Self::set_sealed`] gives: a filesystem with no mutable mode bits
    /// reporting success would tell userland it had tightened permissions it
    /// never touched.
    fn set_mode(&self, inode: InodeId, mode: u16) -> VfsResult<()> {
        let _ = (inode, mode);
        Err(VfsError::NotSupported)
    }

    /// Give an inode a new owner and group; `None` keeps the one it has.
    /// Refuses rather than no-opping, for the reason [`Self::set_mode`] gives.
    fn set_owner(&self, inode: InodeId, uid: Option<u32>, gid: Option<u32>) -> VfsResult<()> {
        let _ = (inode, uid, gid);
        Err(VfsError::NotSupported)
    }

    /// The inode flags `FS_IOC_GETFLAGS` reports, in ext4's encoding. By
    /// default the seal alone, which every filesystem's `stat` answers.
    fn inode_flags(&self, inode: InodeId) -> VfsResult<u32> {
        let sealed = self.stat(inode)?.sealed;
        Ok(if sealed { FS_IMMUTABLE_FL } else { 0 })
    }

    /// Make the inode's flags `flags`, for `FS_IOC_SETFLAGS`. A change to a
    /// flag the filesystem does not keep is refused rather than dropped, and
    /// a change to the seal needs `seal`. By default only sealing is a change
    /// the filesystem can make.
    fn set_inode_flags(
        &self,
        inode: InodeId,
        flags: u32,
        seal: Option<&Cap<'_, Seal>>,
    ) -> VfsResult<()> {
        match self.inode_flags(inode)? ^ flags {
            0 => Ok(()),
            FS_IMMUTABLE_FL if flags & FS_IMMUTABLE_FL != 0 && seal.is_some() => {
                self.set_sealed(inode)
            }
            FS_IMMUTABLE_FL if seal.is_none() => Err(VfsError::PermissionDenied),
            _ => Err(VfsError::NotSupported),
        }
    }

    /// The capacity of the volume holding `inode`, for `statfs(2)`: one
    /// instance may serve several, as the base's generations and the
    /// activations are.
    ///
    /// Refuses rather than reporting zeros, which would claim a filesystem
    /// with no space, no inodes and no name limit; devfs deliberately keeps
    /// this default.
    fn statfs(&self, _inode: InodeId) -> VfsResult<FsStats> {
        Err(VfsError::NotSupported)
    }

    /// Sync metadata and data to backing store; a no-op for in-memory
    /// filesystems.
    fn sync(&self) -> VfsResult<()> {
        Ok(())
    }

    /// Commit one inode rather than the whole filesystem — `fsync(2)`'s scope,
    /// and `fdatasync(2)`'s when `data_only`.
    ///
    /// Defaults to [`Self::sync`], which is correct but coarse: a filesystem
    /// with no per-inode writeback still owes the caller durability, and
    /// committing more than was asked never breaks the guarantee. What it
    /// costs is the stall, which is the whole reason to override this.
    fn sync_inode(&self, inode: InodeId, data_only: bool) -> VfsResult<()> {
        let _ = (inode, data_only);
        self.sync()
    }

    /// Where sealed `inode`'s bytes lie on this filesystem's device, every
    /// one at its home there: `None` for a file that is not sealed, has a
    /// hole, or has bytes not yet written home, and for a filesystem with no
    /// device. A seal can be taken off, so a reader holds what it reads to
    /// something of its own, as an activation holds it to its tree.
    fn file_runs(&self, inode: InodeId) -> VfsResult<Option<FileRuns>> {
        let _ = inode;
        Ok(None)
    }
}
