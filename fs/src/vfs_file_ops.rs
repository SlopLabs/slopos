use slopos_abi::Errno;
use slopos_abi::file_ops::{FileKind, FileOps};
use slopos_abi::fs::UserFsStat;
use slopos_abi::io::{IO_FILE_BATCH_SIZE, IO_STAGING_SIZE, IoBufRead, IoBufWrite};
use slopos_abi::quota::ObjectRow;
use slopos_abi::syscall::{POLLIN, POLLOUT};
use slopos_ostd::KArc;
use slopos_ostd::handle::{Handle, HandleTable};
use slopos_ostd::lock_class;
use slopos_ostd::process::quota::{Charge, FileBacking, try_charge};
use slopos_ostd::process::{AccountId, Program};
use slopos_ostd::sync::{LOCK_LEVEL_REGISTRY, SpinLock};

use crate::fileio::OpenMode;

use crate::vfs::traits::same_filesystem;
use crate::vfs::{FileSystem, InodeId};

/// Open vnodes system-wide — this kernel's `fs.file-max`.
///
/// Must stay well above the per-process descriptor limit: at parity, one
/// process opening its full allowance exhausts the table for every other
/// process on the machine.
pub(crate) const MAX_OPEN_VNODES: usize = 16384;

const _: () = assert!(MAX_OPEN_VNODES >= 4 * slopos_abi::quota::MAX_PROCESS_FDS);

/// Slot-index bit width in the packed fd handle; the remaining bits hold the
/// generation (see [`Handle::pack`]).
const SLOT_BITS: u32 = 14;

const _: () = assert!(
    MAX_OPEN_VNODES <= 1 << SLOT_BITS,
    "MAX_OPEN_VNODES exceeds what SLOT_BITS can address in a packed handle"
);

/// One open vnode. The slot index and generation are owned by the
/// [`HandleTable`], so a handle whose slot has been recycled resolves to a
/// typed miss.
struct OpenVnode {
    fs: &'static dyn FileSystem,
    inode: InodeId,
}

static OPEN_VNODES: SpinLock<Option<HandleTable<OpenVnode>>> =
    SpinLock::new(None, lock_class!("OPEN_VNODES", LOCK_LEVEL_REGISTRY));

fn with_table<R>(f: impl FnOnce(&mut HandleTable<OpenVnode>) -> R) -> R {
    let mut guard = OPEN_VNODES.lock();
    let table = guard.get_or_insert_with(|| {
        HandleTable::with_fixed_capacity(MAX_OPEN_VNODES).expect("vnode table alloc")
    });
    f(table)
}

/// Resolve a packed fd handle to its `(filesystem, inode)`, releasing the
/// table lock before the caller performs the (possibly blocking) I/O.
fn resolve(handle: usize) -> Option<(&'static dyn FileSystem, InodeId)> {
    let h = Handle::<OpenVnode>::unpack(handle, SLOT_BITS);
    with_table(|t| t.get(h).map(|v| (v.fs, v.inode)).ok())
}

/// The capacity of the filesystem behind an open vnode handle — `fstatfs(2)`.
/// `None` when the handle names no live vnode, which the caller reports as
/// `EBADF`.
pub fn vfs_file_statfs(handle: usize) -> Option<crate::vfs::VfsResult<crate::vfs::FsStats>> {
    let (fs, inode) = resolve(handle)?;
    Some(fs.statfs(inode))
}

/// The `(filesystem, inode)` an open vnode handle names, for `mmap(2)`: a
/// file mapping is keyed on the inode, not on the descriptor that opened it.
pub fn vfs_file_inode(handle: usize) -> Option<(&'static dyn FileSystem, InodeId)> {
    resolve(handle)
}

pub struct VfsFileOps;

pub static VFS_FILE_OPS: VfsFileOps = VfsFileOps;

pub fn vfs_open_handle_flags(
    path: &[u8],
    flags: crate::vfs::ops::VfsOpenFlags,
) -> Result<usize, slopos_abi::Errno> {
    vfs_open_handle_flags_at(
        path,
        b"/",
        flags,
        crate::vfs::path::RESOLVE_FOLLOW,
        &crate::vfs::Subject::KERNEL,
        None,
    )
    .map(|opened| opened.handle)
}

/// A registered vnode handle; a FIFO opens as a pipe, not through the filesystem.
pub struct OpenedVnode {
    pub handle: usize,
    pub fifo: bool,
}

