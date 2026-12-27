pub mod blockmap;
pub mod cache;
pub mod dir;
pub mod dirindex;
#[path = "alloc.rs"]
pub mod ext4_alloc;
pub mod extents;
pub mod file;
pub mod geometry;
pub mod inode;
pub mod journal;
pub mod ondisk;
pub mod symlink;
pub mod time;
pub mod types;

use cache::{BlockCache, BlockOwner};
use geometry::Ext4Geometry;
use ondisk::{
    DIR_FT_DIR, DIR_FT_REG_FILE, DIR_FT_SYMLINK, DirEntry, EXT4_ERROR_FS, EXT4_EXTENTS_FL,
    EXT4_IMMUTABLE_FL, EXT4_INDEX_FL, EXT4_LINK_MAX, EXT4_VALID_FS, GroupDesc, Inode, InodeTime,
    MODE_DIRECTORY, MODE_FILE, MODE_PERM_MASK, S_LAST_ORPHAN_OFF, Superblock,
};
use slopos_ext4_core::inode as ext4_inode;
use slopos_ext4_core::superblock::incompat;
use slopos_ext4_core::superblock::ro_compat::LARGE_FILE as RO_COMPAT_LARGE_FILE;
use slopos_ext4_core::xattr;
use types::{BlockNum, FileBlock, GroupIdx, InodeNum};

use crate::blockdev::{BlockDevice, BlockDeviceError};
use crate::vfs::Owner;
use slopos_ostd::klog_info;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Ext4Error {
    InvalidSuperblock,
    UnsupportedBlockSize,
    /// The image declares an incompatible feature this implementation cannot
    /// represent; mounting it read-write would corrupt it.
    UnsupportedFeature,
    /// The mount is read-only, either by request or because the image carries
    /// an unsupported read-only-compatible feature.
    ReadOnly,
    InvalidInode,
    /// A block number the *image* names is outside the volume, or a structure
    /// the image owns failed its own validity check. Evidence of damage, so
    /// [`Ext4Error::is_corruption`] latches the mount on it.
    InvalidBlock,
    /// A *caller-supplied* offset, cursor or argument does not address
    /// anything valid. Split from [`Self::InvalidBlock`], which latches the
    /// mount: a `readdir` cursor comes from userland, so an argument error
    /// that latched would let any process take the filesystem read-only.
    InvalidRange,
    UnsupportedIndirection,
    /// The device refused a write or a flush, or answered a read with bytes
    /// known to be wrong.
    DeviceError,
    /// The device could not answer a read. The request fails and nothing else
    /// does: nothing was changed, and the blocks beside it may read well.
    ReadFault,
    DirectoryFormat,
    NotDirectory,
    NotFile,
    PathNotFound,
    NoSpace,
    NameTooLong,
    AlreadyExists,
    NotEmpty,
    IsDirectory,
    TooManyLinks,
    OutOfMemory,
    /// The inode is sealed and refuses every mutation.
    Immutable,
    /// A rename would splice a directory into its own subtree, detaching it
    /// and everything under it from the root.
    InvalidPath,
    /// The requester was killed. A write it left with the device lands before
    /// any later one or not at all, so whoever still owes it writes it again.
    Interrupted,
    /// A structure's `metadata_csum` checksum does not match its contents.
    BadChecksum,
    /// The name to remove or displace names another inode than the caller
    /// expected. Nothing was changed.
    VictimChanged,
}

impl From<BlockDeviceError> for Ext4Error {
    fn from(err: BlockDeviceError) -> Self {
        match err {
            BlockDeviceError::Interrupted | BlockDeviceError::Abandoned => Self::Interrupted,
            // Short of memory for a request is not damage to the image, and
            // must not remount it read-only.
            BlockDeviceError::OutOfMemory => Self::OutOfMemory,
            _ => Self::DeviceError,
        }
    }
}

impl Ext4Error {
    /// A read's failure. A block past the device's end or failing its
    /// attested hash is damage; one the device could not deliver is not.
    pub(crate) fn reading(err: BlockDeviceError) -> Self {
        match err {
            BlockDeviceError::OutOfBounds | BlockDeviceError::IntegrityFailure => Self::DeviceError,
            err => match Self::from(err) {
                Self::DeviceError => Self::ReadFault,
                other => other,
            },
        }
    }

    /// Whether this error means the *image or the device* is wrong, rather
    /// than the caller.
    ///
    /// What `errors=remount-ro` keys on, so the classification is conservative
    /// in one direction: an error a caller can produce on demand must never
    /// appear here, or an unprivileged `stat` of a nonexistent thing would
    /// flip the whole mount read-only. `InvalidInode` is the sharp case — it
    /// also covers an out-of-range number any caller can ask for — so it
    /// stays out.
    pub fn is_corruption(self) -> bool {
        matches!(
            self,
            Self::DeviceError
                | Self::InvalidBlock
                | Self::DirectoryFormat
                | Self::InvalidSuperblock
                | Self::BadChecksum
        )
    }
}

/// Why a mount refuses every mutation. Carried to the boot log and to the
/// mount flags, so `EROFS` at the VFS has a stated cause rather than being an
/// unexplained property of the disk.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ReadOnlyReason {
    /// The mount was asked for read-only. Listed first because it is the
    /// caller's intent rather than a property of the image, and it outranks
    /// every reason derived from the medium.
    Requested,
    /// The device refuses writes: a verity trailer, or a medium that
    /// reports write protection.
    DeviceWriteProtected,
    /// The image declares a read-only-compatible feature this implementation
    /// does not write.
    UnsupportedFeature,
    /// `s_state` is not `EXT4_VALID_FS` on a volume without a journal: the
    /// last mount never marked it clean. Repair with `e2fsck` on the host.
    NotCleanlyUnmounted,
    /// The volume went down in use and its journal must be replayed first.
    /// Lifted by a replay; held when the journal cannot be read.
    NeedsRecovery,
    /// The volume has a journal this kernel cannot use: on another device,
    /// or with a feature it neither replays nor writes.
    JournalUnusable,
    /// An implementation recorded errors in `s_state`; `e2fsck` clears them.
    ErrorsRecorded,
    /// An operation found the image or the device damaged after mount
    /// (`errors=remount-ro`).
    ErrorsRemountRo,
}

/// What `create_inode_entry` is being asked to build.
#[derive(Copy, Clone)]
pub enum NewInode<'a> {
    File,
    Fifo,
    Socket,
    Directory,
    Symlink(&'a [u8]),
}

/// Which of `unlink(2)` and `rmdir(2)` a removal is, so the wrong one on a
/// directory reports `EISDIR`/`ENOTDIR` instead of silently doing the other.
#[derive(Copy, Clone, PartialEq, Eq)]
enum RemoveKind {
    NonDirectory,
    Directory,
}

/// What removing the *last* name of an inode does with the inode itself.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LastLink {
    /// Free the blocks and the inode now.
    Free,
    /// Keep both, and thread the inode onto the on-disk orphan list: a
    /// descriptor still holds it, and POSIX says its contents survive until
    /// the last close.
    Orphan,
}

/// What a removal made of the inode it took a name from.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Removed {
    /// It has another name, or no name was taken.
    Kept,
    Freed,
    /// On the orphan list, and owed a [`Ext4Fs::release_orphan`].
    Orphaned(InodeNum),
}

/// A validated rename, carrying only what the mutation stages need — not the
/// `Inode`s the validation read, which is what keeps each stage's frame small.
struct RenamePlan {
    source: InodeNum,
    source_is_dir: bool,
    file_type: u8,
    /// Set when the destination name exists and must be removed first.
    displaced: Option<RemoveKind>,
    /// The two ends name different directories, so a moved directory shifts a
    /// `..` link between them.
    reparenting: bool,
}

/// The directory-entry type byte matching an inode's mode. The `filetype`
/// incompat feature is negotiated, so an entry carrying the wrong byte is a
/// lookup that answers with the wrong `d_type` for every other reader.
fn dir_file_type(inode: &Inode) -> u8 {
    use ondisk::{
        DIR_FT_BLKDEV, DIR_FT_CHRDEV, DIR_FT_FIFO, DIR_FT_SOCK, DIR_FT_UNKNOWN, MODE_BLOCKDEV,
        MODE_CHARDEV, MODE_FIFO, MODE_SOCKET,
    };
    match inode.file_type_mode() {
        MODE_DIRECTORY => DIR_FT_DIR,
        MODE_FILE => DIR_FT_REG_FILE,
        ondisk::MODE_SYMLINK => DIR_FT_SYMLINK,
        MODE_CHARDEV => DIR_FT_CHRDEV,
        MODE_BLOCKDEV => DIR_FT_BLKDEV,
        MODE_FIFO => DIR_FT_FIFO,
        MODE_SOCKET => DIR_FT_SOCK,
        _ => DIR_FT_UNKNOWN,
    }
}

/// Which ordered phase a writeback pass is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncPhase {
    Data,
    /// The log's in-memory records below the pass's limit go to the medium
    /// behind the data barrier, so the metadata home writes after them only
    /// ever publish durable transactions.
    Commit,
    Metadata,
    Logged,
    Superblock,
    Done,
}

/// A whole-filesystem writeback pass, resumable across mount-lock releases.
///
/// Carrying the epoch, the log head and the log generation it opened on is
/// what bounds the pass: an operation that runs between two steps is entirely
/// outside it, so the resumed pass can neither publish that operation's
/// metadata ahead of its data nor empty a log that has grown behind it.
#[derive(Debug, Clone, Copy)]
pub struct SyncPass {
    epoch: u64,
    phase: SyncPhase,
    cursor: u32,
    limit: u32,
    /// Where the data or metadata phase's next step resumes its scan of the
    /// cache, so a pass costs one walk of the slots rather than one per step.
    scan: u32,
    /// Which emptying of the log `cursor` and `limit` index. Another pass can
    /// reset and refill it between two steps, after which those indices name
    /// someone else's records.
    generation: u32,
    restores: u32,
}

impl SyncPass {
    pub fn is_done(&self) -> bool {
        self.phase == SyncPhase::Done
    }

    #[cfg(feature = "tests")]
    pub fn checkpointing_for_test(&self) -> bool {
        self.phase == SyncPhase::Logged
    }

    #[cfg(feature = "tests")]
    pub fn cursor_for_test(&self) -> u32 {
        self.cursor
    }
}

/// RAII scope for one all-or-nothing ext4 operation.
///
/// Rolls back on drop unless [`Self::commit`] ran, which covers the `?` exits
/// as well as an explicit `return Err`. The `Drop` is panic-free by
/// construction: every step it takes is a field assignment or an infallible
/// `BlockCache` method.
struct Ext4Txn<'t, 'a> {
    fs: &'t mut Ext4Fs<'a>,
    superblock: Superblock,
    superblock_dirty: bool,
    /// This scope opened the transaction, so its snapshot is the committed
    /// state and its rollback is the one that runs.
    outermost: bool,
    committed: bool,
}

impl<'t, 'a> Ext4Txn<'t, 'a> {
    fn begin(fs: &'t mut Ext4Fs<'a>) -> Self {
        // Only the outermost scope owns the superblock snapshot, matching
        // `BlockCache::begin_op`'s depth rule. An inner scope restoring its own
        // snapshot would leave the free counts disagreeing with the bitmaps.
        let outermost = !fs.in_transaction;
        let superblock = fs.superblock;
        let superblock_dirty = fs.superblock_dirty;
        fs.in_transaction = true;
        fs.cache.begin_op();
        Self {
            fs,
            superblock,
            superblock_dirty,
            outermost,
            committed: false,
        }
    }

    /// Publishing the transaction can fail on the device, and a commit that
    /// did not reach the log is not a commit: leaving `committed` clear hands
    /// the failure to [`Drop`], which rolls the operation back.
    fn commit(&mut self, device: &dyn BlockDevice) -> Result<(), Ext4Error> {
        self.fs.cache.commit_op(device)?;
        self.committed = true;
        if self.outermost && self.fs.take_pending_orphan_head().is_some() {
            // After the commit, never before: the head may only name a
            // member whose record is already recoverable, which under a
            // deferred log means durable, not merely appended. Best-effort,
            // as the rollback's compensation is — failing leaves a list
            // shorter than the truth, which `e2fsck` reclaims, not a chain
            // that lies.
            let published = self
                .fs
                .cache
                .sync_log(device)
                .and_then(|()| self.fs.write_orphan_head_now());
            match published {
                Ok(()) => {}
                Err(e) if e.is_corruption() => self.fs.corruption_seen = true,
                // The next pass writes the head with the free counts.
                Err(_) => self.fs.superblock_dirty = true,
            }
        }
        Ok(())
    }
}

impl Drop for Ext4Txn<'_, '_> {
    fn drop(&mut self) {
        if self.committed {
            if self.outermost {
                self.fs.in_transaction = false;
            }
            return;
        }
        self.fs.cache.rollback_op();
        if self.outermost {
            // The orphan head may be on the device already, out of the cache rollback's reach,
            // naming an inode whose zeroing rolled back. Best-effort: a destructor cannot fail.
            self.fs.take_pending_orphan_head();
            let mut head_owed = false;
            if self.fs.superblock.last_orphan != self.superblock.last_orphan {
                self.fs.superblock.last_orphan = self.superblock.last_orphan;
                head_owed = self.fs.write_orphan_head_now().is_err();
            }
            self.fs.superblock = self.superblock;
            self.fs.superblock_dirty = self.superblock_dirty || head_owed;
            self.fs.in_transaction = false;
        }
    }
}