pub fn vfs_open_handle_flags_at(
    path: &[u8],
    cwd: &[u8],
    flags: crate::vfs::ops::VfsOpenFlags,
    resolve_flags: u32,
    who: &crate::vfs::Subject,
    create_mode: Option<u16>,
) -> Result<OpenedVnode, slopos_abi::Errno> {
    // A create may have *just* made this name: re-resolving it would be a
    // second lookup of something this call itself is responsible for.
    let created = flags.create;
    // `rename(2)` keeps the name it replaces visible throughout, so an open
    // that lost the name between two of its steps walks again: the inode the
    // walk found may be gone before the walk reads it, or refused once its
    // removal begins. A name that is truly gone is gone on the next walk too.
    // An exclusive create answers for the file it made alone.
    let retry = !flags.exclusive;
    for _ in 0..RACED_WALKS {
        let opened = match crate::vfs::ops::vfs_open_flags_at(
            path,
            cwd,
            flags,
            resolve_flags,
            who,
            create_mode,
        ) {
            Ok(opened) => opened,
            Err(crate::vfs::VfsError::NotFound)
                if retry
                    && crate::vfs::path::resolve_path_at(path, cwd, resolve_flags, who).is_ok() =>
            {
                continue;
            }
            Err(e) => return Err(e.to_errno()),
        };
        let registered = register_vnode(
            path,
            cwd,
            resolve_flags,
            who,
            opened.fs,
            opened.inode,
            created,
        );
        match registered {
            Err(slopos_abi::Errno::ENOENT) if retry => {
                if crate::vfs::orphan::await_removal(opened.fs, opened.inode).is_err() {
                    return Err(slopos_abi::Errno::EINTR);
                }
            }
            registered => {
                return registered.map(|handle| OpenedVnode {
                    handle,
                    fifo: opened.file_type == crate::vfs::FileType::Pipe,
                });
            }
        }
    }
    Err(slopos_abi::Errno::ENOENT)
}

/// Walks an open takes before a name that keeps changing under it is gone.
const RACED_WALKS: usize = 8;

/// Open an existing directory as a vnode handle — what a `dirfd` and
/// `getdents64` need, and what [`crate::vfs::ops::vfs_open_flags_at`] refuses
/// by design.
///
/// The [`CanonPath`](crate::vfs::CanonPath) is the path the walk *ended* on,
/// not a lexical canonicalisation: with `/tmp/link -> /real/dir`,
/// `openat(dirfd, "../sibling")` has to name `/real/sibling`.
pub fn vfs_open_dir_handle_at(
    path: &[u8],
    cwd: &[u8],
    resolve_flags: u32,
    who: &crate::vfs::Subject,
) -> Result<(usize, crate::vfs::CanonPath), slopos_abi::Errno> {
    let (resolved, canon) = crate::vfs::path::resolve_path_canon_at(path, cwd, resolve_flags, who)
        .map_err(|e| e.to_errno())?;
    if !resolved.perm.is_dir {
        return Err(slopos_abi::Errno::ENOTDIR);
    }
    resolved
        .perm
        .check(who, crate::vfs::Perm::Read)
        .map_err(|e| e.to_errno())?;
    let handle = register_vnode(
        path,
        cwd,
        resolve_flags,
        who,
        resolved.fs,
        resolved.inode,
        false,
    )?;
    Ok((handle, canon))
}

fn register_vnode(
    path: &[u8],
    cwd: &[u8],
    resolve_flags: u32,
    who: &crate::vfs::Subject,
    fs: &'static dyn FileSystem,
    inode: InodeId,
    created: bool,
) -> Result<usize, slopos_abi::Errno> {
    // Before the table row exists, and a failure fails the open: an untracked
    // descriptor reads to `unlink` as an unreferenced inode, which is the one
    // error that frees a file somebody is reading. A refusal because the inode
    // is detached is a name that is gone — `ENOENT`; only a full table is
    // `ENFILE`.
    if let Err(e) = crate::vfs::orphan::open_ref(fs, inode) {
        return Err(match e {
            crate::vfs::orphan::OpenRefError::Detached => slopos_abi::Errno::ENOENT,
            crate::vfs::orphan::OpenRefError::TableFull => slopos_abi::Errno::ENFILE,
        });
    }
    // Between the walk above and `open_ref` nothing held the inode: an
    // `unlink` landing in that window frees it, and ext4's `InodeId` is a bare
    // inode number with no generation, so this descriptor would name whatever
    // file got the number next. The re-check does not close the window — an
    // inode reallocated *and* re-bound to this same path still passes — but it
    // does close the case that matters, where the name is gone.
    // A base or activation inode is never reused: an open keeps the
    // generation its walk found while that is resident.
    let gone = if crate::basefs::program_of(fs, inode) != Program::Other {
        fs.stat(inode).is_err()
    } else {
        !still_resolves(path, cwd, resolve_flags, who, fs, inode)
    };
    if !created && gone {
        crate::vfs::orphan::close_ref(fs, inode);
        return Err(slopos_abi::Errno::ENOENT);
    }

    let inserted = with_table(|t| {
        t.insert(OpenVnode { fs, inode })
            .map(|h| h.pack(SLOT_BITS))
            .map_err(|_| slopos_abi::Errno::ENFILE)
    });
    if inserted.is_err() {
        crate::vfs::orphan::close_ref(fs, inode);
    }
    inserted
}

/// Whether `path` still names exactly `(fs, inode)`.
#[inline(never)]
fn still_resolves(
    path: &[u8],
    cwd: &[u8],
    resolve_flags: u32,
    who: &crate::vfs::Subject,
    fs: &'static dyn FileSystem,
    inode: InodeId,
) -> bool {
    match crate::vfs::path::resolve_path_at(path, cwd, resolve_flags, who) {
        Ok(again) => again.inode == inode && same_filesystem(again.fs, fs),
        Err(_) => false,
    }
}

/// Whether `path` still names the directory an open vnode handle holds.
///
/// A `dirfd`'s resolution base is a path, and between the `openat` that stored
/// it and a later `*at` call another process can rename that directory away
/// and put a different one at the same name. `false` is the caller's `ESTALE`.
pub fn vfs_dir_handle_still_names(handle: usize, path: &[u8]) -> bool {
    let Some((fs, inode)) = resolve(handle) else {
        return false;
    };
    // A switch or a replacement moves every directory of the base or an
    // activation to another generation's inode at the same path.
    let attested = crate::basefs::program_of(fs, inode);
    if attested != Program::Other {
        return crate::vfs::path::resolve_path_at(
            path,
            b"/",
            crate::vfs::path::RESOLVE_FOLLOW,
            &crate::vfs::Subject::KERNEL,
        )
        .is_ok_and(|again| {
            matches!(
                (attested, crate::basefs::program_of(again.fs, again.inode)),
                (Program::Base(_), Program::Base(_)) | (Program::Package(_), Program::Package(_))
            )
        });
    }
    still_resolves(
        path,
        b"/",
        crate::vfs::path::RESOLVE_FOLLOW,
        &crate::vfs::Subject::KERNEL,
        fs,
        inode,
    )
}

/// Sole owner of one `OpenVnode` table entry; dropping it closes the vnode.
#[derive(slopos_ostd::Charged)]
struct VnodeBacking {
    handle: usize,
    object_charge: Charge<ObjectRow>,
}

slopos_ostd::charge_audit!(VnodeBacking);

impl FileBacking for VnodeBacking {}

impl Drop for VnodeBacking {
    fn drop(&mut self) {
        release_vnode(self.handle);
    }
}

/// Remove a vnode table row and release the open reference it held.
///
/// Panic-free by construction, which the `drop-panic-free` gate scans for:
/// every step is a table removal, a bounded scan, a relaxed atomic, or a
/// filesystem's own non-blocking reclaim.
///
/// A blocking deferred free belongs to the filesystem's writeback thread,
/// because this can be a descriptor dropping on the task-exit path under a
/// preempt guard, where a sleeping mutex and a park on block I/O are not
/// available; a non-blocking one runs inline, since nothing else would.
fn release_vnode(handle: usize) {
    let h = Handle::<OpenVnode>::unpack(handle, SLOT_BITS);
    let removed = with_table(|t| t.remove(h).ok().map(|v| (v.fs, v.inode)));
    let Some((fs, inode)) = removed else {
        return;
    };
    if crate::vfs::orphan::close_ref(fs, inode) {
        crate::vfs::orphan::drain_or_wake(fs);
    }
}

/// Wrap a handle from [`vfs_open_handle_flags`] into its owning backing,
/// charged to `account`. On allocation failure or a refused charge the vnode
/// entry is removed, so the table row never outlives the attempt to own it.
pub(crate) fn vnode_backing(handle: usize, account: AccountId) -> Option<KArc<dyn FileBacking>> {
    let release = || release_vnode(handle);
    let Ok(reservation) = try_charge::<ObjectRow>(account, 1) else {
        release();
        return None;
    };
    match KArc::try_new(VnodeBacking {
        handle,
        object_charge: Charge::commit(reservation),
    }) {
        Ok(backing) => Some(backing),
        Err(_) => {
            release();
            None
        }
    }
}