/// Mutating entry points below carry `#[inline(never)]`. Each holds one or
/// two `Inode`s live along with a directory helper's own frame, and inlining
/// several into one caller sums past the 2 KiB stack gate.
pub struct Ext4Fs<'a> {
    device: &'a dyn BlockDevice,
    superblock: Superblock,
    geom: Ext4Geometry,
    cache: &'a mut BlockCache,
    block_size: u32,
    inode_size: u16,
    /// Set when an op changed the in-memory free-counts, leaving the on-disk
    /// superblock stale; persisted only by [`Self::sync`], never mid-operation.
    superblock_dirty: bool,
    /// Refuses every mutating entry point. Set when the image declares a
    /// read-only-compatible feature this implementation does not write, or
    /// when the device itself refuses writes (a verity-attested image).
    read_only: bool,
    /// An operation on this handle hit an error that means the image or the
    /// device is damaged. The owner of the mount reads this back and latches
    /// the mount read-only — `errors=remount-ro`.
    corruption_seen: bool,
    /// A [`Ext4Txn`] scope is open, so a nested one must not take a second
    /// superblock snapshot.
    in_transaction: bool,
    /// `s_last_orphan` an open transaction moved, owed to the device once it
    /// commits. Only set under a log, which is what makes deferring it safe:
    /// the member's record reaches the log before the head names it.
    pending_orphan_head: Option<u32>,
    /// The mount's cache generations, bumped by every change a cached lookup
    /// or `stat` could see. `None` on a handle no cache sits in front of.
    gens: Option<&'a crate::ext4_dcache::Ext4Gens>,
}

impl<'a> Ext4Fs<'a> {
    /// Reads the superblock *without* a cache, and the geometry a mount sizes
    /// its [`BlockCache`] by before one exists.
    pub fn mount_params(device: &dyn BlockDevice) -> Result<(Superblock, Ext4Geometry), Ext4Error> {
        let superblock = Self::read_superblock(device)?;
        let geom = Ext4Geometry::derive(&superblock)?;
        // Ignoring a COMPAT bit is correct — that is what makes it compatible
        // — but this is the one place that can still say which.
        let ignored = superblock.unsupported_compat();
        if ignored != 0 {
            klog_info!(
                "ext4: ignoring unknown compat features {:#x}; the image stays readable and writable",
                ignored
            );
        }
        Ok((superblock, geom))
    }

    /// Out of line, so the 1024-byte record it stages has a frame of its own.
    #[inline(never)]
    fn read_superblock(device: &dyn BlockDevice) -> Result<Superblock, Ext4Error> {
        let mut sb_buf = [0u8; 1024];
        device.read_at(1024, &mut sb_buf).map_err(Ext4Error::from)?;
        Superblock::parse(&sb_buf)
    }

    /// `s_r_blocks_count`, read straight off the device.
    ///
    /// Its own read rather than a third element on [`Self::mount_params`]'s
    /// tuple, which every other caller would have to name and discard.
    #[inline(never)]
    pub fn read_block_reserve(device: &dyn BlockDevice) -> Result<ondisk::BlockReserve, Ext4Error> {
        let mut sb_buf = [0u8; 1024];
        device.read_at(1024, &mut sb_buf).map_err(Ext4Error::from)?;
        Ok(ondisk::reserved_blocks_of(&sb_buf))
    }

    /// **Performs no allocation** — the cache lives in the long-lived FS state
    /// and is merely borrowed, so building one of these per VFS call is free.
    pub fn new(
        device: &'a dyn BlockDevice,
        cache: &'a mut BlockCache,
        superblock: Superblock,
        geom: Ext4Geometry,
    ) -> Self {
        Self {
            device,
            read_only: Self::read_only_for(&superblock, device),
            superblock,
            block_size: geom.block_size(),
            inode_size: geom.inode_size(),
            geom,
            cache,
            superblock_dirty: false,
            corruption_seen: false,
            in_transaction: false,
            pending_orphan_head: None,
            gens: None,
        }
    }

    pub fn geometry(&self) -> &Ext4Geometry {
        &self.geom
    }

    pub fn set_gens(&mut self, gens: Option<&'a crate::ext4_dcache::Ext4Gens>) {
        self.gens = gens;
    }

    fn note_record(&self, ino: InodeNum) {
        if let Some(gens) = self.gens {
            gens.note_record(ino.raw());
        }
    }

    fn note_entry(&self, dir: InodeNum, name: &[u8]) {
        if let Some(gens) = self.gens {
            gens.note_entry(dir.raw(), name);
        }
    }

    fn note_life(&self, ino: InodeNum) {
        if let Some(gens) = self.gens {
            gens.note_life(ino.raw());
        }
    }

    /// Hold back `reserved` blocks from unprivileged allocation
    /// (`s_r_blocks_count`).
    ///
    /// Per call rather than per mount: entitlement is a property of who is
    /// asking, and the mount is shared by every process on it.
    pub fn set_block_reserve(&mut self, reserved: u32) {
        self.geom = self.geom.with_reserve(reserved);
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The one rule for whether a handle over `device` may mutate.
    ///
    /// Deliberately does **not** consult the in-use stamp: a mounted image
    /// carries one by design, so a per-call handle would read its own mount
    /// as damage. That question is asked once, at mount — see
    /// [`Self::mount_read_only_reason`].
    pub fn read_only_for(superblock: &Superblock, device: &dyn BlockDevice) -> bool {
        superblock.requires_readonly() || device.write_protected()
    }

    /// Why a mount of `superblock` over `device` must refuse writes, if it
    /// must. `superblock` has to be the one read at mount, before this
    /// implementation stamped anything into it.
    pub fn mount_read_only_reason(
        superblock: &Superblock,
        device: &dyn BlockDevice,
    ) -> Option<ReadOnlyReason> {
        if device.write_protected() {
            return Some(ReadOnlyReason::DeviceWriteProtected);
        }
        if superblock.requires_readonly() {
            return Some(ReadOnlyReason::UnsupportedFeature);
        }
        if superblock.state & EXT4_ERROR_FS != 0 && superblock.has_journal() {
            return Some(ReadOnlyReason::ErrorsRecorded);
        }
        if superblock.has_journal() && superblock.needs_recovery() {
            return Some(ReadOnlyReason::NeedsRecovery);
        }
        // Never marked clean: a previous mount is either still running or died
        // mid-write, so the free counts, the bitmaps and the inode table may
        // disagree. Writing into that turns a repairable image into a lost one.
        if superblock.state != EXT4_VALID_FS {
            return Some(ReadOnlyReason::NotCleanlyUnmounted);
        }
        None
    }

    /// Latch this handle read-only for a reason its constructor could not see
    /// — a mount refused for [`ReadOnlyReason::NotCleanlyUnmounted`], or a
    /// mount already flipped by `errors=remount-ro`.
    pub fn force_read_only(&mut self) {
        self.read_only = true;
    }

    /// Whether an operation on this handle saw evidence that the image or the
    /// device is damaged. The mount owner latches on this.
    pub fn corruption_seen(&self) -> bool {
        self.corruption_seen
    }

    /// Record a corruption verdict on the way out of an operation.
    ///
    /// Called once, by whoever owns the mount, around the whole operation —
    /// rather than at each entry point, a list the next one added can be left
    /// off. `transaction` classifies too, because a rollback needs the verdict
    /// before the error leaves the scope.
    pub fn note_result<R>(&mut self, result: Result<R, Ext4Error>) -> Result<R, Ext4Error> {
        if let Err(e) = &result
            && e.is_corruption()
        {
            self.corruption_seen = true;
        }
        result
    }

    /// Gate for every mutating entry point.
    fn check_writable(&self) -> Result<(), Ext4Error> {
        if self.read_only {
            return Err(Ext4Error::ReadOnly);
        }
        Ok(())
    }

    /// Run `f` as one all-or-nothing operation: an error rolls back every
    /// block it dirtied and every free-count it moved, so a later flush cannot
    /// publish half of it.
    ///
    /// With a redo log the retraction is exact, because no home block carries
    /// the operation's changes until its commit record is on the medium.
    /// Without one the scope is cache-deep — see [`BlockCache::rollback_op`].
    fn transaction<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<R, Ext4Error>,
    ) -> Result<R, Ext4Error> {
        // An idle window may have marked the image clean; the dirty stamp must
        // reach the medium before anything this scope publishes.
        self.restamp_dirty()?;
        // Last resort only: the VFS wrapper drives the same drain in chunks
        // with the mount lock released between them, and this arm is for the
        // callers that never see it. Also the only point at which the log can
        // be emptied — a check point publishes committed content, and
        // mid-operation the same blocks hold uncommitted content.
        if !self.in_transaction && !self.cache.journal_has_headroom() {
            self.checkpoint_journal()?;
        }
        let mut txn = Ext4Txn::begin(self);
        let result = f(txn.fs);
        if let Err(e) = &result
            && e.is_corruption()
        {
            txn.fs.corruption_seen = true;
        }
        // A scope whose undo record overflowed can no longer be undone, so
        // committing it would publish work the guard can no longer stand
        // behind. Failing here rolls back what is still recorded, which is a
        // consistent prefix, and the caller sees `NoSpace`.
        if result.is_ok() && txn.fs.cache.op_undo_overflowed() {
            return Err(Ext4Error::NoSpace);
        }
        if result.is_ok() {
            let device = txn.fs.device;
            txn.commit(device)?;
        }
        result
    }

    /// Stamp the volume in use, so a crash before the clean stamp reads as
    /// one to every reader, and record the mount in the fields `e2fsck`
    /// reports.
    pub fn mark_dirty_on_disk(&mut self) -> Result<(), Ext4Error> {
        self.stamp_dirty(true)
    }

    /// [`Self::mark_dirty_on_disk`] for a mount that already counted itself.
    fn restamp_dirty(&mut self) -> Result<(), Ext4Error> {
        self.stamp_dirty(false)
    }

    /// Whether the in-use stamp is on the medium: `needs_recovery` and a live
    /// log on a journaled volume, `s_state` not valid on one without.
    pub fn stamped_dirty(&self) -> bool {
        match self.cache.journal() {
            Some(journal) => self.superblock.needs_recovery() && journal.is_live(),
            None => self.superblock.state == EXT4_ERROR_FS,
        }
    }

    /// Stamp the volume in use. `needs_recovery` reaches the medium before the
    /// log goes live: the reverse order can leave a live log under a clear
    /// flag, which `e2fsck -p` will not decide alone.
    fn stamp_dirty(&mut self, mounting: bool) -> Result<(), Ext4Error> {
        if self.read_only || self.stamped_dirty() {
            return Ok(());
        }
        // An `s_state` stamp on a journaled volume leaves a crash that every
        // implementation that replays reads as clean.
        if self.superblock.has_journal() && self.cache.journal().is_none() {
            return Err(Ext4Error::ReadOnly);
        }
        let unstamped = (self.superblock.feature_incompat, self.superblock.state);
        if self.cache.journal().is_some() {
            self.superblock.feature_incompat |= incompat::RECOVER;
        } else {
            self.superblock.state = EXT4_ERROR_FS;
        }
        if let Err(e) = self.write_superblock_state(mounting) {
            // Not known to be on the medium, so the next operation stamps again.
            (self.superblock.feature_incompat, self.superblock.state) = unstamped;
            return Err(e);
        }
        let device = self.device;
        match self.cache.journal_mut() {
            Some(journal) => journal.set_live(true, device),
            None => Ok(()),
        }
    }

    /// Declare the image consistent on the medium. The caller owes the
    /// predicate: nothing dirty, nothing unbarriered, an empty log. The log
    /// is emptied on the medium before `needs_recovery` is cleared, the
    /// reverse of [`Self::stamp_dirty`].
    pub fn mark_clean(&mut self) -> Result<(), Ext4Error> {
        if self.read_only {
            return Ok(());
        }
        let device = self.device;
        if let Some(journal) = self.cache.journal_mut() {
            journal.set_live(false, device)?;
            self.device_barrier()?;
            self.superblock.feature_incompat &= !incompat::RECOVER;
        } else {
            self.superblock.state = EXT4_VALID_FS;
        }
        self.write_superblock_state(false)
    }

    /// Mark the volume damaged on the medium. Every later mount refuses to
    /// write to it until a repair clears the mark.
    ///
    /// Only the state moves: nothing else this mount holds is trusted now, and
    /// a superblock that no longer parses is left as it is found.
    #[inline(never)]
    pub fn record_errors(&mut self) -> Result<(), Ext4Error> {
        let mut sb_buf = [0u8; 1024];
        self.device
            .read_at(1024, &mut sb_buf)
            .map_err(Ext4Error::reading)?;
        let state = Superblock::parse(&sb_buf)?.state | EXT4_ERROR_FS;
        sb_buf[58..60].copy_from_slice(&state.to_le_bytes());
        ondisk::SuperblockBookkeeping::stamp_write(&mut sb_buf, time::now_unix_opt());
        ondisk::seal_superblock(&mut sb_buf);
        self.device
            .write_at(1024, &sb_buf)
            .map_err(Ext4Error::from)?;
        self.device_barrier()?;
        self.superblock.state |= EXT4_ERROR_FS;
        Ok(())
    }

    /// Put a damaged volume's replayed journal at rest, so it can be mounted
    /// read-only again. The mark is written back: a replayed superblock may
    /// be a copy from before it.
    pub fn settle_damaged(&mut self) -> Result<(), Ext4Error> {
        self.superblock.state |= EXT4_ERROR_FS;
        self.mark_clean()
    }

    /// The bookkeeping fields as they stand on the device.
    ///
    /// Read back rather than held; see [`ondisk::SuperblockBookkeeping`].
    #[inline(never)]
    pub fn read_bookkeeping(&self) -> Result<ondisk::SuperblockBookkeeping, Ext4Error> {
        let mut sb_buf = [0u8; 1024];
        self.device
            .read_at(1024, &mut sb_buf)
            .map_err(Ext4Error::reading)?;
        Ok(ondisk::SuperblockBookkeeping::parse(&sb_buf))
    }

    /// Barriered on the spot rather than left to a later `sync`: this is a
    /// sub-block write straight to the device, so it dirties nothing and is
    /// invisible to the cache's own accounting. The clean stamp in particular
    /// is the last write before power-off, and one left in a volatile device
    /// cache means an orderly shutdown still reads as a crash.
    #[inline(never)]
    fn write_superblock_state(&mut self, mounting: bool) -> Result<(), Ext4Error> {
        let mut sb_buf = [0u8; 1024];
        self.device
            .read_at(1024, &mut sb_buf)
            .map_err(Ext4Error::reading)?;
        self.superblock.encode_mutable_fields(&mut sb_buf);
        sb_buf[58..60].copy_from_slice(&self.superblock.state.to_le_bytes());
        sb_buf[96..100].copy_from_slice(&self.superblock.feature_incompat.to_le_bytes());
        let now = time::now_unix_opt();
        if mounting {
            ondisk::SuperblockBookkeeping::stamp_mount(&mut sb_buf, now);
        } else {
            ondisk::SuperblockBookkeeping::stamp_write(&mut sb_buf, now);
        }
        ondisk::seal_superblock(&mut sb_buf);
        self.device
            .write_at(1024, &sb_buf)
            .map_err(Ext4Error::from)?;
        self.superblock_dirty = false;
        self.device_barrier()
    }

    pub fn superblock(&self) -> Superblock {
        self.superblock
    }

    pub fn superblock_dirty(&self) -> bool {
        self.superblock_dirty
    }