/// A vnode handle over `(fs, inode)` without a path walk, so a kernel test can
/// drive the [`FileOps`] loops, where the coverage-boundary rules live.
#[cfg(feature = "tests")]
pub(crate) fn vnode_handle_for_tests(fs: &'static dyn FileSystem, inode: InodeId) -> Option<usize> {
    with_table(|t| {
        t.insert(OpenVnode { fs, inode })
            .ok()
            .map(|h| h.pack(SLOT_BITS))
    })
}

#[cfg(feature = "tests")]
pub(crate) fn drop_vnode_for_tests(handle: usize) {
    let h = Handle::<OpenVnode>::unpack(handle, SLOT_BITS);
    let _ = with_table(|t| t.remove(h));
}

/// One chunk of a `read(2)`, taken from the inode's page set when it covers
/// `offset` and from the filesystem otherwise.
///
/// Both clips are load-bearing: the length stays the filesystem's answer
/// because the set holds whole pages zero-filled past EOF, and a chunk that
/// *starts* below the set is cut where coverage begins, or the rest would come
/// from the filesystem while the set holds newer bytes. A short answer is a
/// coverage boundary, not EOF: only `Ok(0)` ends a read.
pub(crate) fn read_chunk(
    fs: &'static dyn FileSystem,
    inode: InodeId,
    offset: u64,
    buf: &mut [u8],
) -> crate::vfs::VfsResult<usize> {
    match crate::filemap::coverage_at(fs, inode, offset) {
        crate::filemap::Coverage::Here => {
            let size = fs.stat(inode)?.size;
            if offset >= size {
                return Ok(0);
            }
            let want = clip(buf.len(), size - offset);
            match crate::filemap::read_through(fs, inode, offset, &mut buf[..want]) {
                Some(n) => Ok(n),
                None => fs.read(inode, offset, &mut buf[..want]),
            }
        }
        crate::filemap::Coverage::Above(boundary) => {
            let want = clip(buf.len(), boundary - offset);
            fs.read(inode, offset, &mut buf[..want])
        }
        crate::filemap::Coverage::Absent => fs.read(inode, offset, buf),
    }
}

/// One chunk of a `write(2)`. A range the page set covers is written into the
/// set, which is the authority for it; a chunk starting below the set is cut
/// at the boundary, or the bytes past it would be invisible to every mapper
/// and then overwritten by the set's own writeback.
///
/// A write reaching past the end of the file goes to *both*: the set cannot
/// lengthen a file, and writeback is clamped to the length. Both copies then
/// hold the same bytes, so the later writeback is idempotent.
pub(crate) fn write_chunk(
    fs: &'static dyn FileSystem,
    inode: InodeId,
    offset: u64,
    buf: &[u8],
) -> crate::vfs::VfsResult<usize> {
    match crate::filemap::coverage_at(fs, inode, offset) {
        crate::filemap::Coverage::Above(boundary) => {
            let want = clip(buf.len(), boundary - offset);
            return crate::filemap::around_uncovered_write(inode, || {
                fs.write(inode, offset, &buf[..want])
            });
        }
        crate::filemap::Coverage::Absent => {
            return crate::filemap::around_uncovered_write(inode, || fs.write(inode, offset, buf));
        }
        crate::filemap::Coverage::Here => {}
    }
    let size = fs.stat(inode)?.size;
    let written = match crate::filemap::write_through(fs, inode, offset, buf) {
        crate::filemap::WriteThrough::Served(n) => n,
        crate::filemap::WriteThrough::Interrupted => {
            return Err(crate::vfs::VfsError::Interrupted);
        }
        crate::filemap::WriteThrough::Refused(e) => return Err(e),
        crate::filemap::WriteThrough::NotCovered => return fs.write(inode, offset, buf),
    };
    let end = offset + written as u64;
    if end > size {
        let tail_start = offset.max(size);
        let from = usize::try_from(tail_start - offset).unwrap_or(written);
        fs.write(inode, tail_start, &buf[from..written])?;
    }
    Ok(written)
}

/// `len` clipped to `limit`, saturating a `u64` that does not fit a `usize`.
#[inline]
fn clip(len: usize, limit: u64) -> usize {
    usize::try_from(limit).unwrap_or(usize::MAX).min(len)
}

/// Staging for one file I/O call: sized to the request so a one-byte write
/// costs a one-byte allocation, capped at the batch bound, and falling back to
/// the stream bound so memory pressure costs throughput rather than progress.
fn stage_batch(want: usize) -> Option<slopos_ostd::KVec<u8>> {
    let batch = want.min(IO_FILE_BATCH_SIZE);
    if let Ok(v) = slopos_ostd::KVec::<u8>::zeroed(batch) {
        return Some(v);
    }
    slopos_ostd::KVec::<u8>::zeroed(batch.min(IO_STAGING_SIZE)).ok()
}