    /// The flag must survive across handles: a mutating op dirties it in one
    /// `with_fs` call and the flusher persists it from a *different* handle.
    pub fn set_superblock_dirty(&mut self, dirty: bool) {
        self.superblock_dirty = dirty;
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn dirty_count(&self) -> usize {
        self.cache.dirty_count()
    }

    /// A caller deciding whether a sync has work must consult this as well as
    /// [`Self::dirty_count`], or a clean cache reads as a durable one.
    pub fn unbarriered_writes(&self) -> usize {
        self.cache.unbarriered_writes()
    }

    /// Write dirty *data* blocks back with no barrier, as eviction does, while
    /// leaving metadata dirty — the state a durability test must be able to
    /// construct on purpose. Data only, because evicting the inode record too
    /// would leave nothing for the ordering barrier to order.
    #[cfg(feature = "tests")]
    pub fn cache_evict_data_for_test(&mut self) -> Result<(), Ext4Error> {
        self.cache
            .flush_where(self.device, |kind, _| kind == cache::BlockKind::Data)
            .map(|_| ())
    }

    /// Drop every clean cached block, so the next read of one is a miss.
    #[cfg(feature = "tests")]
    pub fn cache_drop_clean_for_test(&mut self) -> u32 {
        self.cache.shrink_clean(u32::MAX)
    }

    #[cfg(feature = "tests")]
    pub fn cached_kind_for_test(&self, block: u32) -> Option<cache::BlockKind> {
        self.cache.kind_of(BlockNum(block))
    }

    /// Commit one inode: its data blocks, the allocation state that makes them
    /// reachable, and its on-disk record.
    ///
    /// The directory entry naming the inode is deliberately outside the scope
    /// — POSIX puts that on an `fsync` of the parent, and a crash before it
    /// leaves an orphan inode, not a corrupt file — as is the superblock's
    /// free-count drift, which `e2fsck` recomputes.
    ///
    /// Ordering follows `data=ordered` narrowed to one inode: data and
    /// allocation blocks, a barrier, then the inode-table block. A crash
    /// between the two leaves a record whose size predates the data, never one
    /// whose blocks hold a previous file's contents. Allocation state goes in
    /// the *first* phase because an inode published while the bitmap still
    /// calls its blocks free invites handing them to a second file.
    ///
    /// `data_only` selects nothing: an inode record carries `i_block`,
    /// size and timestamps in one struct, so no write commits some without the
    /// rest.
    pub fn sync_inode(&mut self, ino: u32, data_only: bool) -> Result<(), Ext4Error> {
        let _ = data_only;
        let ino_num = InodeNum(ino);
        // Proves the number lands inside a group's inode table before anything
        // is written on its behalf.
        let (table_block, _) = self.inode_disk_offset(ino_num)?;

        // Under a log the inode's record is in a transaction, so what makes it
        // durable is making the log durable: its data home, then the ring with
        // its commit behind a flush. The inode's own data goes first so a log
        // with nothing pending still barriers behind it.
        if self.cache.journal().is_some() {
            self.cache.flush_where(self.device, |kind, owner| {
                kind == cache::BlockKind::Data && owner == BlockOwner::File(ino)
            })?;
            return self.cache.sync_log(self.device);
        }

        let (first, last) = self.inode_table_span(ino_num, table_block)?;
        // The record shares its block with its neighbours, so writing it
        // publishes their cached state too. Their data goes out in the same
        // phase as this inode's, or the barrier below would order a metadata
        // write ahead of data it already names.
        self.cache
            .flush_where(self.device, |_, owner| match owner {
                BlockOwner::File(owned) => owned >= first && owned <= last,
                BlockOwner::Alloc => true,
                BlockOwner::Inodes { .. } | BlockOwner::Other => false,
            })?;

        // Eviction may already have written this inode's data with no barrier
        // behind it, so what must be ordered is the device's commits, not this
        // function's writes.
        if self.cache.unbarriered_writes() > 0 {
            self.device_barrier()?;
        }
        self.cache.flush_block(table_block, self.device)?;
        if self.cache.unbarriered_writes() == 0 {
            return Ok(());
        }
        self.device_barrier()
    }

    /// Inclusive range of inode numbers whose records share `table_block`.
    ///
    /// Widened by one record on each side when `inode_size` does not divide
    /// the block size. Erring wide costs a larger pre-flush; erring narrow
    /// would publish a neighbour's record ahead of its data.
    fn inode_table_span(
        &mut self,
        ino: InodeNum,
        table_block: BlockNum,
    ) -> Result<(u32, u32), Ext4Error> {
        let (group, _) = self.geom.locate_inode(ino).ok_or(Ext4Error::InvalidInode)?;
        let table_start = self
            .read_group_desc(group)?
            .inode_table
            .to_disk_offset(self.block_size)
            .raw();
        let block_start = table_block.to_disk_offset(self.block_size).raw();
        let into_table = block_start
            .checked_sub(table_start)
            .ok_or(Ext4Error::InvalidInode)?;

        let inode_size = self.inode_size.max(1) as u64;
        let per_block = (self.block_size as u64).div_ceil(inode_size);
        let first_local = (into_table / inode_size) as u32;
        let aligned = self.block_size as u64 % inode_size == 0;
        let slack = u32::from(!aligned);

        // Saturating throughout: the inputs are superblock-derived, so a
        // hostile image must widen the span (which only costs a larger
        // pre-flush) rather than overflow.
        let per_group = self.geom.inodes_per_group();
        let base = group
            .raw()
            .saturating_mul(per_group)
            .saturating_add(1)
            .min(self.geom.inodes_count());
        let group_last = base
            .saturating_add(per_group.saturating_sub(1))
            .min(self.geom.inodes_count());
        let first_in_block = base.saturating_add(first_local);
        let first = first_in_block.saturating_sub(slack).max(base);
        let last = first_in_block
            .saturating_add(per_block as u32)
            .saturating_sub(1)
            .saturating_add(slack)
            .min(group_last);
        Ok((first, last.max(first)))
    }

    /// Whether a writeback pass would do anything at all.
    ///
    /// A barrier over nothing orders nothing. The log counts as work even with
    /// a clean cache: a rollback can leave a block whose only copy is a record.
    pub fn sync_pending(&self) -> bool {
        self.cache.dirty_count() > 0
            || self.cache.unbarriered_writes() > 0
            || self.superblock_dirty
            || !self.cache.journal_is_empty()
    }

    /// Open a writeback pass over everything dirty *now*.
    ///
    /// The epoch is fixed here, so a pass driven one [`Self::sync_step`] at a
    /// time with the mount lock dropped in between still writes nothing a
    /// later operation dirtied — which is what keeps the phases ordered. The
    /// log's open compound is sealed here for the same reason: a later
    /// operation joining it would have the pass commit metadata whose data
    /// the pass never wrote.
    pub fn begin_sync(&mut self) -> SyncPass {
        self.cache.seal_log();
        SyncPass {
            epoch: self.cache.writeback_epoch(),
            phase: SyncPhase::Data,
            cursor: 1,
            scan: 0,
            limit: self.cache.journal_head(),
            generation: self.cache.journal_generation(),
            restores: self.cache.journal_restores(),
        }
    }

    /// Advance `pass` by at most `budget` device writes.
    ///
    /// Ordered durability, following ext4's `data=ordered` discipline: data
    /// blocks, the log's in-memory records with a flush ahead of each commit
    /// block, a flush, metadata blocks, the log's own leftovers, a flush,
    /// superblock free counts, a flush. Without a log the data phase ends in
    /// a flush of its own. A crash between phases can leave recoverable
    /// free-count drift but never a directory entry or inode pointing at
    /// uninitialised on-disk data.
    pub fn sync_step(&mut self, pass: &mut SyncPass, budget: usize) -> Result<(), Ext4Error> {
        match pass.phase {
            SyncPhase::Data => {
                let progress = self.cache.flush_data_dirty_since(
                    self.device,
                    pass.epoch,
                    budget,
                    pass.scan,
                )?;
                pass.scan = progress.next;
                if !progress.more {
                    if self.cache.journal().is_none() {
                        self.device_barrier()?;
                    }
                    pass.phase = SyncPhase::Commit;
                    pass.scan = 0;
                }
            }
            SyncPhase::Commit => {
                // A log emptied behind the pass took these records with it.
                if self.cache.journal_generation() != pass.generation {
                    pass.phase = SyncPhase::Metadata;
                    return Ok(());
                }
                let more = self
                    .cache
                    .write_log_until(self.device, pass.limit, budget)?;
                if !more {
                    if !self.cache.log_durable_below(pass.limit) {
                        self.device_barrier()?;
                    }
                    pass.phase = SyncPhase::Metadata;
                }
            }
            SyncPhase::Metadata => {
                let progress = self.cache.flush_bounded_at(
                    self.device,
                    pass.epoch,
                    budget,
                    pass.scan,
                    |kind, _| kind == cache::BlockKind::Metadata,
                )?;
                pass.scan = progress.next;
                if !progress.more {
                    pass.phase = SyncPhase::Logged;
                }
            }
            SyncPhase::Logged => {
                // A log emptied behind the pass invalidates both indices, and
                // whoever reset it check pointed those records — so the rest
                // is the next pass's.
                if self.cache.journal_generation() != pass.generation {
                    pass.phase = SyncPhase::Superblock;
                    return Ok(());
                }
                // Bounded by the head the pass opened on: a record appended
                // since may belong to an operation still running.
                let progress =
                    self.cache
                        .checkpoint_logged(self.device, pass.cursor, budget, pass.limit)?;
                pass.cursor = progress.cursor;
                if !progress.more {
                    if self.cache.unbarriered_writes() > 0 {
                        self.device_barrier()?;
                    }
                    // Only when nothing was appended behind the pass: half an
                    // emptied log is not a state the format can express. Nor
                    // after an abort put back a slot the cursor had passed.
                    if self.cache.journal_head() == pass.limit
                        && self.cache.journal_restores() == pass.restores
                    {
                        self.cache.journal_reset(self.device)?;
                    }
                    pass.phase = SyncPhase::Superblock;
                }
            }
            SyncPhase::Superblock => {
                if self.superblock_dirty {
                    self.write_superblock()?;
                    self.device_barrier()?;
                    self.superblock_dirty = false;
                }
                pass.phase = SyncPhase::Done;
            }
            SyncPhase::Done => {}
        }
        Ok(())
    }

    /// Drive a whole pass without releasing anything. The callers that can
    /// afford to yield use [`Self::sync_step`].
    pub fn sync(&mut self) -> Result<(), Ext4Error> {
        if !self.sync_pending() {
            return Ok(());
        }
        let mut pass = self.begin_sync();
        while !pass.is_done() {
            self.sync_step(&mut pass, usize::MAX)?;
        }
        Ok(())
    }

    /// Attach the volume's journal, replaying whatever a previous mount —
    /// this kernel's or another implementation's — committed and never wrote
    /// home. `Ok(None)` for a volume without one; a read-only handle attaches
    /// none, since replay is a write.
    #[inline(never)]
    pub fn attach_journal(
        &mut self,
    ) -> Result<Option<journal::JournalRecovery>, journal::AttachError> {
        if !self.superblock.has_journal() || self.read_only {
            return Ok(None);
        }
        let ino = self.superblock.journal_inum;
        let internal_journal = ino != 0 && ino < self.superblock.first_ino;
        if !internal_journal {
            return Err(journal::AttachError::Unsupported);
        }
        let inode = self.read_inode_num(InodeNum(ino))?;
        if !inode.is_regular_file() {
            return Err(journal::AttachError::BadSuperblock);
        }
        let runs = self.journal_runs(ino, &inode)?;
        let volume = journal::LogVolume {
            block_size: self.block_size,
            extent: journal::LogExtent {
                first_data_block: self.geom.first_data_block().raw(),
                blocks_count: self.geom.blocks_count(),
            },
            csum: self.superblock.metadata_csum(),
            bit64: self.superblock.feature_incompat & slopos_ext4_core::superblock::incompat::BIT64
                != 0,
            inode: ino,
            needs_recovery: self.superblock.needs_recovery(),
        };
        let (log, recovery) = journal::Journal::attach(&runs, volume, self.device)?;
        if recovery.replayed() {
            // The replay wrote home locations under the reads this function
            // just did, the superblock's own block among them.
            self.cache.invalidate_all_clean();
            self.reread_superblock()?;
        }
        self.cache.install_journal(log)?;
        Ok(Some(recovery))
    }

    /// Take the superblock a replay left, refusing one that describes another
    /// shape of volume than the cache was sized for, or one this
    /// implementation may not write.
    #[inline(never)]
    fn reread_superblock(&mut self) -> Result<(), journal::AttachError> {
        let fresh = Self::read_superblock(self.device)?;
        let geom = Ext4Geometry::derive(&fresh)?;
        if geom.block_size() != self.block_size || geom.inode_size() != self.inode_size {
            return Err(journal::AttachError::Corrupt);
        }
        if fresh.requires_readonly() {
            return Err(journal::AttachError::Unsupported);
        }
        self.geom = geom.with_reserve(self.geom.reserved_blocks());
        self.superblock = fresh;
        Ok(())
    }

    /// The journal inode's blocks as runs of consecutive ones from journal
    /// block 0, every one inside the volume: the log writes to them without
    /// consulting the filesystem again. A hole or an unwritten extent is not
    /// a journal.
    #[inline(never)]
    fn journal_runs(
        &mut self,
        ino: u32,
        inode: &Inode,
    ) -> Result<journal::JournalRuns, journal::AttachError> {
        let blocks = u32::try_from(inode.size / u64::from(self.block_size))
            .map_err(|_| journal::AttachError::BadSuperblock)?;
        let mut runs = journal::JournalRuns::new();
        let extend = |runs: &mut journal::JournalRuns, lblk: u32, pblk: u32, len: u32| {
            if let Some(last) = runs.as_mut_slice().last_mut()
                && last.0.checked_add(last.2) == Some(lblk)
                && last.1.checked_add(last.2) == Some(pblk)
                && let Some(grown) = last.2.checked_add(len)
            {
                last.2 = grown;
                return Ok(());
            }
            runs.push((lblk, pblk, len))
        };
        let owner = BlockOwner::File(ino);
        let mut broken = false;
        if inode.uses_extents() {
            let mut failed = false;
            extents::for_each_run(
                inode,
                &mut *self.cache,
                self.device,
                &self.geom,
                owner,
                &mut |e| {
                    let next = runs
                        .as_slice()
                        .last()
                        .map_or(Some(0), |r| r.0.checked_add(r.2));
                    let pblk = u32::try_from(e.pblk).ok();
                    match pblk {
                        Some(pblk) if Some(e.lblk) == next && e.len > 0 && !e.unwritten => {
                            failed |= extend(&mut runs, e.lblk, pblk, e.len).is_err();
                        }
                        _ => broken = true,
                    }
                    !broken && !failed
                },
            )?;
            if failed {
                return Err(Ext4Error::OutOfMemory.into());
            }
        } else {
            for index in 0..blocks {
                let block = blockmap::map_block(
                    inode,
                    FileBlock(index),
                    &self.geom,
                    &mut *self.cache,
                    self.device,
                    owner,
                )?;
                if !block.is_valid() {
                    broken = true;
                    break;
                }
                extend(&mut runs, index, block.raw(), 1).map_err(|_| Ext4Error::OutOfMemory)?;
            }
        }
        let mapped = runs
            .as_slice()
            .last()
            .map_or(0, |r| r.0.saturating_add(r.2));
        let in_volume = runs.as_slice().iter().all(|&(_, pblk, len)| {
            self.geom.checked_owned_block(pblk).is_some()
                && len
                    .checked_sub(1)
                    .and_then(|tail| pblk.checked_add(tail))
                    .is_some_and(|last| self.geom.checked_block(last).is_some())
        });
        if broken || mapped < blocks || !in_volume {
            return Err(journal::AttachError::BadSuperblock);
        }
        Ok(runs)
    }

    /// Whether the log has filled far enough that the flusher should drain it
    /// before an operation is forced to check point under the mount lock.
    pub fn journal_needs_drain(&self) -> bool {
        self.cache.journal_needs_drain()
    }

    /// Make every committed operation durable in the log without a check
    /// point: what the flusher's commit timer and `fsync` do.
    pub fn commit_log(&mut self) -> Result<(), Ext4Error> {
        self.cache.sync_log(self.device)
    }

    /// Slots the log's in-memory ring can still take.
    #[cfg(feature = "tests")]
    pub fn journal_ring_room_for_test(&self) -> u32 {
        self.cache.journal().map_or(0, |j| j.pending_room())
    }

    #[cfg(feature = "tests")]
    pub fn shrink_journal_ring_for_test(&mut self, slots: usize) {
        if let Some(journal) = self.cache.journal_mut() {
            journal.shrink_ring_for_test(slots);
        }
    }

    /// `sync_log` cut short after the records below `limit`: the data flush,
    /// its barrier, then only part of the ring and a barrier — what a crash
    /// part-way through writing the ring leaves.
    #[cfg(feature = "tests")]
    pub fn sync_log_below_for_test(&mut self, limit: u32) -> Result<(), Ext4Error> {
        self.cache
            .flush_where(self.device, |kind, _| kind == cache::BlockKind::Data)?;
        self.device_barrier()?;
        while self.cache.write_log_until(self.device, limit, usize::MAX)? {}
        self.device_barrier()
    }

    /// Close the log's open compound where it stands, as a writeback pass
    /// opening does, and answer the head: a boundary a crash test may cut the
    /// ring at without cutting a transaction.
    #[cfg(feature = "tests")]
    pub fn seal_journal_for_test(&mut self) -> u32 {
        self.cache.seal_log();
        self.cache.journal_head()
    }

    /// Where the log's append point stands. `1` is empty, and so is no log.
    pub fn journal_head(&self) -> u32 {
        self.cache.journal_head()
    }

    #[cfg(feature = "tests")]
    pub fn journal_newest_slot_for_test(&self, block: u32) -> Option<u32> {
        self.cache.journal_newest_slot(block)
    }

    /// Empty the log so the next operation has room to log itself.
    fn checkpoint_journal(&mut self) -> Result<(), Ext4Error> {
        self.sync()
    }

    pub fn flush(&mut self) -> Result<(), Ext4Error> {
        self.sync()
    }

    fn device_barrier(&mut self) -> Result<(), Ext4Error> {
        self.device.flush().map_err(Ext4Error::from)?;
        self.cache.note_barrier();
        Ok(())
    }

    pub fn read_inode(&mut self, ino: u32) -> Result<Inode, Ext4Error> {
        self.read_inode_num(InodeNum(ino))
    }

    /// Byte offset of an inode inside the image, proven to lie within the
    /// group's inode table rather than derived from an unchecked descriptor.
    fn inode_disk_offset(&mut self, ino: InodeNum) -> Result<(BlockNum, usize), Ext4Error> {
        let (group, local) = self.geom.locate_inode(ino).ok_or(Ext4Error::InvalidInode)?;
        let desc = self.read_group_desc(group)?;
        if !desc.inode_table.is_valid() {
            return Err(Ext4Error::InvalidInode);
        }
        let byte_off = desc.inode_table.to_disk_offset(self.block_size).raw()
            + (local as u64 * self.inode_size as u64);
        let blk_raw = u32::try_from(byte_off / self.block_size as u64)
            .map_err(|_| Ext4Error::InvalidInode)?;
        let blk_num = self
            .geom
            .checked_block(blk_raw)
            .ok_or(Ext4Error::InvalidInode)?;
        let within = (byte_off % self.block_size as u64) as usize;
        if within + self.inode_size as usize > self.block_size as usize {
            return Err(Ext4Error::InvalidInode);
        }
        Ok((blk_num, within))
    }

    /// An inode's record, its checksum held to its contents. A record of no
    /// type is never checked: a table a volume left uninitialised holds
    /// zeros there, which no checksum describes.
    fn read_inode_num(&mut self, ino: InodeNum) -> Result<Inode, Ext4Error> {
        let (blk_num, within) = self.inode_disk_offset(ino)?;
        let size = self.inode_size as usize;
        let owner = self.inode_block_owner(ino, blk_num)?;
        let block = self.cache.get_owned(blk_num, self.device, owner)?;
        let record = block.slice(within, size).ok_or(Ext4Error::InvalidInode)?;
        let inode = Inode::parse(record, self.geom.inode_format());
        if let Some(seed) = self.geom.csum_seed()
            && inode.mode != 0
            && !ext4_inode::verify(seed, ino.raw(), record)
        {
            return Err(Ext4Error::BadChecksum);
        }
        Ok(inode)
    }

    /// Classify an inode-table block by the records it carries, so a per-inode
    /// sync can tell it apart from a directory block.
    fn inode_block_owner(
        &mut self,
        ino: InodeNum,
        table_block: BlockNum,
    ) -> Result<BlockOwner, Ext4Error> {
        let (first, last) = self.inode_table_span(ino, table_block)?;
        Ok(BlockOwner::Inodes { first, last })
    }

    /// Write `inode` over its record, keeping the bytes it does not carry,
    /// and restamp the record's checksum.
    fn write_inode_num(&mut self, ino: InodeNum, inode: &Inode) -> Result<(), Ext4Error> {
        self.note_record(ino);
        let (blk_num, within) = self.inode_disk_offset(ino)?;
        let size = self.inode_size as usize;
        let fmt = self.geom.inode_format();
        let seed = self.geom.csum_seed();
        let owner = self.inode_block_owner(ino, blk_num)?;
        let mut block = self.cache.get_owned(blk_num, self.device, owner)?;
        let record = block
            .slice_mut(within, size)
            .ok_or(Ext4Error::InvalidInode)?;
        inode.encode_into(record, fmt)?;
        if let Some(seed) = seed {
            ext4_inode::seal(seed, ino.raw(), record);
        }
        Ok(())
    }

    /// Clear a newly allocated inode's record: an uninitialised table, or a
    /// record a previous owner left, holds bytes a field-wise write would keep.
    /// The extension a larger record carries is sized here, once.
    fn init_inode_record(&mut self, ino: InodeNum) -> Result<(), Ext4Error> {
        let (blk_num, within) = self.inode_disk_offset(ino)?;
        let size = self.inode_size as usize;
        let extra = self.geom.new_extra_isize();
        let owner = self.inode_block_owner(ino, blk_num)?;
        let mut block = self.cache.get_owned(blk_num, self.device, owner)?;
        let record = block
            .slice_mut(within, size)
            .ok_or(Ext4Error::InvalidInode)?;
        record.fill(0);
        if size > ext4_inode::GOOD_OLD_SIZE {
            record[ext4_inode::off::EXTRA_ISIZE..ext4_inode::off::EXTRA_ISIZE + 2]
                .copy_from_slice(&extra.to_le_bytes());
        }
        Ok(())
    }

    pub fn read_file(
        &mut self,
        ino: u32,
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<usize, Ext4Error> {
        self.read_file_pages(ino, offset, &mut [buffer])
    }

    /// [`Self::read_file`] into `pages` back to back, one inode lookup for the
    /// lot: see [`crate::vfs::FileSystem::read_pages`].
    pub fn read_file_pages(
        &mut self,
        ino: u32,
        offset: u64,
        pages: &mut [&mut [u8]],
    ) -> Result<usize, Ext4Error> {
        let inode = self.read_inode_num(InodeNum(ino))?;
        file::read_file(
            &inode,
            offset,
            pages,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(ino),
        )
    }

    /// [`file::plan_read`] over file `ino`.
    pub fn plan_read(
        &mut self,
        ino: u32,
        offset: u64,
        room: usize,
        out: &mut [file::Piece],
    ) -> Result<usize, Ext4Error> {
        let inode = self.read_inode_num(InodeNum(ino))?;
        file::plan_read(
            &inode,
            offset,
            room,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(ino),
            out,
        )
    }

    /// Where sealed regular file `ino`'s bytes lie on the device, back to
    /// back from its start: `None` unless every block of it is mapped,
    /// written, and at its home with nothing newer here or in the log.
    #[inline(never)]
    pub fn sealed_runs(
        &mut self,
        ino: u32,
    ) -> Result<Option<slopos_ostd::KVec<crate::vfs::FileRun>>, Ext4Error> {
        let inode = self.read_inode_num(InodeNum(ino))?;
        if !inode.is_sealed() || !inode.is_regular_file() || !inode.uses_extents() {
            return Ok(None);
        }
        let bs = u64::from(self.block_size);
        let mut runs = slopos_ostd::KVec::<crate::vfs::FileRun>::new();
        let mut whole = true;
        let mut failed = false;
        let cache = &mut *self.cache;
        extents::for_each_run(
            &inode,
            cache,
            self.device,
            &self.geom,
            BlockOwner::File(ino),
            &mut |e| {
                let at = u64::from(e.lblk) * bs;
                if at >= inode.size {
                    return false;
                }
                let next = runs.as_slice().last().map_or(0, |r| r.at + r.len);
                if e.unwritten || e.len == 0 || at != next {
                    whole = false;
                    return false;
                }
                let (device_at, len) = (e.pblk * bs, u64::from(e.len) * bs);
                match runs.as_mut_slice().last_mut() {
                    Some(last) if last.device_at + last.len == device_at => last.len += len,
                    _ => {
                        failed = runs
                            .push(crate::vfs::FileRun { at, device_at, len })
                            .is_err()
                    }
                }
                !failed
            },
        )?;
        if failed {
            return Err(Ext4Error::OutOfMemory);
        }
        let mapped = runs.as_slice().last().map_or(0, |r| r.at + r.len);
        if !whole || mapped < inode.size {
            return Ok(None);
        }
        let home = runs.as_slice().iter().all(|r| {
            (r.device_at / bs..(r.device_at + r.len) / bs)
                .all(|b| u32::try_from(b).is_ok_and(|b| self.cache.home_holds(BlockNum(b))))
        });
        Ok(home.then_some(runs))
    }

    #[inline(never)]
    pub fn write_file(&mut self, ino: u32, offset: u64, buffer: &[u8]) -> Result<usize, Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            let ino_num = InodeNum(ino);
            let mut inode = fs.read_inode_num(ino_num)?;
            if inode.is_sealed() {
                return Err(Ext4Error::Immutable);
            }
            let free_before = fs.superblock.free_blocks_count;
            // A short write still updated the size and kept its blocks, so the
            // inode record must be written whichever way this went; only a
            // zero-byte failure propagates as an error.
            let result = file::write_file(
                &mut inode,
                offset,
                buffer,
                &mut *fs.cache,
                fs.device,
                &fs.geom,
                fs.block_size,
                &mut fs.superblock,
                BlockOwner::File(ino),
            );
            let written = result?;
            time::stamp(&mut inode.mtime);
            time::stamp(&mut inode.ctime);
            fs.note_large_file(&inode);
            fs.write_inode_num(ino_num, &inode)?;
            if fs.superblock.free_blocks_count != free_before {
                fs.superblock_dirty = true;
            }
            Ok(written)
        })
    }

    /// Shrink or extend a regular file. Extension is sparse, following ext4:
    /// the hole reads as zeros and costs no blocks until it is written.
    #[inline(never)]
    pub fn truncate_file(&mut self, ino: u32, new_size: u64) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            let ino_num = InodeNum(ino);
            let mut inode = fs.read_inode_num(ino_num)?;
            if inode.is_sealed() {
                return Err(Ext4Error::Immutable);
            }
            if inode.is_directory() {
                return Err(Ext4Error::IsDirectory);
            }
            if !inode.is_regular_file() {
                return Err(Ext4Error::NotFile);
            }
            // A size past what the block map can address would leave `i_size`
            // naming a block no read could reach. Refused here rather than at
            // that read: this is the only place the size is set.
            if new_size > blockmap::max_file_size(&inode, &fs.geom) {
                return Err(Ext4Error::InvalidRange);
            }
            fs.release_blocks_past(&mut inode, new_size, BlockOwner::File(ino))?;
            time::stamp(&mut inode.mtime);
            time::stamp(&mut inode.ctime);
            fs.note_large_file(&inode);
            fs.write_inode_num(ino_num, &inode)?;
            fs.superblock_dirty = true;
            Ok(())
        })
    }

    /// Set `RO_COMPAT_LARGE_FILE` once a record needs it: see
    /// [`Inode::needs_large_file_feature`].
    fn note_large_file(&mut self, inode: &Inode) {
        if inode.needs_large_file_feature()
            && self.superblock.feature_ro_compat & RO_COMPAT_LARGE_FILE == 0
        {
            self.superblock.feature_ro_compat |= RO_COMPAT_LARGE_FILE;
            self.superblock_dirty = true;
        }
    }

    /// Free every block past `new_size` and update the inode's size and block
    /// count. Shared by `truncate_file` and directory removal.
    fn release_blocks_past(
        &mut self,
        inode: &mut Inode,
        new_size: u64,
        owner: BlockOwner,
    ) -> Result<(), Ext4Error> {
        let geom = self.geom;
        let superblock = &mut self.superblock;
        let cache = &mut *self.cache;
        let device = self.device;
        if inode.uses_extents() {
            if new_size < inode.size {
                let first_free = new_size.div_ceil(u64::from(self.block_size));
                let first_free =
                    FileBlock(u32::try_from(first_free).map_err(|_| Ext4Error::InvalidRange)?);
                extents::truncate(inode, first_free, cache, device, &geom, superblock, owner)?;
                file::zero_tail(
                    inode,
                    new_size,
                    cache,
                    device,
                    &geom,
                    self.block_size,
                    owner,
                )?;
            }
            inode.size = new_size;
            return Ok(());
        }
        // `free_block` needs the same cache and superblock the walk borrows,
        // so the frees are collected and applied after it.
        let mut freed: slopos_ostd::KVec<BlockNum> = slopos_ostd::KVec::new();
        file::truncate(
            inode,
            new_size,
            cache,
            device,
            &geom,
            self.block_size,
            owner,
            &mut |b| freed.push(b).map_err(|_| Ext4Error::OutOfMemory),
        )?;
        for blk in freed.iter() {
            ext4_alloc::free_block(*blk, &geom, superblock, cache, device)?;
        }
        Ok(())
    }

    /// Read a symlink's target into `buffer`, answering the byte count.
    #[inline(never)]
    pub fn read_symlink(&mut self, ino: u32, buffer: &mut [u8]) -> Result<usize, Ext4Error> {
        let inode = self.read_inode_num(InodeNum(ino))?;
        symlink::read_symlink(
            &inode,
            buffer,
            &mut *self.cache,
            self.device,
            &self.geom,
            BlockOwner::File(ino),
        )
    }

    /// Write `mode`'s permission bits through to `i_mode`, leaving the type
    /// nibble — a caller must not turn a file into a directory.
    #[inline(never)]
    pub fn set_mode(&mut self, ino: u32, mode: u16) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            let ino_num = InodeNum(ino);
            let mut inode = fs.read_inode_num(ino_num)?;
            if inode.is_sealed() {
                return Err(Ext4Error::Immutable);
            }
            inode.mode = (inode.mode & !MODE_PERM_MASK) | (mode & MODE_PERM_MASK);
            time::stamp(&mut inode.ctime);
            fs.write_inode_num(ino_num, &inode)
        })
    }

    #[inline(never)]
    pub fn set_owner(
        &mut self,
        ino: u32,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            let ino_num = InodeNum(ino);
            let mut inode = fs.read_inode_num(ino_num)?;
            if inode.is_sealed() {
                return Err(Ext4Error::Immutable);
            }
            inode.uid = uid.unwrap_or(inode.uid);
            inode.gid = gid.unwrap_or(inode.gid);
            time::stamp(&mut inode.ctime);
            fs.write_inode_num(ino_num, &inode)
        })
    }

    /// Write access and modification times through. `None` leaves a field
    /// alone, which is `UTIME_OMIT`. A 128-byte record keeps whole seconds.
    #[inline(never)]
    pub fn set_times(
        &mut self,
        ino: u32,
        atime: Option<InodeTime>,
        mtime: Option<InodeTime>,
    ) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            let ino_num = InodeNum(ino);
            let mut inode = fs.read_inode_num(ino_num)?;
            if inode.is_sealed() {
                return Err(Ext4Error::Immutable);
            }
            if let Some(atime) = atime {
                inode.atime = atime;
            }
            if let Some(mtime) = mtime {
                inode.mtime = mtime;
            }
            time::stamp(&mut inode.ctime);
            fs.write_inode_num(ino_num, &inode)
        })
    }

    /// A second directory entry under `parent` for the existing inode
    /// `target`. Refuses a directory: `..` cannot describe a graph.
    #[inline(never)]
    pub fn link_entry(&mut self, parent: u32, name: &[u8], target: u32) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            if name.is_empty() || name.len() > 255 {
                return Err(Ext4Error::NameTooLong);
            }
            if name == b"." || name == b".." {
                return Err(Ext4Error::AlreadyExists);
            }
            let parent_num = InodeNum(parent);
            let target_num = InodeNum(target);
            if fs.is_volume_inode(target_num) {
                return Err(Ext4Error::InvalidPath);
            }

            let mut target_inode = fs.read_inode_num(target_num)?;
            if target_inode.is_directory() {
                return Err(Ext4Error::IsDirectory);
            }
            if target_inode.is_sealed() {
                return Err(Ext4Error::Immutable);
            }
            if target_inode.links_count >= EXT4_LINK_MAX {
                return Err(Ext4Error::TooManyLinks);
            }

            let mut parent_inode = fs.read_inode_num(parent_num)?;
            if !parent_inode.is_directory() {
                return Err(Ext4Error::NotDirectory);
            }
            if parent_inode.is_sealed() {
                return Err(Ext4Error::Immutable);
            }
            if fs.find_child(parent_num, &parent_inode, name)?.is_some() {
                return Err(Ext4Error::AlreadyExists);
            }
            fs.deindex_directory(parent_num, &mut parent_inode)?;

            let ft = dir_file_type(&target_inode);
            fs.note_entry(parent_num, name);
            dir::append_dir_entry(
                &mut parent_inode,
                target_num,
                name,
                ft,
                &mut *fs.cache,
                fs.device,
                &fs.geom,
                fs.block_size,
                &mut fs.superblock,
                BlockOwner::File(parent_num.raw()),
            )?;

            target_inode.links_count += 1;
            time::stamp(&mut target_inode.ctime);
            fs.write_inode_num(target_num, &target_inode)?;

            time::stamp(&mut parent_inode.mtime);
            time::stamp(&mut parent_inode.ctime);
            fs.write_inode_num(parent_num, &parent_inode)?;
            fs.superblock_dirty = true;
            Ok(())
        })
    }

    /// Seal an inode with `EXT4_IMMUTABLE_FL`.
    #[inline(never)]
    pub fn set_sealed(&mut self, ino: u32) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            let ino_num = InodeNum(ino);
            let mut inode = fs.read_inode_num(ino_num)?;
            if inode.is_immutable() {
                return Ok(());
            }
            inode.flags |= EXT4_IMMUTABLE_FL;
            time::stamp(&mut inode.ctime);
            fs.write_inode_num(ino_num, &inode)
        })
    }

    pub fn inode_flags(&mut self, ino: u32) -> Result<u32, Ext4Error> {
        Ok(self.read_inode_num(InodeNum(ino))?.flags & ondisk::USER_VISIBLE_FL)
    }

    /// Make the inode's visible flags `flags`. `may_seal` is the caller's
    /// authority over the seal; a sealed inode changes nothing else.
    #[inline(never)]
    pub fn set_inode_flags(
        &mut self,
        ino: u32,
        flags: u32,
        may_seal: bool,
    ) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            let ino_num = InodeNum(ino);
            let mut inode = fs.read_inode_num(ino_num)?;
            let changed = (inode.flags & ondisk::USER_VISIBLE_FL) ^ flags;
            if changed == 0 {
                return Ok(());
            }
            if changed & !ondisk::USER_SETTABLE_FL != 0 {
                return Err(Ext4Error::UnsupportedFeature);
            }
            let reseals = changed & EXT4_IMMUTABLE_FL != 0;
            if (reseals && !may_seal) || (!reseals && inode.is_sealed()) {
                return Err(Ext4Error::Immutable);
            }
            inode.flags ^= changed;
            time::stamp(&mut inode.ctime);
            fs.write_inode_num(ino_num, &inode)
        })
    }

    pub fn is_sealed(&mut self, ino: u32) -> Result<bool, Ext4Error> {
        Ok(self.read_inode_num(InodeNum(ino))?.is_sealed())
    }

    pub fn for_each_dir_entry<F>(&mut self, ino: u32, mut f: F) -> Result<(), Ext4Error>
    where
        F: FnMut(DirEntry<'_>) -> bool,
    {
        let inode = self.read_inode_num(InodeNum(ino))?;
        dir::for_each_entry(
            &inode,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(ino),
            &mut f,
        )
    }

    /// Walk a directory from a byte-offset cookie, handing the callback the
    /// cookie that resumes *after* each entry. Answers the cookie the walk
    /// reached, which equals the directory's size once it is exhausted.
    pub fn for_each_dir_entry_from<F>(
        &mut self,
        ino: u32,
        start: u64,
        mut f: F,
    ) -> Result<u64, Ext4Error>
    where
        F: FnMut(u64, DirEntry<'_>) -> bool,
    {
        let inode = self.read_inode_num(InodeNum(ino))?;
        dir::for_each_entry_from(
            &inode,
            start,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(ino),
            &mut f,
        )
    }

    /// One name under one directory — the only directory lookup the kernel
    /// has, and so the single place the name index hooks; see
    /// [`dir::lookup_child`].
    #[inline(never)]
    pub fn lookup_child(&mut self, parent: u32, name: &[u8]) -> Result<InodeNum, Ext4Error> {
        let parent_inode = self.read_inode_num(InodeNum(parent))?;
        if !parent_inode.is_directory() {
            return Err(Ext4Error::NotDirectory);
        }
        let found = dir::lookup_child(
            &parent_inode,
            name,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(parent),
        )?;
        if self.is_volume_inode(found) {
            return Err(Ext4Error::DirectoryFormat);
        }
        Ok(found)
    }

    /// A reserved inode the volume keeps for itself — the journal, the resize
    /// inode — which no name may reach.
    fn is_volume_inode(&self, ino: InodeNum) -> bool {
        ino != InodeNum::ROOT && ino.raw() < self.superblock.first_ino
    }

    /// Whether the name index can answer a miss in `ino` without scanning it.
    /// The index is an accelerator with no observable behaviour of its own, so
    /// this is the only way to tell that a directory fell back to scanning.
    pub fn dir_index_complete(&self, ino: u32) -> bool {
        self.cache.dir_index_complete(ino)
    }

    /// Clear `EXT4_INDEX_FL` before the first mutation of a directory that
    /// carries it.
    ///
    /// Nothing here builds an htree, and the linear inserter places entries in
    /// exactly the slack an index node hides (see [`ondisk::EXT4_INDEX_FL`]) —
    /// leaving an image Linux still reads as indexed over a tree this kernel
    /// destroyed. De-indexing is the honest resolution: the linear view of an
    /// indexed directory is already correct, which is what the compatibility
    /// htree was designed around. Under checksums the index blocks carry no
    /// leaf tail, so they are rewritten as the empty leaves they read as.
    ///
    /// The superblock's `dir_index` COMPAT bit is left alone: it says indexes
    /// may exist on the volume, not that this directory has one. An
    /// uncounted directory is refused with `TooManyLinks`: its link count
    /// means something only while it is indexed.
    fn deindex_directory(&mut self, ino: InodeNum, inode: &mut Inode) -> Result<(), Ext4Error> {
        if !inode.is_indexed() {
            return Ok(());
        }
        if inode.is_uncounted_directory() {
            return Err(Ext4Error::TooManyLinks);
        }
        let owner = BlockOwner::File(ino.raw());
        if let Some(seed) = dir::dir_seed(&self.geom, owner, inode) {
            self.linearize_index_blocks(inode, seed, owner)?;
        }
        inode.flags &= !EXT4_INDEX_FL;
        time::stamp(&mut inode.ctime);
        self.write_inode_num(ino, inode)
    }

    /// Give every block of an indexed directory that carries no leaf tail —
    /// the root and the interior nodes — the linear form its records already
    /// read as, and a tail.
    #[inline(never)]
    fn linearize_index_blocks(
        &mut self,
        inode: &Inode,
        seed: u32,
        owner: BlockOwner,
    ) -> Result<(), Ext4Error> {
        use slopos_ext4_core::dir as ext4_dir;
        let bs = u64::from(self.block_size);
        for index in 0..inode.size.div_ceil(bs) {
            let file_block = FileBlock(u32::try_from(index).map_err(|_| Ext4Error::InvalidBlock)?);
            let phys = blockmap::map_block(
                inode,
                file_block,
                &self.geom,
                &mut *self.cache,
                self.device,
                owner,
            )?;
            if !phys.is_valid() {
                return Err(Ext4Error::DirectoryFormat);
            }
            let mut block = self.cache.get_owned(phys, self.device, owner)?;
            if ext4_dir::has_tail(block.data()) {
                continue;
            }
            let root = index == 0;
            let expected = if root {
                ext4_dir::is_htree_root(block.data())
            } else {
                ext4_dir::is_htree_node(block.data())
            };
            if !expected {
                return Err(Ext4Error::DirectoryFormat);
            }
            let data = block.data_mut();
            if root {
                ext4_dir::linearize_root(data, true);
            } else {
                ext4_dir::linearize_node(data, true);
            }
            ext4_dir::seal(seed, data);
        }
        Ok(())
    }

    pub fn resolve_path(&mut self, path: &[u8]) -> Result<u32, Ext4Error> {
        if path.is_empty() || path[0] != b'/' {
            return Err(Ext4Error::PathNotFound);
        }
        let mut current = InodeNum::ROOT;
        for component in path[1..].split(|&b| b == b'/') {
            if component.is_empty() || component == b"." {
                continue;
            }
            let inode = self.read_inode_num(current)?;
            if !inode.is_directory() {
                return Err(Ext4Error::NotDirectory);
            }
            if component == b".." {
                current = dir::lookup_child(
                    &inode,
                    b"..",
                    &mut *self.cache,
                    self.device,
                    &self.geom,
                    self.block_size,
                    BlockOwner::File(current.raw()),
                )
                .unwrap_or(current);
            } else {
                current = dir::lookup_child(
                    &inode,
                    component,
                    &mut *self.cache,
                    self.device,
                    &self.geom,
                    self.block_size,
                    BlockOwner::File(current.raw()),
                )?;
            }
        }
        Ok(current.raw())
    }

    pub fn create_file(&mut self, parent: u32, name: &[u8]) -> Result<u32, Ext4Error> {
        self.create_owned(parent, name, NewInode::File, Owner::ROOT, 0o644)
    }

    pub fn create_directory(&mut self, parent: u32, name: &[u8]) -> Result<u32, Ext4Error> {
        self.create_owned(parent, name, NewInode::Directory, Owner::ROOT, 0o755)
    }

    /// A named pipe: a blockless inode whose data lives in the kernel's pipe.
    pub fn create_fifo(&mut self, parent: u32, name: &[u8]) -> Result<u32, Ext4Error> {
        self.create_owned(parent, name, NewInode::Fifo, Owner::ROOT, 0o644)
    }

    /// Create a symlink under `parent` pointing at `target`. Targets of 60
    /// bytes or fewer are fast symlinks, stored inline in `i_block`.
    pub fn create_symlink(
        &mut self,
        parent: u32,
        name: &[u8],
        target: &[u8],
    ) -> Result<u32, Ext4Error> {
        self.create_symlink_owned(parent, name, target, Owner::ROOT)
    }

    pub fn create_symlink_owned(
        &mut self,
        parent: u32,
        name: &[u8],
        target: &[u8],
        owner: Owner,
    ) -> Result<u32, Ext4Error> {
        self.create_owned(parent, name, NewInode::Symlink(target), owner, 0o777)
    }

    /// A new inode under `parent`; `mode` is its permission bits, which a
    /// symlink ignores.
    #[inline(never)]
    pub fn create_owned(
        &mut self,
        parent: u32,
        name: &[u8],
        kind: NewInode<'_>,
        owner: Owner,
        mode: u16,
    ) -> Result<u32, Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| fs.create_inode_entry(InodeNum(parent), name, kind, owner, mode))
            .map(|n| n.raw())
    }

    #[inline(never)]
    fn create_inode_entry(
        &mut self,
        parent_num: InodeNum,
        name: &[u8],
        kind: NewInode<'_>,
        owner: Owner,
        mode: u16,
    ) -> Result<InodeNum, Ext4Error> {
        if name.is_empty() || name.len() > 255 {
            return Err(Ext4Error::NameTooLong);
        }
        if name == b"." || name == b".." {
            return Err(Ext4Error::AlreadyExists);
        }
        let mut parent = self.read_inode_num(parent_num)?;
        if !parent.is_directory() {
            return Err(Ext4Error::NotDirectory);
        }
        if parent.is_sealed() {
            return Err(Ext4Error::Immutable);
        }
        let is_dir = matches!(kind, NewInode::Directory);
        if is_dir && parent.subdir_links_full() {
            return Err(Ext4Error::TooManyLinks);
        }

        // Without this a second create writes a second record under the same
        // name: lookup answers whichever comes first and the other inode is
        // unreachable to every ext4 implementation.
        if self.find_child(parent_num, &parent, name)?.is_some() {
            return Err(Ext4Error::AlreadyExists);
        }
        self.deindex_directory(parent_num, &mut parent)?;

        let new_ino = self.allocate_new_inode(parent_num, kind, owner, mode)?;

        let ft = match kind {
            NewInode::Directory => DIR_FT_DIR,
            NewInode::File => DIR_FT_REG_FILE,
            NewInode::Fifo => ondisk::DIR_FT_FIFO,
            NewInode::Socket => ondisk::DIR_FT_SOCK,
            NewInode::Symlink(_) => DIR_FT_SYMLINK,
        };
        self.note_entry(parent_num, name);
        dir::append_dir_entry(
            &mut parent,
            new_ino,
            name,
            ft,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            &mut self.superblock,
            BlockOwner::File(parent_num.raw()),
        )?;

        if is_dir {
            parent.link_subdir();
            self.adjust_used_dirs(new_ino, 1)?;
        }
        time::stamp(&mut parent.mtime);
        time::stamp(&mut parent.ctime);
        self.write_inode_num(parent_num, &parent)?;
        self.superblock_dirty = true;

        Ok(new_ino)
    }

    /// An inode beside `parent_num`'s, its record written, still nameless.
    #[inline(never)]
    fn allocate_new_inode(
        &mut self,
        parent_num: InodeNum,
        kind: NewInode<'_>,
        owner: Owner,
        mode: u16,
    ) -> Result<InodeNum, Ext4Error> {
        let parent_group = self
            .geom
            .locate_inode(parent_num)
            .map(|(g, _)| g)
            .ok_or(Ext4Error::InvalidInode)?;
        let new_ino = ext4_alloc::allocate_inode(
            parent_group,
            &self.geom,
            &mut self.superblock,
            &mut *self.cache,
            self.device,
        )?;
        self.note_life(new_ino);
        self.init_inode_record(new_ino)?;

        let mut new_inode = self.build_new_inode(new_ino, parent_num, kind, mode)?;
        new_inode.uid = owner.uid;
        new_inode.gid = owner.gid;
        let now = time::now_or_unset();
        new_inode.atime = now;
        new_inode.ctime = now;
        new_inode.mtime = now;
        new_inode.crtime = now;
        self.write_inode_num(new_ino, &new_inode)?;
        Ok(new_ino)
    }

    /// The in-memory record for a newly allocated inode, with the data blocks
    /// a directory or a slow symlink needs already written.
    #[inline(never)]
    fn build_new_inode(
        &mut self,
        new_ino: InodeNum,
        parent_num: InodeNum,
        kind: NewInode<'_>,
        mode: u16,
    ) -> Result<Inode, Ext4Error> {
        let generation = self.cache.next_generation();
        if let NewInode::Symlink(target) = kind {
            return self.build_symlink_inode(new_ino, target, generation);
        }
        let mut inode = Inode::EMPTY;
        inode.mode = mode & 0o7777
            | match kind {
                NewInode::Directory => MODE_DIRECTORY,
                NewInode::Fifo => ondisk::MODE_FIFO,
                NewInode::Socket => ondisk::MODE_SOCKET,
                _ => MODE_FILE,
            };
        inode.links_count = 1;
        inode.generation = generation;
        // Readers hold a FIFO's or a socket's `i_block` to zero, so it takes
        // no extent tree.
        if self.geom.extents() && !matches!(kind, NewInode::Fifo | NewInode::Socket) {
            inode.flags |= EXT4_EXTENTS_FL;
            extents::init_root(&mut inode);
        }
        if matches!(kind, NewInode::Directory) {
            inode.links_count = 2;
            self.init_dir_block(&mut inode, new_ino, parent_num)?;
        }
        Ok(inode)
    }

    #[inline(never)]
    fn build_symlink_inode(
        &mut self,
        new_ino: InodeNum,
        target: &[u8],
        generation: u32,
    ) -> Result<Inode, Ext4Error> {
        let owner = BlockOwner::File(new_ino.raw());
        let data_block = if symlink::symlink_needs_block(target) {
            Some(ext4_alloc::allocate_block_near(
                self.inode_goal(new_ino),
                &self.geom,
                &mut self.superblock,
                &mut *self.cache,
                self.device,
            )?)
        } else {
            None
        };
        let mut inode = symlink::create_symlink_inode(
            target,
            self.block_size,
            data_block,
            self.geom.extents(),
            &mut *self.cache,
            self.device,
            owner,
        )?;
        inode.generation = generation;
        Ok(inode)
    }

    /// A new directory's first block: `.` and `..`, and the checksum tail.
    #[inline(never)]
    fn init_dir_block(
        &mut self,
        inode: &mut Inode,
        new_ino: InodeNum,
        parent_num: InodeNum,
    ) -> Result<(), Ext4Error> {
        let owner = BlockOwner::File(new_ino.raw());
        let first_block = blockmap::ensure_data_block(
            inode,
            FileBlock(0),
            &mut *self.cache,
            self.device,
            &self.geom,
            &mut self.superblock,
            owner,
        )?;
        let seed = dir::dir_seed(&self.geom, owner, inode);
        let mut blk = self.cache.get_zero_owned(first_block, self.device, owner)?;
        let data = blk.data_mut();
        let end = dir::usable(self.block_size, seed);
        let dot_rec = 12;
        ondisk::write_dir_entry(&mut data[..dot_rec], new_ino, b".", DIR_FT_DIR, dot_rec);
        let dotdot_rec = end - dot_rec;
        ondisk::write_dir_entry(
            &mut data[dot_rec..dot_rec + dotdot_rec],
            parent_num,
            b"..",
            DIR_FT_DIR,
            dotdot_rec,
        );
        if seed.is_some() {
            slopos_ext4_core::dir::write_tail(data);
        }
        dir::seal_block(seed, data);
        inode.size = u64::from(self.block_size);
        Ok(())
    }

    /// Where a new inode's first block should go: the first block of its own
    /// group, which keeps a directory's files beside it.
    fn inode_goal(&self, ino: InodeNum) -> BlockNum {
        self.geom
            .locate_inode(ino)
            .and_then(|(group, _)| self.geom.block_of(group, 0))
            .unwrap_or(BlockNum::ZERO)
    }

    /// Move the `used_dirs_count` of the group holding `ino` by `delta`.
    /// `e2fsck` reports a stale one, and the allocator's directory-spreading
    /// heuristic is what the field exists for.
    fn adjust_used_dirs(&mut self, ino: InodeNum, delta: i32) -> Result<(), Ext4Error> {
        let (group, _) = self.geom.locate_inode(ino).ok_or(Ext4Error::InvalidInode)?;
        let mut desc = self.read_group_desc(group)?;
        desc.used_dirs_count = desc.used_dirs_count.saturating_add_signed(delta);
        ext4_alloc::write_group_desc(group, &desc, &self.geom, &mut *self.cache, self.device)
    }

    /// Remove a name, freeing the inode when it was the last one.
    #[inline(never)]
    pub fn unlink_entry(&mut self, parent: u32, name: &[u8]) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            fs.remove_entry(
                InodeNum(parent),
                name,
                RemoveKind::NonDirectory,
                LastLink::Free,
                None,
            )
            .map(|_| ())
        })
    }

    /// Remove the name of `victim`, `last_link` saying what happens to the inode
    /// when it was the last one. [`Ext4Error::VictimChanged`] when it names
    /// another inode.
    #[inline(never)]
    pub fn remove_victim(
        &mut self,
        parent: u32,
        name: &[u8],
        victim: u32,
        last_link: LastLink,
    ) -> Result<Removed, Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            fs.remove_entry(
                InodeNum(parent),
                name,
                RemoveKind::NonDirectory,
                last_link,
                Some(InodeNum(victim)),
            )
        })
    }

    /// Remove an empty directory: `rmdir(2)`'s semantics, including the
    /// parent's `links_count` decrement for the vanished `..`.
    ///
    /// Never orphans: `open` refuses a directory, so no descriptor can be
    /// holding one when its last link goes.
    #[inline(never)]
    pub fn remove_directory(&mut self, parent: u32, name: &[u8]) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            fs.remove_entry(
                InodeNum(parent),
                name,
                RemoveKind::Directory,
                LastLink::Free,
                None,
            )
            .map(|_| ())
        })
    }

    /// `expected` is the inode the name must name, for a caller that decided
    /// `last_link` for one.
    #[inline(never)]
    fn remove_entry(
        &mut self,
        parent_num: InodeNum,
        name: &[u8],
        kind: RemoveKind,
        last_link: LastLink,
        expected: Option<InodeNum>,
    ) -> Result<Removed, Ext4Error> {
        if name == b"." || name == b".." {
            return Err(Ext4Error::NotEmpty);
        }
        let mut parent_inode = self.read_inode_num(parent_num)?;
        if !parent_inode.is_directory() {
            return Err(Ext4Error::NotDirectory);
        }
        if parent_inode.is_sealed() {
            return Err(Ext4Error::Immutable);
        }

        let target_num = dir::lookup_child(
            &parent_inode,
            name,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(parent_num.raw()),
        )?;
        if expected.is_some_and(|expected| expected != target_num) {
            return Err(Ext4Error::VictimChanged);
        }
        let mut target = self.read_inode_num(target_num)?;
        if target.is_sealed() {
            return Err(Ext4Error::Immutable);
        }

        let is_dir = target.is_directory();
        match kind {
            RemoveKind::NonDirectory if is_dir => return Err(Ext4Error::IsDirectory),
            RemoveKind::Directory if !is_dir => return Err(Ext4Error::NotDirectory),
            _ => {}
        }
        if is_dir
            && !dir::is_dir_empty(
                &target,
                &mut *self.cache,
                self.device,
                &self.geom,
                self.block_size,
                BlockOwner::File(target_num.raw()),
            )?
        {
            return Err(Ext4Error::NotEmpty);
        }
        self.deindex_directory(parent_num, &mut parent_inode)?;
        if is_dir {
            // The inode number is about to become free, and the next
            // directory allocated it must not inherit this one's names.
            self.cache.forget_dir_index(target_num.raw());
        }

        self.note_entry(parent_num, name);
        dir::remove_dir_entry(
            &parent_inode,
            name,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(parent_num.raw()),
        )?;

        // A name is not the inode: an image any other writer produced may
        // carry several names for one, and freeing its blocks while another
        // still points at them hands a live file to the next allocation. A
        // directory is exempt — its two links both go with this removal.
        let was_last = is_dir || target.links_count <= 1;
        let removed = if !was_last {
            target.links_count -= 1;
            time::stamp(&mut target.ctime);
            self.write_inode_num(target_num, &target)?;
            Removed::Kept
        } else if last_link == LastLink::Orphan {
            // POSIX: the name is gone but the file is not. `links_count` drops
            // to zero so no other reader treats the inode as reachable, and
            // the orphan list tells the next `e2fsck` to finish the free if
            // this boot never gets to.
            target.links_count = 0;
            time::stamp(&mut target.ctime);
            self.write_inode_num(target_num, &target)?;
            self.orphan_push(target_num)?;
            Removed::Orphaned(target_num)
        } else {
            self.free_detached_inode(target_num, &mut target, is_dir)?;
            Removed::Freed
        };

        self.lost_entry(parent_num, is_dir)?;
        self.superblock_dirty = true;
        Ok(removed)
    }

    /// Restamp a directory that lost an entry, and the link a subdirectory's
    /// `..` held. Re-read rather than taken from the caller: removing the
    /// entry may have rewritten the record.
    #[inline(never)]
    fn lost_entry(&mut self, dir_num: InodeNum, subdir: bool) -> Result<(), Ext4Error> {
        let mut dir = self.read_inode_num(dir_num)?;
        if subdir {
            dir.unlink_subdir();
        }
        time::stamp(&mut dir.mtime);
        time::stamp(&mut dir.ctime);
        self.write_inode_num(dir_num, &dir)
    }

    /// Free the blocks and the inode of a record that no name reaches.
    #[inline(never)]
    fn free_detached_inode(
        &mut self,
        target_num: InodeNum,
        target: &mut Inode,
        is_dir: bool,
    ) -> Result<(), Ext4Error> {
        // A fast symlink's target lives in `i_block`, which the block walk
        // would otherwise read as fifteen block numbers and free.
        if target.uses_extents() || !target.is_fast_symlink() {
            self.release_file_blocks(target, BlockOwner::File(target_num.raw()))?;
        }
        self.release_xattr_block(target)?;
        self.note_life(target_num);
        ext4_alloc::free_inode(
            target_num,
            &self.geom,
            &mut self.superblock,
            &mut *self.cache,
            self.device,
        )?;
        if is_dir {
            self.adjust_used_dirs(target_num, -1)?;
        }

        // `i_dtime` is what every other ext4 implementation stamps on a free,
        // and what `e2fsck` reads to tell a freed inode from a corrupt one.
        target.mode = 0;
        target.links_count = 0;
        target.blocks = 0;
        target.size = 0;
        target.flags = 0;
        target.block = [BlockNum::ZERO; 15];
        target.file_acl = 0;
        target.dtime = time::now_unix();
        self.write_inode_num(target_num, target)
    }

    /// Give up the inode's reference to its extended-attribute block, freeing
    /// the block when it was the last. Several inodes may share one.
    fn release_xattr_block(&mut self, inode: &Inode) -> Result<(), Ext4Error> {
        if inode.file_acl == 0 {
            return Ok(());
        }
        let block = u32::try_from(inode.file_acl)
            .ok()
            .and_then(|raw| self.geom.checked_block(raw))
            .ok_or(Ext4Error::InvalidBlock)?;
        let seed = self.geom.csum_seed();
        let remaining = {
            let mut cached = self
                .cache
                .get_owned(block, self.device, BlockOwner::Other)?;
            let data = cached.data();
            if !xattr::is_xattr_block(data) || xattr::refcount(data) == 0 {
                return Err(Ext4Error::InvalidBlock);
            }
            if let Some(seed) = seed
                && !xattr::verify(seed, u64::from(block.raw()), data)
            {
                return Err(Ext4Error::BadChecksum);
            }
            let remaining = xattr::refcount(data) - 1;
            if remaining > 0 {
                let data = cached.data_mut();
                xattr::set_refcount(data, remaining);
                if let Some(seed) = seed {
                    xattr::seal(seed, u64::from(block.raw()), data);
                }
            }
            remaining
        };
        if remaining == 0 {
            ext4_alloc::free_block(
                block,
                &self.geom,
                &mut self.superblock,
                &mut *self.cache,
                self.device,
            )?;
            self.cache.invalidate(block);
        }
        Ok(())
    }

    /// Complete the deferred free of an orphaned inode: unthread it from the
    /// list and release its blocks.
    ///
    /// Idempotent against an inode that is not on the list: a second call does
    /// nothing rather than freeing a live file.
    #[inline(never)]
    pub fn release_orphan(&mut self, ino: u32) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            let ino = InodeNum(ino);
            let mut inode = fs.read_inode_num(ino)?;
            // A record that gained a link, or that is already freed, is not
            // this orphan any more. Freeing it would take a live file with it.
            if inode.links_count != 0 || inode.mode == 0 {
                return Ok(());
            }
            if !fs.orphan_remove(ino)? {
                return Ok(());
            }
            let is_dir = inode.is_directory();
            fs.free_detached_inode(ino, &mut inode, is_dir)?;
            fs.superblock_dirty = true;
            Ok(())
        })
    }

    /// Push `ino` onto the head of the on-disk orphan list.
    ///
    /// The inode's own record carries the next member's number in `i_dtime`,
    /// ext4's own mechanism: a freed inode's `i_dtime` is a deletion timestamp
    /// and an orphan's is a link, told apart by `links_count == 0` with a
    /// nonzero `i_mode`. The head is written last, so a crash leaves a list
    /// shorter than the truth rather than one naming an inode that never
    /// joined.
    fn orphan_push(&mut self, ino: InodeNum) -> Result<(), Ext4Error> {
        let head = self.superblock.last_orphan;
        if head == ino.raw() {
            return Ok(());
        }
        let mut inode = self.read_inode_num(ino)?;
        inode.dtime = head;
        self.write_inode_num(ino, &inode)?;
        // The member's next-pointer must be *on the device* before the head
        // names it: `write_inode_num` only dirties a cached block, whereas
        // `write_orphan_head` writes through and barriers. Without this a
        // crash leaves the head naming an inode whose `i_dtime` is still its
        // pre-push value, truncating the chain behind it. Under a log the
        // ordering comes from the commit, which the head write defers past.
        if self.cache.journal().is_none() {
            self.flush_inode_record(ino)?;
        }
        self.superblock.last_orphan = ino.raw();
        self.superblock_dirty = true;
        self.write_orphan_head()
    }

    /// Put one inode's table block on the device and barrier behind it.
    ///
    /// Narrower than [`Self::sync_inode`] on purpose: this orders one record
    /// against a superblock field, nothing more.
    fn flush_inode_record(&mut self, ino: InodeNum) -> Result<(), Ext4Error> {
        let (table_block, _) = self.inode_disk_offset(ino)?;
        if self.cache.flush_block(table_block, self.device)? {
            self.device_barrier()?;
        }
        Ok(())
    }

    /// Unthread `ino`, answering whether it was on the list at all.
    ///
    /// Bounded by the inode count: a damaged image can carry a cycle, and this
    /// walk must terminate rather than spin under the mount lock.
    fn orphan_remove(&mut self, ino: InodeNum) -> Result<bool, Ext4Error> {
        let target = ino.raw();
        if self.superblock.last_orphan == target {
            let next = self.read_inode_num(ino)?.dtime;
            self.superblock.last_orphan = next;
            self.superblock_dirty = true;
            // Immediate, where a push defers: removal shares a transaction
            // with the free that overwrites this member's `i_dtime`, so a head
            // published after the commit would name an inode whose chain link
            // is already gone — and the next drain would stop there.
            self.write_orphan_head_now()?;
            return Ok(true);
        }

        let mut current = self.superblock.last_orphan;
        let mut steps = 0u32;
        let limit = self.geom.inodes_count();
        while current != 0 {
            steps += 1;
            if steps > limit {
                return Err(Ext4Error::DirectoryFormat);
            }
            let mut prev = self.read_inode_num(InodeNum(current))?;
            if prev.dtime == target {
                prev.dtime = self.read_inode_num(ino)?.dtime;
                self.write_inode_num(InodeNum(current), &prev)?;
                return Ok(true);
            }
            current = prev.dtime;
        }
        Ok(false)
    }

    /// The head pointer goes to the device on the spot, barriered, rather than
    /// waiting for a `sync`.
    ///
    /// This is the field that makes an unreachable inode recoverable, and the
    /// window it covers is the one in which the kernel may not write again.
    ///
    /// Under a log it is *deferred to the commit*: writing the head from
    /// inside the operation would publish a field of a transaction that may
    /// still roll back.
    fn write_orphan_head(&mut self) -> Result<(), Ext4Error> {
        if self.in_transaction && self.cache.journal().is_some() {
            self.pending_orphan_head = Some(self.superblock.last_orphan);
            return Ok(());
        }
        self.write_orphan_head_now()
    }

    /// Whether a deferred head write is owed.
    fn take_pending_orphan_head(&mut self) -> Option<u32> {
        self.pending_orphan_head.take()
    }

    #[inline(never)]
    fn write_orphan_head_now(&mut self) -> Result<(), Ext4Error> {
        let mut sb_buf = [0u8; 1024];
        self.device
            .read_at(1024, &mut sb_buf)
            .map_err(Ext4Error::reading)?;
        sb_buf[S_LAST_ORPHAN_OFF..S_LAST_ORPHAN_OFF + 4]
            .copy_from_slice(&self.superblock.last_orphan.to_le_bytes());
        ondisk::seal_superblock(&mut sb_buf);
        self.device
            .write_at(1024, &sb_buf)
            .map_err(Ext4Error::from)?;
        self.device_barrier()
    }

    /// Free every inode the orphan list names, at mount, on an image this
    /// implementation may write. Answers how many were reclaimed.
    ///
    /// The crash-recovery half: a boot that died with an unlinked file still
    /// open left its blocks reachable from nowhere but this list. Bounded by
    /// the inode count, stopping at the first member that no longer looks like
    /// an orphan, so a damaged list leaks space rather than freeing a live
    /// file. A member it cannot read leaves the list for the next mount.
    #[inline(never)]
    pub fn drain_orphans(&mut self) -> Result<u32, Ext4Error> {
        if self.read_only || self.superblock.last_orphan == 0 {
            return Ok(0);
        }
        let mut freed = 0u32;
        let limit = self.geom.inodes_count();
        while self.superblock.last_orphan >= self.superblock.first_ino && freed <= limit {
            let ino = InodeNum(self.superblock.last_orphan);
            let inode = match self.read_inode_num(ino) {
                Ok(inode) => inode,
                Err(Ext4Error::InvalidInode) => break,
                Err(e) => return Err(e),
            };
            if inode.links_count != 0 || inode.mode == 0 {
                break;
            }
            self.release_orphan(ino.raw())?;
            freed += 1;
        }
        // Whatever the walk stopped on is no longer something this
        // implementation can drain; clearing the head hands the remainder to
        // `e2fsck` rather than re-walking it on every mount.
        if self.superblock.last_orphan != 0 {
            self.superblock.last_orphan = 0;
            self.superblock_dirty = true;
            self.write_orphan_head()?;
        }
        Ok(freed)
    }

    pub fn orphan_head(&self) -> u32 {
        self.superblock.last_orphan
    }

    /// Move `old_name` under `old_parent` to `new_name` under `new_parent`.
    ///
    /// The new entry is written before the old is removed; see
    /// `rename_link_new`.
    pub fn rename_entry(
        &mut self,
        old_parent: u32,
        old_name: &[u8],
        new_parent: u32,
        new_name: &[u8],
    ) -> Result<(), Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            fs.rename_within(
                InodeNum(old_parent),
                old_name,
                InodeNum(new_parent),
                new_name,
                LastLink::Free,
                None,
            )
            .map(|_| ())
        })
    }

    /// `rename` where the destination must name `displaced`, or nothing for
    /// `None`, and `last_link` says what happens to that inode when the name was
    /// its last: a rename over an open file is the `unlink` hazard.
    pub fn rename_over_victim(
        &mut self,
        old_parent: u32,
        old_name: &[u8],
        new_parent: u32,
        new_name: &[u8],
        displaced: Option<u32>,
        last_link: LastLink,
    ) -> Result<Removed, Ext4Error> {
        self.check_writable()?;
        self.transaction(|fs| {
            fs.rename_within(
                InodeNum(old_parent),
                old_name,
                InodeNum(new_parent),
                new_name,
                last_link,
                Some(displaced.map(InodeNum)),
            )
        })
    }

    /// Split into `#[inline(never)]` stages: each holds an `Inode` or two
    /// live, and one frame carrying all of them plus the inlined bodies of
    /// `remove_entry` and the directory helpers exceeds the 2 KiB stack cap.
    fn rename_within(
        &mut self,
        old_parent: InodeNum,
        old_name: &[u8],
        new_parent: InodeNum,
        new_name: &[u8],
        displaced_policy: LastLink,
        expected: Option<Option<InodeNum>>,
    ) -> Result<Removed, Ext4Error> {
        if new_name.is_empty() || new_name.len() > 255 {
            return Err(Ext4Error::NameTooLong);
        }
        for name in [old_name, new_name] {
            if name == b"." || name == b".." {
                return Err(Ext4Error::InvalidPath);
            }
        }
        if old_parent == new_parent && old_name == new_name {
            return Ok(Removed::Kept);
        }

        let Some(plan) = self.rename_plan(old_parent, old_name, new_parent, new_name, expected)?
        else {
            return Ok(Removed::Kept);
        };

        let mut removed = Removed::Kept;
        if let Some(kind) = plan.displaced {
            // POSIX: a directory may only be renamed over an *empty* one, and
            // that check lives in `remove_entry`. A directory is never
            // orphaned.
            let policy = match kind {
                RemoveKind::Directory => LastLink::Free,
                RemoveKind::NonDirectory => displaced_policy,
            };
            removed = self.remove_entry(new_parent, new_name, kind, policy, None)?;
        }

        self.rename_link_new(new_parent, new_name, &plan)?;
        self.rename_unlink_old(old_parent, old_name, &plan)?;

        if plan.source_is_dir && old_parent != new_parent {
            self.rename_fix_dotdot(plan.source, new_parent)?;
        }

        let mut moved = self.read_inode_num(plan.source)?;
        time::stamp(&mut moved.ctime);
        self.write_inode_num(plan.source, &moved)?;
        self.superblock_dirty = true;

        Ok(removed)
    }

    /// Validate a rename and describe what it will do. `Ok(None)` means the
    /// rename is a no-op because both names already denote one inode.
    /// `expected` is what the destination must name, for a caller that looked.
    #[inline(never)]
    fn rename_plan(
        &mut self,
        old_parent: InodeNum,
        old_name: &[u8],
        new_parent: InodeNum,
        new_name: &[u8],
        expected: Option<Option<InodeNum>>,
    ) -> Result<Option<RenamePlan>, Ext4Error> {
        let source = self
            .lookup_in_dir(old_parent, old_name)?
            .ok_or(Ext4Error::PathNotFound)?;

        let (source_is_dir, file_type) = {
            let source_inode = self.read_inode_num(source)?;
            if source_inode.is_sealed() {
                return Err(Ext4Error::Immutable);
            }
            (source_inode.is_directory(), dir_file_type(&source_inode))
        };

        // Splicing a directory into its own subtree detaches it and everything
        // under it: unreachable from the root, and unremovable because the
        // walk that would find it starts there.
        if source_is_dir && (source == new_parent || self.is_ancestor(source, new_parent)?) {
            return Err(Ext4Error::InvalidPath);
        }

        let existing = self.lookup_in_dir(new_parent, new_name)?;
        if expected.is_some_and(|expected| expected != existing) {
            return Err(Ext4Error::VictimChanged);
        }

        let mut displaced = None;
        if let Some(existing) = existing {
            if existing == source {
                return Ok(None);
            }
            let existing_is_dir = self.read_inode_num(existing)?.is_directory();
            match (source_is_dir, existing_is_dir) {
                (true, false) => return Err(Ext4Error::NotDirectory),
                (false, true) => return Err(Ext4Error::IsDirectory),
                _ => {}
            }
            displaced = Some(if existing_is_dir {
                RemoveKind::Directory
            } else {
                RemoveKind::NonDirectory
            });
        }

        Ok(Some(RenamePlan {
            source,
            source_is_dir,
            file_type,
            displaced,
            reparenting: old_parent != new_parent,
        }))
    }

    /// Look a name up in a directory that must be one, and must not be sealed
    /// — the two checks every mutation through a parent needs, kept in one
    /// frame so the caller holds no parent `Inode` across the rest of its work.
    #[inline(never)]
    fn lookup_in_dir(
        &mut self,
        parent: InodeNum,
        name: &[u8],
    ) -> Result<Option<InodeNum>, Ext4Error> {
        let parent_inode = self.read_inode_num(parent)?;
        if !parent_inode.is_directory() {
            return Err(Ext4Error::NotDirectory);
        }
        if parent_inode.is_sealed() {
            return Err(Ext4Error::Immutable);
        }
        self.find_child(parent, &parent_inode, name)
    }

    /// `None` only when the lookup proved the name absent: any other failure
    /// says nothing, and taking it for absence writes a second record.
    fn find_child(
        &mut self,
        parent: InodeNum,
        parent_inode: &Inode,
        name: &[u8],
    ) -> Result<Option<InodeNum>, Ext4Error> {
        match dir::lookup_child(
            parent_inode,
            name,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(parent.raw()),
        ) {
            Ok(found) => Ok(Some(found)),
            Err(Ext4Error::PathNotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write the new entry. Deliberately before the old one is removed: a
    /// crash here leaves two names for one inode, which `e2fsck` reconciles,
    /// where the other order would leave none and lose the file.
    #[inline(never)]
    fn rename_link_new(
        &mut self,
        new_parent: InodeNum,
        new_name: &[u8],
        plan: &RenamePlan,
    ) -> Result<(), Ext4Error> {
        let mut target_parent = self.read_inode_num(new_parent)?;
        if plan.source_is_dir && plan.reparenting && target_parent.subdir_links_full() {
            return Err(Ext4Error::TooManyLinks);
        }
        self.deindex_directory(new_parent, &mut target_parent)?;
        self.note_entry(new_parent, new_name);
        dir::append_dir_entry(
            &mut target_parent,
            plan.source,
            new_name,
            plan.file_type,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            &mut self.superblock,
            BlockOwner::File(new_parent.raw()),
        )?;
        if plan.source_is_dir && plan.reparenting {
            target_parent.link_subdir();
        }
        time::stamp(&mut target_parent.mtime);
        time::stamp(&mut target_parent.ctime);
        self.write_inode_num(new_parent, &target_parent)
    }

    #[inline(never)]
    fn rename_unlink_old(
        &mut self,
        old_parent: InodeNum,
        old_name: &[u8],
        plan: &RenamePlan,
    ) -> Result<(), Ext4Error> {
        // Re-read: `append_dir_entry` may have grown the shared parent when
        // both ends name one directory.
        let mut source_parent = self.read_inode_num(old_parent)?;
        self.deindex_directory(old_parent, &mut source_parent)?;
        self.note_entry(old_parent, old_name);
        dir::remove_dir_entry(
            &source_parent,
            old_name,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(old_parent.raw()),
        )?;
        let mut source_parent = self.read_inode_num(old_parent)?;
        if plan.source_is_dir && plan.reparenting {
            source_parent.unlink_subdir();
        }
        time::stamp(&mut source_parent.mtime);
        time::stamp(&mut source_parent.ctime);
        self.write_inode_num(old_parent, &source_parent)
    }

    #[inline(never)]
    fn rename_fix_dotdot(
        &mut self,
        moved: InodeNum,
        new_parent: InodeNum,
    ) -> Result<(), Ext4Error> {
        let mut inode = self.read_inode_num(moved)?;
        // `..` sits in the htree root, whose own checksum tail a leaf's would
        // overwrite.
        self.deindex_directory(moved, &mut inode)?;
        dir::update_dotdot(
            &inode,
            new_parent,
            &mut *self.cache,
            self.device,
            &self.geom,
            self.block_size,
            BlockOwner::File(moved.raw()),
        )
    }

    /// Whether `ancestor` is on the `..` chain above `descendant`. Bounded by
    /// the inode count, so a `..` cycle in a damaged image terminates.
    fn is_ancestor(&mut self, ancestor: InodeNum, descendant: InodeNum) -> Result<bool, Ext4Error> {
        let mut current = descendant;
        let mut steps = 0u32;
        let limit = self.geom.inodes_count();
        while current != InodeNum::ROOT {
            if current == ancestor {
                return Ok(true);
            }
            steps += 1;
            if steps > limit {
                return Err(Ext4Error::DirectoryFormat);
            }
            let inode = self.read_inode_num(current)?;
            let parent = dir::lookup_child(
                &inode,
                b"..",
                &mut *self.cache,
                self.device,
                &self.geom,
                self.block_size,
                BlockOwner::File(current.raw()),
            )?;
            if parent == current {
                break;
            }
            current = parent;
        }
        Ok(current == ancestor)
    }

    pub fn remove_path(&mut self, path: &[u8]) -> Result<(), Ext4Error> {
        let (parent_path, name) = ondisk::split_parent(path).ok_or(Ext4Error::PathNotFound)?;
        let parent = self.resolve_path(parent_path)?;
        self.unlink_entry(parent, name)
    }

    fn read_group_desc(&mut self, group: GroupIdx) -> Result<GroupDesc, Ext4Error> {
        ext4_alloc::read_group_desc(group, &self.geom, self.cache, self.device)
    }

    /// Write an inode record verbatim, so a test can construct on-disk states
    /// this implementation has no operation for — a second hard link, above
    /// all, which every other ext4 writer produces and `unlink` must honour.
    #[cfg(feature = "tests")]
    pub fn write_inode_for_test(&mut self, ino: u32, inode: &Inode) -> Result<(), Ext4Error> {
        self.write_inode_num(InodeNum(ino), inode)
    }

    /// The block holding `index` of `ino`'s data, whichever mapping it uses.
    #[cfg(feature = "tests")]
    pub fn block_of_for_test(&mut self, ino: u32, index: u32) -> Result<u32, Ext4Error> {
        let inode = self.read_inode_num(InodeNum(ino))?;
        blockmap::map_block(
            &inode,
            FileBlock(index),
            &self.geom,
            &mut *self.cache,
            self.device,
            BlockOwner::File(ino),
        )
        .map(|b| b.raw())
    }

    /// A group's directory count, which `e2fsck` cross-checks against the
    /// inodes it finds.
    pub fn group_used_dirs(&mut self, group: u32) -> Result<u32, Ext4Error> {
        let group = self.geom.group(group).ok_or(Ext4Error::InvalidBlock)?;
        Ok(self.read_group_desc(group)?.used_dirs_count)
    }

    /// Free every block an inode owns, whichever mapping it uses.
    fn release_file_blocks(&mut self, inode: &Inode, owner: BlockOwner) -> Result<(), Ext4Error> {
        if inode.uses_extents() {
            let mut tree = *inode;
            return extents::truncate(
                &mut tree,
                FileBlock(0),
                &mut *self.cache,
                self.device,
                &self.geom,
                &mut self.superblock,
                owner,
            );
        }
        for blk in inode.block.iter().take(12) {
            if blk.is_valid() {
                ext4_alloc::free_block(
                    *blk,
                    &self.geom,
                    &mut self.superblock,
                    &mut *self.cache,
                    self.device,
                )?;
            }
        }

        let mut freed: slopos_ostd::KVec<BlockNum> = slopos_ostd::KVec::new();
        for (slot, depth) in [(12usize, 1u32), (13, 2), (14, 3)] {
            let root = inode.block[slot];
            if !root.is_valid() {
                continue;
            }
            // `free_indirect` hands back every block it walks; the frees are
            // applied afterwards because the superblock and the cache it
            // needs are borrowed for the walk.
            file::free_indirect(
                root,
                depth,
                &mut self.cache,
                self.device,
                &self.geom,
                owner,
                &mut |b| {
                    freed.push(b).map_err(|_| Ext4Error::OutOfMemory)?;
                    Ok(())
                },
            )?;
            freed.push(root).map_err(|_| Ext4Error::OutOfMemory)?;
        }

        for blk in freed.iter() {
            ext4_alloc::free_block(
                *blk,
                &self.geom,
                &mut self.superblock,
                &mut *self.cache,
                self.device,
            )?;
        }

        Ok(())
    }

    #[inline(never)]
    fn write_superblock(&mut self) -> Result<(), Ext4Error> {
        let mut sb_buf = [0u8; 1024];
        self.device
            .read_at(1024, &mut sb_buf)
            .map_err(Ext4Error::reading)?;
        self.superblock.encode_mutable_fields(&mut sb_buf);
        ondisk::SuperblockBookkeeping::stamp_write(&mut sb_buf, time::now_unix_opt());
        ondisk::seal_superblock(&mut sb_buf);
        self.device
            .write_at(1024, &sb_buf)
            .map_err(Ext4Error::from)?;
        Ok(())
    }
}