impl FileOps for VfsFileOps {
    fn kind(&self) -> FileKind {
        FileKind::Regular
    }

    fn read(&self, handle: usize, buf: &mut dyn IoBufWrite, offset: u64, _flags: u32) -> isize {
        let Some((fs, inode)) = resolve(handle) else {
            return Errno::EBADF.as_isize();
        };

        if buf.is_empty() {
            return 0;
        }
        let mut staging = match stage_batch(buf.len()) {
            Some(v) => v,
            None => return Errno::ENOMEM.as_isize(),
        };
        let mut total = 0usize;
        let want = buf.len();

        while total < want {
            let chunk = (want - total).min(staging.len());
            match read_chunk(fs, inode, offset + total as u64, &mut staging[..chunk]) {
                Ok(0) => break,
                Ok(n) => match buf.copy_in(total, &staging[..n]) {
                    Ok(w) => {
                        total += w;
                        if w < n {
                            break;
                        }
                    }
                    Err(e) => {
                        return if total > 0 {
                            total as isize
                        } else {
                            e.as_isize()
                        };
                    }
                },
                Err(e) => {
                    return if total > 0 {
                        total as isize
                    } else {
                        e.to_errno().as_isize()
                    };
                }
            }
        }
        total as isize
    }

    fn write(&self, handle: usize, buf: &dyn IoBufRead, offset: u64, flags: u32) -> isize {
        let Some((fs, inode)) = resolve(handle) else {
            return Errno::EBADF.as_isize();
        };

        if buf.is_empty() {
            return 0;
        }
        // POSIX: O_APPEND resolves the offset from the current size at write
        // time, not at open. A snapshot taken at open lets two descriptions
        // overwrite each other, so an append-only log is not append-only.
        let offset = if OpenMode::from_bits(flags).contains(OpenMode::APPEND) {
            match fs.stat(inode) {
                Ok(st) => st.size,
                Err(_) => return Errno::EIO.as_isize(),
            }
        } else {
            offset
        };
        let mut staging = match stage_batch(buf.len()) {
            Some(v) => v,
            None => return Errno::ENOMEM.as_isize(),
        };
        let mut total = 0usize;
        let want = buf.len();

        while total < want {
            let chunk = (want - total).min(staging.len());
            let n = match buf.copy_out(total, &mut staging[..chunk]) {
                Ok(n) if n > 0 => n,
                Ok(_) => break,
                Err(e) => {
                    return if total > 0 {
                        total as isize
                    } else {
                        e.as_isize()
                    };
                }
            };
            // A short chunk is a coverage boundary, not a full device: the
            // loop continues from there and stops only when nothing moves.
            match write_chunk(fs, inode, offset + total as u64, &staging[..n]) {
                Ok(0) => break,
                Ok(w) => total += w,
                Err(e) => {
                    return if total > 0 {
                        total as isize
                    } else {
                        e.to_errno().as_isize()
                    };
                }
            }
        }
        total as isize
    }

    fn poll_events(&self, _handle: usize, events: u16) -> u16 {
        let mut revents = 0u16;
        if (events & POLLIN) != 0 {
            revents |= POLLIN;
        }
        if (events & POLLOUT) != 0 {
            revents |= POLLOUT;
        }
        revents
    }

    fn stat(&self, handle: usize, out: &mut UserFsStat) -> i32 {
        let Some((fs, inode)) = resolve(handle) else {
            return Errno::EBADF.raw();
        };
        match fs.stat(inode) {
            Ok(stat) => {
                *out = UserFsStat::default();
                stat.fill_user_stat(out);
                0
            }
            Err(_) => Errno::EPERM.raw(),
        }
    }

    fn sync(&self, handle: usize, data_only: bool) -> i32 {
        let Some((fs, inode)) = resolve(handle) else {
            return Errno::EBADF.raw();
        };
        // Before the commit, not after: the page set holds bytes the
        // filesystem has not seen.
        if let Err(e) = crate::filemap::flush_inode(fs, inode) {
            return e.to_errno().raw();
        }
        match fs.sync_inode(inode, data_only) {
            Ok(()) => 0,
            Err(e) => e.to_errno().raw(),
        }
    }

    fn seekable(&self) -> bool {
        true
    }

    fn size(&self, handle: usize) -> Option<u64> {
        let (fs, inode) = resolve(handle)?;
        fs.stat(inode).ok().map(|s| s.size)
    }
}
