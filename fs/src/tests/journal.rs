//! The jbd2 journal, and the bounded writeback pass it makes safe.
//!
//! Most fixtures are ext4 volumes whose journal is inode 8, as the image
//! builder makes them, so they take the attach path a boot takes;
//! [`synthetic_log`] serves tests that need more slots than that journal has.
//!
//! Every mount goes through [`with_log`] and the probe device reports through
//! statics rather than a handle the bodies would carry: one `Ext4Fs` plus one
//! `BlockCache` already fills a 2 KiB frame.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use slopos_ext4_core::superblock::{self as sbk, incompat::RECOVER, off};
use slopos_ostd::{KBox, KVec};
use slopos_testing::{TestResult, fail};

use super::{Ext2ImageSpec, FIX_FILE_BLOCK, build_ext2_image, ext4_image};
use crate::blockdev::{BlockDevice, BlockDeviceError, MemoryBlockDevice};
use crate::ext4::cache::{BlockCache, BlockKind, CACHE_ENTRIES_MIN};
use crate::ext4::journal::{
    AttachError, Journal, JournalRecovery, JournalRuns, LogExtent, LogVolume, MAX_LOG_SLOTS,
};
use crate::ext4::types::BlockNum;
use crate::ext4::{Ext4Error, Ext4Fs, ReadOnlyReason};

/// Comfortably above `journal::MIN_LOG_SLOTS`, and small enough to leave the
/// fixture room to allocate.
const LOG_BLOCKS: u32 = 48;
const IMAGE_BLOCKS: u32 = 512;
/// First block a synthetic log may take as a slot: past the fixture's reserves.
const SPARE_BASE: u32 = FIX_FILE_BLOCK + 1;
/// Held back at the top of the volume, so a replay is observable at a home
/// location no log slot writes to.
const HOME_BLOCKS: u32 = 4;
const HOME_FIRST: u32 = IMAGE_BLOCKS - HOME_BLOCKS;
const JOURNAL_INO: u32 = 8;
const PAYLOAD: &[u8] = b"a transaction the home locations never saw";

static PROBE_WRITES: AtomicUsize = AtomicUsize::new(0);
static PROBE_FLUSHES: AtomicUsize = AtomicUsize::new(0);
/// Offset of the first write since the counters were cleared, so a test can
/// assert on write *order* and not only on volume.
static PROBE_FIRST: AtomicU64 = AtomicU64::new(u64::MAX);
static PROBE_REFUSES: AtomicBool = AtomicBool::new(false);
static PROBE_INTERRUPTS: AtomicBool = AtomicBool::new(false);
/// A read covering this offset is refused once, then the probe disarms.
static PROBE_REFUSE_READ_AT: AtomicU64 = AtomicU64::new(u64::MAX);
/// Counts writes down to one the device acknowledges and never lands: a torn
/// log write whose later blocks, commit record included, still reach the
/// medium. Zero is disarmed.
static PROBE_DROP_IN: AtomicUsize = AtomicUsize::new(0);

/// Counts writes and flushes down to the one whose requester is killed while
/// the device holds it. Zero is disarmed.
static PROBE_KILL_IN: AtomicUsize = AtomicUsize::new(0);
/// Whether the write of a killed requester reaches the medium all the same.
static PROBE_KILL_LANDS: AtomicBool = AtomicBool::new(false);
/// Every read answers a device fault.
static PROBE_READS_FAULT: AtomicBool = AtomicBool::new(false);

/// Whether this request is the one [`PROBE_KILL_IN`] was counting down to.
fn probe_killed() -> bool {
    let left = PROBE_KILL_IN.load(Ordering::Relaxed);
    if left != 0 {
        PROBE_KILL_IN.store(left - 1, Ordering::Relaxed);
    }
    left == 1
}

/// Counts writes, and can be made to refuse writes or reads part-way through a
/// test.
/// Refusing only once armed is what the retraction test needs: the log must
/// attach before the failure it is measuring.
struct ProbeDevice {
    inner: MemoryBlockDevice,
}

impl ProbeDevice {
    fn new(inner: MemoryBlockDevice) -> Self {
        PROBE_WRITES.store(0, Ordering::Relaxed);
        PROBE_FLUSHES.store(0, Ordering::Relaxed);
        PROBE_FIRST.store(u64::MAX, Ordering::Relaxed);
        PROBE_REFUSES.store(false, Ordering::Relaxed);
        PROBE_INTERRUPTS.store(false, Ordering::Relaxed);
        PROBE_REFUSE_READ_AT.store(u64::MAX, Ordering::Relaxed);
        PROBE_DROP_IN.store(0, Ordering::Relaxed);
        PROBE_KILL_IN.store(0, Ordering::Relaxed);
        PROBE_READS_FAULT.store(false, Ordering::Relaxed);
        Self { inner }
    }
}

impl BlockDevice for ProbeDevice {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
        if PROBE_INTERRUPTS.load(Ordering::Relaxed) {
            return Err(BlockDeviceError::Interrupted);
        }
        if PROBE_READS_FAULT.load(Ordering::Relaxed) {
            return Err(BlockDeviceError::DeviceFault);
        }
        let armed = PROBE_REFUSE_READ_AT.load(Ordering::Relaxed);
        if (offset..offset + buffer.len() as u64).contains(&armed)
            && PROBE_REFUSE_READ_AT
                .compare_exchange(armed, u64::MAX, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            return Err(BlockDeviceError::Interrupted);
        }
        self.inner.read_at(offset, buffer)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<(), BlockDeviceError> {
        if PROBE_REFUSES.load(Ordering::Relaxed) {
            return Err(BlockDeviceError::InvalidBuffer);
        }
        if probe_killed() {
            if PROBE_KILL_LANDS.load(Ordering::Relaxed) {
                self.inner.write_at(offset, buffer)?;
            }
            return Err(BlockDeviceError::Abandoned);
        }
        let drop_in = PROBE_DROP_IN.load(Ordering::Relaxed);
        if drop_in != 0 {
            PROBE_DROP_IN.store(drop_in - 1, Ordering::Relaxed);
            if drop_in == 1 {
                return Ok(());
            }
        }
        PROBE_WRITES.fetch_add(1, Ordering::Relaxed);
        let _ =
            PROBE_FIRST.compare_exchange(u64::MAX, offset, Ordering::Relaxed, Ordering::Relaxed);
        self.inner.write_at(offset, buffer)
    }

    fn capacity(&self) -> u64 {
        self.inner.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }

    fn flush(&self) -> Result<(), BlockDeviceError> {
        PROBE_FLUSHES.fetch_add(1, Ordering::Relaxed);
        if probe_killed() {
            return Err(BlockDeviceError::Interrupted);
        }
        Ok(())
    }
}

fn plain_image() -> Option<MemoryBlockDevice> {
    build_ext2_image(Ext2ImageSpec {
        blocks: IMAGE_BLOCKS,
        inodes: 32,
        file_name: None,
        file_data: None,
        file_block: FIX_FILE_BLOCK,
    })
}

/// Mount `device` and hand the handle to `body`. Its own frame, as
/// `tests::with_mounted` is.
#[inline(never)]
fn with_log(
    device: &dyn BlockDevice,
    body: fn(&mut Ext4Fs<'_>) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let (sb, geom) = Ext4Fs::mount_params(device).map_err(|_| "mount_params")?;
    let mut cache =
        BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN).map_err(|_| "cache")?;
    let mut fs = Ext4Fs::new(device, &mut cache, sb, geom);
    body(&mut fs)
}

/// A clean ext4 volume with a jbd2 journal, as an idle boot leaves one.
pub(super) fn journal_image() -> Option<MemoryBlockDevice> {
    ext4_image(IMAGE_BLOCKS, LOG_BLOCKS)
}

/// Attach the journal and stamp the volume in use: what a writable mount
/// does, in that order.
fn attach(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    match fs.attach_journal() {
        Ok(Some(_)) => {}
        Ok(None) => return Err("the fixture's journal was not attached"),
        Err(_) => return Err("attach failed"),
    }
    fs.mark_dirty_on_disk().map_err(|_| "the in-use stamp")
}

/// An operation the log committed and nothing else wrote home survives a mount
/// that never saw a clean unmount — the whole point of having a log.
pub fn test_ext4_journal_replays_an_unsynced_operation() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, log_one_operation) {
        return fail!("staging the transaction: {}", msg);
    }
    let Ok((sb, ..)) = Ext4Fs::mount_params(&device) else {
        return fail!("the staged image no longer parses");
    };
    if Ext4Fs::mount_read_only_reason(&sb, &device) != Some(ReadOnlyReason::NeedsRecovery) {
        return fail!("the image should read as needing recovery");
    }
    match with_log(&device, replay_and_check) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn log_one_operation(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"logged.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    // The commit timer's work and no more: the records are on the medium and
    // the home locations are not, which is exactly what a power cut here
    // leaves.
    fs.commit_log().map_err(|_| "commit")
}

/// What the superblock on `device` says of damage, and whether its journal
/// still needs replaying.
fn damage_marks(device: &MemoryBlockDevice) -> (bool, bool) {
    use slopos_ext4_core::bytes::{le16, le32};
    device.with_buffer_mut(|buf| {
        let sb = &buf[1024..2048];
        (
            le16(sb, off::STATE) & crate::ext4::ondisk::EXT4_ERROR_FS != 0,
            le32(sb, off::FEATURE_INCOMPAT) & RECOVER != 0,
        )
    })
}

/// The next write that marks the volume damaged is a killed requester's, and
/// never lands.
static KILL_THE_MARK: AtomicBool = AtomicBool::new(false);

/// A [`ProbeDevice`] the test still reaches while a mount holds it.
struct SharedProbe(slopos_ostd::KArc<ProbeDevice>);

impl BlockDevice for SharedProbe {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
        self.0.read_at(offset, buffer)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<(), BlockDeviceError> {
        let marks = offset == 1024
            && slopos_ext4_core::bytes::le16(buffer, off::STATE)
                & crate::ext4::ondisk::EXT4_ERROR_FS
                != 0;
        if marks && KILL_THE_MARK.swap(false, Ordering::Relaxed) {
            return Err(BlockDeviceError::Abandoned);
        }
        self.0.write_at(offset, buffer)
    }

    fn capacity(&self) -> u64 {
        self.0.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.0.logical_block_size()
    }

    fn flush(&self) -> Result<(), BlockDeviceError> {
        self.0.flush()
    }
}

/// Mount `device` at [`DAMAGE_MP`], as `mount(2)` does a disk.
fn mount_damage(
    device: &slopos_ostd::KArc<ProbeDevice>,
    read_only: bool,
) -> crate::vfs::VfsResult<crate::ext4_vfs::Ext4MountInfo> {
    use crate::vfs::VfsError;
    use crate::vfs::init::{vfs_ext4_pool_claim, vfs_ext4_pool_release};

    let device = KBox::try_new(SharedProbe(device.clone())).map_err(|_| VfsError::NoSpace)?;
    let fs = vfs_ext4_pool_claim().ok_or(VfsError::NoSpace)?;
    let mounted = fs
        .attach(device, read_only)
        .and_then(|info| crate::vfs::mount(DAMAGE_MP, fs, 0).map(|_| info));
    if mounted.is_err() {
        vfs_ext4_pool_release(fs, false);
    }
    mounted
}

const DAMAGE_MP: &[u8] = b"/tmp/ext4_damage";
const DAMAGE_FILE: &[u8] = b"/tmp/ext4_damage/new.txt";
const LOGGED_FILE: &[u8] = b"/tmp/ext4_damage/logged.txt";

/// Damage outlives the mount that found it: the volume is marked, a mark a
/// killed requester left unwritten is written by whoever comes next, and the
/// next mount refuses writes while keeping what the journal still held.
pub fn test_ext4_damage_is_recorded_for_the_next_mount() -> TestResult {
    use slopos_ostd::KArc;

    use crate::vfs::init::vfs_ext4_unmount_named;
    use crate::vfs::{vfs_init_builtin_filesystems, vfs_mkdir, vfs_rmdir};

    let Some((image, layout)) = super::ext4_image_laid_out(IMAGE_BLOCKS, LOG_BLOCKS) else {
        return TestResult::Skipped;
    };
    // In the bitmap of an inode no test here makes: only its checksum tells,
    // and only a create reads it.
    let at = layout.inode_bitmap as usize * 1024 + 7;
    let Ok(device) = KArc::try_new(ProbeDevice::new(image)) else {
        return fail!("out of memory");
    };
    if vfs_init_builtin_filesystems().is_err() || vfs_mkdir(DAMAGE_MP).is_err() {
        return fail!("the fixture could not be set up");
    }
    let outcome = damage_found_body(&device, at).and_then(|()| damage_remounted_body(&device));
    KILL_THE_MARK.store(false, Ordering::Relaxed);
    let _ = vfs_ext4_unmount_named(DAMAGE_MP);
    let _ = vfs_rmdir(DAMAGE_MP);
    match outcome {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn damage_found_body(
    device: &slopos_ostd::KArc<ProbeDevice>,
    at: usize,
) -> Result<(), &'static str> {
    use crate::vfs::init::vfs_ext4_unmount_named;
    use crate::vfs::{VfsError, vfs_open};

    device.inner.with_buffer_mut(|buf| buf[at] ^= 1);
    let info = mount_damage(device, false).map_err(|_| "mount")?;
    if info.read_only {
        return Err("a volume with nothing recorded mounted read-only");
    }

    KILL_THE_MARK.store(true, Ordering::Relaxed);
    if vfs_open(DAMAGE_FILE, true).is_ok() {
        return Err("a create went through a bitmap that fails its checksum");
    }
    if KILL_THE_MARK.load(Ordering::Relaxed) {
        return Err("no mark was written, so the retry is not tested");
    }
    if !matches!(vfs_open(DAMAGE_FILE, true), Err(VfsError::ReadOnly)) {
        return Err("the damage did not latch the mount");
    }
    if !damage_marks(&device.inner).0 {
        return Err("the damage was not recorded on the volume");
    }
    vfs_ext4_unmount_named(DAMAGE_MP).map_err(|_| "unmount")?;
    if !damage_marks(&device.inner).0 {
        return Err("the unmount cleared the mark");
    }

    // Repaired but for the mark, with a synced file only the journal holds.
    device.inner.with_buffer_mut(|buf| buf[at] ^= 1);
    with_log(&**device, log_one_operation)
}

#[inline(never)]
fn damage_remounted_body(device: &slopos_ostd::KArc<ProbeDevice>) -> Result<(), &'static str> {
    use crate::vfs::init::vfs_ext4_unmount_named;
    use crate::vfs::{VfsError, vfs_open, vfs_stat};

    if damage_marks(&device.inner) != (true, true) {
        return Err("staging the marked volume");
    }
    // The second asks for read-only, which a journal still to be replayed
    // would refuse.
    for (asked, reason) in [
        (false, ReadOnlyReason::ErrorsRecorded),
        (true, ReadOnlyReason::Requested),
    ] {
        let info =
            mount_damage(device, asked).map_err(|_| "a marked volume could not be mounted")?;
        if info.read_only_reason != Some(reason) {
            return Err("a marked volume mounted for another reason than its mark");
        }
        if !matches!(vfs_open(DAMAGE_FILE, true), Err(VfsError::ReadOnly)) {
            return Err("a marked volume took a write");
        }
        if vfs_stat(LOGGED_FILE).map(|stat| stat.size) != Ok(PAYLOAD.len() as u64) {
            return Err("a file synced before the damage is missing");
        }
        vfs_ext4_unmount_named(DAMAGE_MP).map_err(|_| "unmount")?;
        if damage_marks(&device.inner) != (true, false) {
            return Err("the mark is gone, or the journal is still to be replayed");
        }
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_damage_is_recorded_for_the_next_mount,
    suite = fs
);

/// A read-only mount of a volume whose journal needs recovery is refused:
/// it may not replay, and the homes are older than the journal.
pub fn test_ext4_read_only_mount_needing_recovery_is_refused() -> TestResult {
    use crate::vfs::VfsError;
    use crate::vfs::init::{vfs_ext4_pool_claim, vfs_ext4_pool_release};

    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, log_one_operation) {
        return fail!("staging the transaction: {}", msg);
    }
    let Ok(device) = KBox::try_new(device) else {
        return fail!("out of memory");
    };
    let Some(fs) = vfs_ext4_pool_claim() else {
        return fail!("the ext4 pool handed out no instance");
    };
    let attached = fs.attach(device, true).map(|_| ());
    vfs_ext4_pool_release(fs, false);
    match attached {
        Err(VfsError::ReadOnly) => TestResult::Pass,
        Ok(()) => fail!("a read-only mount came up over a journal it could not replay"),
        Err(_) => fail!("the refusal was not EROFS"),
    }
}

/// Freed blocks are kept as runs: a file freed end to end costs one entry,
/// and a block between two runs joins them.
pub fn test_ext4_freed_blocks_are_kept_as_runs() -> TestResult {
    use crate::ext4::cache::BlockRuns;

    let mut runs = BlockRuns::new();
    for block in (1000..5000).chain([20, 22, 10]) {
        runs.insert(block);
    }
    if runs.runs() != 4 {
        return fail!("{} runs where four were freed", runs.runs());
    }
    runs.insert(21);
    if runs.runs() != 3 || !runs.contains(20) || !runs.contains(22) {
        return fail!("the block between two runs did not join them");
    }
    if runs.contains(999) || runs.contains(5000) || !runs.contains(4999) || runs.contains(11) {
        return fail!("a run's bounds are off");
    }
    let mut more = BlockRuns::new();
    more.insert(5000);
    more.insert(9);
    runs.absorb(&more);
    if runs.runs() != 3 || !runs.contains(5000) || !runs.contains(9) {
        return fail!("absorbing runs did not merge them");
    }
    TestResult::Pass
}

/// A journal holding a transaction under a clear `needs_recovery` is not
/// replayed: its copies may be older than the homes, and `e2fsck` decides.
pub fn test_ext4_journal_under_a_clear_flag_is_not_replayed() -> TestResult {
    use slopos_ext4_core::bytes::{le32, put_le32};

    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, log_one_operation) {
        return fail!("staging the transaction: {}", msg);
    }
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[1024..2048];
        put_le32(
            sb,
            off::FEATURE_INCOMPAT,
            le32(sb, off::FEATURE_INCOMPAT) & !RECOVER,
        );
        sbk::seal(sb);
    });
    let refused = with_log(&device, |fs| match fs.attach_journal() {
        Err(AttachError::Unflagged) => match fs.resolve_path(b"/logged.txt") {
            Err(_) => Ok(()),
            Ok(_) => Err("the transaction reached its homes"),
        },
        _ => Err("a live journal under a clear flag was attached"),
    });
    match refused {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

/// An operation whose records never left the in-memory ring is not
/// replayed, and neither is anything after it: the mount comes back at the
/// last durable commit, not at a mix of old homes and half a transaction.
pub fn test_ext4_journal_drops_an_uncommitted_ring_whole() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, commit_one_then_stage_one) {
        return fail!("staging: {}", msg);
    }
    match with_log(&device, replay_keeps_only_the_commit) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn commit_one_then_stage_one(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"logged.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    fs.commit_log().map_err(|_| "commit")?;
    // One more operation, which the fixture's small log still has headroom
    // for — a second would check point everything.
    fs.create_file(2, b"lost.txt")
        .map_err(|_| "second create")?;
    Ok(())
}

fn replay_keeps_only_the_commit(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    replay_and_check(fs)?;
    if fs.resolve_path(b"/lost.txt").is_ok() {
        return Err("a create that never left the ring was replayed");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_drops_an_uncommitted_ring_whole,
    suite = fs
);

/// Blocks a large write puts in a file: more than the log takes data for, so
/// they wait in the cache with no record.
const UNLOGGED_BLOCKS: usize = 24;

fn unlogged_byte(i: usize) -> u8 {
    (i % 251) as u8 | 1
}

/// A large write's data has no record, so it must reach its home before that
/// write's commit does — even when a later operation frees the blocks before
/// either commit leaves the ring, and the crash keeps the first commit and
/// loses the second.
pub fn test_ext4_journal_orders_data_a_later_truncate_frees() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, write_then_truncate_then_crash) {
        return fail!("staging: {}", msg);
    }
    match with_log(&device, expect_the_write) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn write_then_truncate_then_crash(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let bs = fs.block_size() as usize;
    let mut payload = KVec::<u8>::zeroed(UNLOGGED_BLOCKS * bs).map_err(|_| "payload")?;
    for (i, byte) in payload.as_mut_slice().iter_mut().enumerate() {
        *byte = unlogged_byte(i);
    }
    let ino = fs.create_file(2, b"large.bin").map_err(|_| "create")?;
    fs.write_file(ino, 0, payload.as_slice())
        .map_err(|_| "write")?;
    // Sealed here, as a pass opening between the two would: otherwise the
    // truncate joins the write's compound and the cut below takes both.
    let written = fs.seal_journal_for_test();
    fs.truncate_file(ino, 0).map_err(|_| "truncate")?;
    fs.sync_log_below_for_test(written)
        .map_err(|_| "partial log sync")
}

fn expect_the_write(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    match fs.attach_journal() {
        Ok(Some(recovery)) if recovery.replayed() => {}
        Ok(Some(_)) => return Err("the log held the write's commit and replayed nothing"),
        Ok(None) => return Err("no log on the remount"),
        Err(_) => return Err("attach failed on the remount"),
    }
    let ino = fs
        .resolve_path(b"/large.bin")
        .map_err(|_| "the replay did not restore the file")?;
    let bs = fs.block_size() as usize;
    let mut buf = KVec::<u8>::zeroed(UNLOGGED_BLOCKS * bs).map_err(|_| "buffer")?;
    let read = fs
        .read_file(ino, 0, buf.as_mut_slice())
        .map_err(|_| "read back")?;
    if read != buf.len() {
        return Err("the replay kept the truncate the crash lost");
    }
    if buf
        .as_slice()
        .iter()
        .enumerate()
        .any(|(i, &b)| b != unlogged_byte(i))
    {
        return Err("the replayed file points at blocks its data never reached");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_orders_data_a_later_truncate_frees,
    suite = fs
);

fn replay_and_check(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let recovery = match fs.attach_journal() {
        Ok(Some(recovery)) => recovery,
        Ok(None) => return Err("no log on the remount"),
        Err(_) => return Err("attach failed on the remount"),
    };
    if !recovery.replayed() {
        return Err("the log held a committed transaction and replayed nothing");
    }
    let ino = fs
        .resolve_path(b"/logged.txt")
        .map_err(|_| "the replay did not restore the name")?;
    let mut buf = [0u8; 64];
    let read = fs.read_file(ino, 0, &mut buf).map_err(|_| "read back")?;
    if &buf[..read] != PAYLOAD {
        return Err("the replayed file holds the wrong bytes");
    }
    Ok(())
}

/// A commit that cannot reach the medium leaves neither the log nor the
/// filesystem carrying half an operation. With the ring deferring records,
/// the commit that meets the device is the one that finds the ring full.
pub fn test_ext4_journal_retracts_a_failed_commit() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, retract_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn retract_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    // A ring shorter than the log's headroom, so it fills before the log
    // forces a check point, and the next create cannot fit without writing
    // it out.
    fs.shrink_journal_ring_for_test(12);
    let mut name = *b"fill00.txt";
    let mut n = 0u8;
    while fs.journal_ring_room_for_test() >= 8 {
        name[4] = b'0' + n / 10;
        name[5] = b'0' + n % 10;
        fs.create_file(2, &name).map_err(|_| "filling create")?;
        n += 1;
        if n >= 100 {
            return Err("the ring never filled");
        }
    }
    let head = fs.journal_head();
    PROBE_REFUSES.store(true, Ordering::Relaxed);
    let mut path = *b"/doomed0.txt";
    let mut refused = false;
    for k in 0..8u8 {
        path[7] = b'0' + k;
        if fs.create_file(2, &path[1..]).is_err() {
            refused = true;
            break;
        }
    }
    PROBE_REFUSES.store(false, Ordering::Relaxed);
    if !refused {
        return Err("creates whose commit could not be written all reported success");
    }
    if fs.resolve_path(&path).is_ok() {
        return Err("the retracted name is still resolvable");
    }
    // A rollback drops the entries it touched and re-reads them from the
    // ring, so what must hold is the names, not the dirty count.
    if fs.journal_head() < head {
        return Err("the retraction rewound past committed operations");
    }
    fs.resolve_path(b"/fill00.txt")
        .map_err(|_| "a committed create was lost with the retraction")?;
    // Still whole once the device takes writes again.
    fs.commit_log().map_err(|_| "commit after recovery")?;
    fs.resolve_path(b"/fill00.txt")
        .map_err(|_| "a committed create was lost")?;
    Ok(())
}

/// A read refused because its requester was killed says nothing about the
/// image: the operation fails and the mount stays writable.
pub fn test_ext4_killed_read_is_not_damage() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, killed_read_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn killed_read_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"killed.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    fs.sync().map_err(|_| "sync")?;
    fs.cache_drop_clean_for_test();
    let mut buf = [0u8; 64];
    PROBE_INTERRUPTS.store(true, Ordering::Relaxed);
    let read = fs.read_file(ino, 0, &mut buf);
    let read = fs.note_result(read);
    PROBE_INTERRUPTS.store(false, Ordering::Relaxed);
    if read != Err(Ext4Error::Interrupted) {
        return Err("the refused read did not answer Interrupted");
    }
    if fs.corruption_seen() {
        return Err("a refused read latched the mount as damaged");
    }
    let n = fs
        .read_file(ino, 0, &mut buf)
        .map_err(|_| "read after the kill")?;
    if &buf[..n] != PAYLOAD {
        return Err("the reread holds the wrong bytes");
    }
    Ok(())
}

/// A read the device cannot answer fails the request that made it, and the
/// mount goes on writing.
pub fn test_ext4_failed_read_is_not_damage() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, failed_read_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn failed_read_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"kept.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    fs.sync().map_err(|_| "sync")?;

    let mut buf = [0u8; 64];
    fs.cache_drop_clean_for_test();
    PROBE_READS_FAULT.store(true, Ordering::Relaxed);
    let read = fs.read_file(ino, 0, &mut buf);
    let read = fs.note_result(read);
    let created = fs.create_file(2, b"refused.txt");
    let created = fs.note_result(created);
    PROBE_READS_FAULT.store(false, Ordering::Relaxed);
    if read != Err(Ext4Error::ReadFault) || created.is_ok() {
        return Err("an operation went ahead on blocks it could not read");
    }
    if fs.corruption_seen() {
        return Err("a failed read latched the mount as damaged");
    }

    let n = fs
        .read_file(ino, 0, &mut buf)
        .map_err(|_| "read once the device answers")?;
    if &buf[..n] != PAYLOAD {
        return Err("the reread holds the wrong bytes");
    }
    if fs.resolve_path(b"/refused.txt").is_ok() {
        return Err("the refused create left its name behind");
    }
    fs.create_file(2, b"after.txt")
        .map_err(|_| "create once the device answers")?;
    fs.sync().map_err(|_| "sync once the device answers")
}

slopos_testing::stest!(name = test_ext4_failed_read_is_not_damage, suite = fs);

/// A requester killed at any write or flush costs its own request and nothing
/// else: the mount goes on, and a crash after that still finds everything a
/// commit reported durable.
///
/// Exhaustive over the workload's requests, each with the killed write landed
/// and not. What it guards is every step that records a write as done.
pub fn test_ext4_kill_at_every_write_keeps_the_mount() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    let mut pristine = KVec::<u8>::new();
    if device
        .inner
        .with_buffer_mut(|buf| pristine.extend_from_slice(buf))
        .is_err()
    {
        return fail!("out of memory");
    }
    for lands in [true, false] {
        let mut at = 1usize;
        loop {
            device
                .inner
                .with_buffer_mut(|buf| buf.copy_from_slice(pristine.as_slice()));
            PROBE_KILL_LANDS.store(lands, Ordering::Relaxed);
            KILL_AT.store(at, Ordering::Relaxed);
            if let Err(msg) = with_log(&device, killed_writer_body) {
                return fail!("killed at request {} (landed: {}): {}", at, lands, msg);
            }
            let reached = PROBE_KILL_IN.swap(0, Ordering::Relaxed) == 0;
            if let Err(msg) = with_log(&device, after_the_kill_body) {
                return fail!(
                    "crashed after a kill at request {} (landed: {}): {}",
                    at,
                    lands,
                    msg
                );
            }
            if !reached {
                break;
            }
            at += 1;
        }
        if at < 20 {
            return fail!("the workload made only {} requests", at);
        }
    }
    TestResult::Pass
}

/// Which request [`killed_writer_body`] arms, once its mount is up.
static KILL_AT: AtomicUsize = AtomicUsize::new(0);

/// `f`, and once more if a kill stopped it: whoever comes next asks again.
fn past_a_kill<R>(
    fs: &mut Ext4Fs<'_>,
    f: &dyn Fn(&mut Ext4Fs<'_>) -> Result<R, Ext4Error>,
) -> Result<R, Ext4Error> {
    let first = f(fs);
    match fs.note_result(first) {
        Err(Ext4Error::Interrupted) => f(fs),
        other => other,
    }
}

/// A kill is the only failure `result` may hold, and nobody asks again.
fn killed_or_done(fs: &mut Ext4Fs<'_>, result: Result<(), Ext4Error>) -> Result<(), &'static str> {
    match fs.note_result(result) {
        Ok(()) | Err(Ext4Error::Interrupted) => Ok(()),
        Err(_) => Err("a kill came back as another failure"),
    }
}

fn killed_writer_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    PROBE_KILL_IN.store(KILL_AT.load(Ordering::Relaxed), Ordering::Relaxed);

    let one = past_a_kill(fs, &|fs| fs.create_file(2, b"one.txt")).map_err(|_| "create one")?;
    past_a_kill(fs, &|fs| fs.write_file(one, 0, PAYLOAD)).map_err(|_| "write one")?;
    past_a_kill(fs, &|fs| fs.commit_log()).map_err(|_| "commit one")?;

    // The check point that empties the log, not asked for again, then an
    // operation that has to find a log it can append to.
    let synced = fs.sync();
    killed_or_done(fs, synced)?;
    let two = past_a_kill(fs, &|fs| fs.create_file(2, b"two.txt")).map_err(|_| "create two")?;
    past_a_kill(fs, &|fs| fs.write_file(two, 0, PAYLOAD)).map_err(|_| "write two")?;
    past_a_kill(fs, &|fs| fs.commit_log()).map_err(|_| "commit two")?;

    // The at-rest mark and the stamp that takes it back.
    past_a_kill(fs, &|fs| fs.sync()).map_err(|_| "sync")?;
    let rested = fs.mark_clean();
    killed_or_done(fs, rested)?;
    let three =
        past_a_kill(fs, &|fs| fs.create_file(2, b"three.txt")).map_err(|_| "create three")?;
    past_a_kill(fs, &|fs| fs.write_file(three, 0, PAYLOAD)).map_err(|_| "write three")?;
    past_a_kill(fs, &|fs| fs.commit_log()).map_err(|_| "commit three")?;

    if fs.corruption_seen() {
        return Err("a killed requester latched the mount as damaged");
    }
    Ok(())
}

fn after_the_kill_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    match fs.attach_journal() {
        Ok(Some(_)) => {}
        _ => return Err("the journal was not replayed"),
    }
    for path in [&b"/one.txt"[..], b"/two.txt", b"/three.txt"] {
        let ino = fs
            .resolve_path(path)
            .map_err(|_| "a durable file is gone")?;
        let mut buf = [0u8; 64];
        let n = fs.read_file(ino, 0, &mut buf).map_err(|_| "read")?;
        if &buf[..n] != PAYLOAD {
            return Err("a durable file holds the wrong bytes");
        }
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_kill_at_every_write_keeps_the_mount,
    suite = fs
);

pub fn test_ext4_rename_fails_when_the_target_lookup_does() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, unreadable_target_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn unreadable_target_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let dir = fs.create_directory(2, b"d").map_err(|_| "mkdir")?;
    let target = fs.create_file(dir, b"b").map_err(|_| "create target")?;
    let source = fs.create_file(2, b"a").map_err(|_| "create source")?;
    fs.sync().map_err(|_| "sync")?;
    let block = fs.block_of_for_test(dir, 0).map_err(|_| "map dir")?;
    fs.cache_drop_clean_for_test();

    PROBE_REFUSE_READ_AT.store(
        u64::from(block) * u64::from(fs.block_size()),
        Ordering::Relaxed,
    );
    let renamed = fs.rename_entry(2, b"a", dir, b"b");
    PROBE_REFUSE_READ_AT.store(u64::MAX, Ordering::Relaxed);
    if renamed.is_ok() {
        return Err("the rename went ahead without knowing whether the target existed");
    }

    if sole_holder(fs, dir, b"b")? != Some(target) {
        return Err("the target directory no longer holds exactly its own entry");
    }
    if fs.resolve_path(b"/a") != Ok(source) {
        return Err("the failed rename moved its source");
    }
    Ok(())
}

/// The inode `name` names in `dir`, or `None` unless exactly one record
/// carries it.
fn sole_holder(fs: &mut Ext4Fs<'_>, dir: u32, name: &[u8]) -> Result<Option<u32>, &'static str> {
    let mut names = 0;
    let mut holder = 0;
    fs.for_each_dir_entry(dir, |entry| {
        if entry.name == name {
            names += 1;
            holder = entry.inode.raw();
        }
        true
    })
    .map_err(|_| "walk")?;
    Ok((names == 1).then_some(holder))
}

pub fn test_ext4_create_and_link_fail_when_the_lookup_does() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, unreadable_name_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn unreadable_name_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let dir = fs.create_directory(2, b"d").map_err(|_| "mkdir")?;
    let taken = fs.create_file(dir, b"b").map_err(|_| "create")?;
    let other = fs.create_file(2, b"o").map_err(|_| "create other")?;
    fs.sync().map_err(|_| "sync")?;
    let block = fs.block_of_for_test(dir, 0).map_err(|_| "map dir")?;
    let home = u64::from(block) * u64::from(fs.block_size());

    fs.cache_drop_clean_for_test();
    PROBE_REFUSE_READ_AT.store(home, Ordering::Relaxed);
    let created = fs.create_file(dir, b"b");
    fs.cache_drop_clean_for_test();
    PROBE_REFUSE_READ_AT.store(home, Ordering::Relaxed);
    let linked = fs.link_entry(dir, b"b", other);
    PROBE_REFUSE_READ_AT.store(u64::MAX, Ordering::Relaxed);

    if created.is_ok() {
        return Err("a create went ahead without knowing whether the name was taken");
    }
    if linked.is_ok() {
        return Err("a link went ahead without knowing whether the name was taken");
    }
    if sole_holder(fs, dir, b"b")? != Some(taken) {
        return Err("the directory no longer holds exactly one record of the name");
    }
    Ok(())
}

/// Cached as file data, a new directory block goes home on an eviction rather
/// than into the log, and a rollback can no longer retract an edit to it.
pub fn test_ext4_new_directory_block_is_metadata() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    match with_log(&device, new_directory_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn new_directory_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let dir = fs.create_directory(2, b"fresh").map_err(|_| "mkdir")?;
    let block = fs.block_of_for_test(dir, 0).map_err(|_| "map dir")?;
    if fs.cached_kind_for_test(block) != Some(BlockKind::Metadata) {
        return Err("a new directory's first block is cached as file data");
    }
    fs.create_file(dir, b"inside")
        .map_err(|_| "create inside")?;
    if fs.cached_kind_for_test(block) != Some(BlockKind::Metadata) {
        return Err("an insert left the directory block cached as file data");
    }
    Ok(())
}

/// The journal is the volume's own: no name reaches it, so nothing in
/// userland can read the metadata copies it holds or write into it.
pub fn test_ext4_journal_inode_takes_no_name() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    match with_log(&device, guard_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn guard_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    if fs.link_entry(2, b"journal", JOURNAL_INO).is_ok() {
        return Err("a name was given to the journal inode");
    }
    if fs.resolve_path(b"/journal").is_ok() {
        return Err("the refused link left a name behind");
    }
    Ok(())
}

/// A writeback step writes at most its budget and a pass driven one write at a
/// time still finishes — which is what bounds the wait behind `sync(2)`.
pub fn test_ext4_writeback_step_respects_its_budget() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, budget_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn budget_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    for name in [&b"a.txt"[..], b"b.txt", b"c.txt", b"d.txt"] {
        let ino = fs.create_file(2, name).map_err(|_| "create")?;
        fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    }

    let mut pass = fs.begin_sync();
    let mut steps = 0usize;
    while !pass.is_done() {
        let before = PROBE_WRITES.load(Ordering::Relaxed);
        fs.sync_step(&mut pass, 1).map_err(|_| "step")?;
        if PROBE_WRITES.load(Ordering::Relaxed) - before > 1 {
            return Err("a step wrote more blocks than its budget");
        }
        steps += 1;
        if steps > 4096 {
            return Err("the pass never reached its end");
        }
    }
    if steps < 4 {
        return Err("the fixture produced too little to bound");
    }
    if fs.sync_pending() {
        return Err("the pass finished with work outstanding");
    }
    Ok(())
}

/// A pass writes what was dirty when it opened and nothing an operation
/// dirtied behind it. Without that, releasing the mount lock between steps
/// would publish metadata ahead of a later operation's data.
pub fn test_ext4_writeback_leaves_a_later_operation_alone() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    match with_log(&device, epoch_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn epoch_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"first.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    let pass = fs.begin_sync();
    drive(fs, pass)?;
    if fs.sync_pending() {
        return Err("an undisturbed pass left work behind");
    }

    // The same again, with an operation landing after the pass opened.
    let ino = fs.create_file(2, b"second.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    let pass = fs.begin_sync();
    let late = fs.create_file(2, b"third.txt").map_err(|_| "create")?;
    fs.write_file(late, 0, PAYLOAD).map_err(|_| "write")?;
    drive(fs, pass)?;
    if !fs.sync_pending() {
        return Err("the pass published an operation that started after it");
    }
    fs.sync().map_err(|_| "second sync")?;
    if fs.sync_pending() {
        return Err("the following pass did not take the late operation");
    }
    Ok(())
}

fn drive(fs: &mut Ext4Fs<'_>, mut pass: crate::ext4::SyncPass) -> Result<(), &'static str> {
    let mut steps = 0usize;
    while !pass.is_done() {
        fs.sync_step(&mut pass, 8).map_err(|_| "step")?;
        steps += 1;
        if steps > 4096 {
            return Err("the pass never reached its end");
        }
    }
    Ok(())
}

/// A block whose only current copy is a log record reaches its home location.
///
/// A cache miss served from the log that left the entry *clean* would give the
/// pass nothing to write: the check point would skip it (the cache saying the
/// home matched) and the reset drop the only copy, while every read answered
/// correctly until the mount went away.
pub fn test_ext4_journal_checkpoints_a_block_read_back_from_the_log() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, log_then_reread) {
        return fail!("{}", msg);
    }
    let Ok((sb, ..)) = Ext4Fs::mount_params(&device) else {
        return fail!("the image no longer parses");
    };
    if let Some(reason) = Ext4Fs::mount_read_only_reason(&sb, &device) {
        return fail!("the image should have been left clean, got {:?}", reason);
    }
    match with_log(&device, expect_survivor) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn log_then_reread(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"keep.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;

    // A failed operation drops every entry it touched, so the committed
    // contents of those blocks live only in the log.
    if fs.create_file(2, b"keep.txt").is_ok() {
        return Err("a duplicate create succeeded");
    }
    // ... and this read brings them back from it.
    let found = fs.resolve_path(b"/keep.txt").map_err(|_| "resolve")?;
    if found != ino {
        return Err("the re-read resolved to a different inode");
    }

    fs.sync().map_err(|_| "sync")?;
    if fs.sync_pending() {
        return Err("the sync left work behind");
    }
    fs.mark_clean().map_err(|_| "clean stamp")
}

fn expect_survivor(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let recovery = match fs.attach_journal() {
        Ok(Some(recovery)) => recovery,
        Ok(None) => return Err("no log on the remount"),
        Err(_) => return Err("attach failed on the remount"),
    };
    if recovery.replayed() {
        return Err("the log still held a transaction a clean unmount should have drained");
    }
    let ino = fs
        .resolve_path(b"/keep.txt")
        .map_err(|_| "the check point never reached the home locations")?;
    let mut buf = [0u8; 64];
    let read = fs.read_file(ino, 0, &mut buf).map_err(|_| "read back")?;
    if &buf[..read] != PAYLOAD {
        return Err("the survivor holds the wrong bytes");
    }
    Ok(())
}

/// A boot that dies with an empty journal leaves its volume stamped in use; the
/// next mount replays nothing and writes again, as Linux and `e2fsck` would.
pub fn test_ext4_journal_volume_down_in_use_with_an_empty_log_recovers() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, crash_with_an_empty_log) {
        return fail!("staging the crash: {}", msg);
    }
    let Ok((sb, ..)) = Ext4Fs::mount_params(&device) else {
        return fail!("the staged image no longer parses");
    };
    if Ext4Fs::mount_read_only_reason(&sb, &device) != Some(ReadOnlyReason::NeedsRecovery) {
        return fail!("the image should read as needing recovery");
    }
    match with_log(&device, expect_writable_after_nothing_to_replay) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn crash_with_an_empty_log(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"synced.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    fs.sync().map_err(|_| "sync")?;
    Ok(())
}

fn expect_writable_after_nothing_to_replay(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let recovery = match fs.attach_journal() {
        Ok(Some(recovery)) => recovery,
        Ok(None) => return Err("no journal on the remount"),
        Err(_) => return Err("attach failed on the remount"),
    };
    if recovery.replayed() {
        return Err("an emptied journal replayed a transaction");
    }
    fs.mark_dirty_on_disk().map_err(|_| "the in-use stamp")?;
    fs.resolve_path(b"/synced.txt")
        .map_err(|_| "the synced file is gone")?;
    fs.create_file(2, b"after.txt")
        .map(|_| ())
        .map_err(|_| "the recovered mount refused a write")
}

slopos_testing::stest!(
    name = test_ext4_journal_replays_an_unsynced_operation,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_journal_under_a_clear_flag_is_not_replayed,
    suite = fs
);
slopos_testing::stest!(name = test_ext4_freed_blocks_are_kept_as_runs, suite = fs);
slopos_testing::stest!(
    name = test_ext4_read_only_mount_needing_recovery_is_refused,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_journal_volume_down_in_use_with_an_empty_log_recovers,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_journal_retracts_a_failed_commit,
    suite = fs
);
slopos_testing::stest!(name = test_ext4_killed_read_is_not_damage, suite = fs);
slopos_testing::stest!(
    name = test_ext4_rename_fails_when_the_target_lookup_does,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_create_and_link_fail_when_the_lookup_does,
    suite = fs
);
slopos_testing::stest!(name = test_ext4_new_directory_block_is_metadata, suite = fs);
slopos_testing::stest!(
    name = test_ext4_journal_checkpoints_a_block_read_back_from_the_log,
    suite = fs
);
slopos_testing::stest!(name = test_ext4_journal_inode_takes_no_name, suite = fs);
slopos_testing::stest!(
    name = test_ext4_writeback_step_respects_its_budget,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_writeback_leaves_a_later_operation_alone,
    suite = fs
);

/// An `unlink` of a file something still holds open must publish nothing to a
/// home location before its transaction commits.
///
/// Ordering the orphan list by flushing the member's record *home*
/// mid-operation would publish uncommitted metadata that a rollback then drops
/// rather than repairs, leaving a live name pointing at `links_count == 0`.
///
/// Observed as the barrier count: a mid-operation home write barriers behind
/// itself, so it would issue two where the log path issues one.
pub fn test_ext4_journal_orphan_publishes_nothing_before_the_commit() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, orphan_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn orphan_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"orphan.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    fs.sync().map_err(|_| "sync")?;

    PROBE_FLUSHES.store(0, Ordering::Relaxed);
    let detached = fs
        .detach_entry(2, b"orphan.txt")
        .map_err(|_| "detach")?
        .ok_or("the last link did not orphan the inode")?;
    if detached != ino {
        return Err("a different inode was orphaned");
    }
    // Two barriers bracket the commit block and one follows the head naming the
    // member; a home write mid-operation would add a fourth.
    let barriers = PROBE_FLUSHES.load(Ordering::Relaxed);
    if barriers != 3 {
        return Err("the orphan path barriered other than three times, so it published home early");
    }
    // And the list is still usable: the deferred head write landed.
    fs.release_orphan(detached).map_err(|_| "release")?;
    if fs.resolve_path(b"/orphan.txt").is_ok() {
        return Err("the detached name is still resolvable");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_orphan_publishes_nothing_before_the_commit,
    suite = fs
);

/// Unthreading an orphan publishes the list head *before* the commit that
/// destroys the member's chain link.
///
/// The two directions need opposite orderings. A push wants the member's
/// `i_dtime` recoverable before the head names it, so it defers; a *removal*
/// shares a transaction with the free that overwrites that `i_dtime`, so a
/// deferred head would name an inode whose chain link is already gone and the
/// next mount's drain would discard every orphan behind it.
///
/// Observed as the offset of the first device write: the head is at byte 1024,
/// and a deferred one would put a log block first.
pub fn test_ext4_journal_orphan_removal_publishes_the_head_first() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, orphan_removal_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn orphan_removal_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"unthread.txt").map_err(|_| "create")?;
    fs.write_file(ino, 0, PAYLOAD).map_err(|_| "write")?;
    let detached = fs
        .detach_entry(2, b"unthread.txt")
        .map_err(|_| "detach")?
        .ok_or("the last link did not orphan the inode")?;
    fs.sync().map_err(|_| "sync")?;

    PROBE_FIRST.store(u64::MAX, Ordering::Relaxed);
    fs.release_orphan(detached).map_err(|_| "release")?;
    if PROBE_FIRST.load(Ordering::Relaxed) != 1024 {
        return Err("the removal logged before it published the head");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_orphan_removal_publishes_the_head_first,
    suite = fs
);

/// A superblock field as the medium holds it, not as a handle remembers it.
fn on_disk_u16(device: &dyn BlockDevice, field_offset: u64) -> u16 {
    let mut buf = [0u8; 2];
    if device.read_at(1024 + field_offset, &mut buf).is_err() {
        return u16::MAX;
    }
    u16::from_le_bytes(buf)
}

/// A volume stamped clean while mounted is stamped in use again before its next
/// mutation reaches the medium, and the re-stamp bills no mount.
pub fn test_ext4_clean_stamp_thaws_before_the_next_write() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    if let Err(msg) = with_log(&device, attach_then_clean) {
        return fail!("{}", msg);
    }
    if on_disk_u32(&device, off::FEATURE_INCOMPAT) & RECOVER != 0 {
        return fail!("the clean stamp left needs_recovery set");
    }
    let mounts = on_disk_u16(&device, 52);

    if let Err(msg) = with_log(&device, thaw_body) {
        return fail!("{}", msg);
    }
    if PROBE_FIRST.load(Ordering::Relaxed) != sbk::OFFSET {
        return fail!("the mutation wrote before it stamped the image in use");
    }
    if on_disk_u32(&device, off::FEATURE_INCOMPAT) & RECOVER == 0 {
        return fail!("a mutated image is still marked clean on the medium");
    }
    if on_disk_u16(&device, 52) != mounts {
        return fail!("the thaw billed a second mount");
    }
    TestResult::Pass
}

/// A superblock word as the medium holds it.
fn on_disk_u32(device: &dyn BlockDevice, field: usize) -> u32 {
    let mut buf = [0u8; 4];
    if device
        .read_at(sbk::OFFSET + field as u64, &mut buf)
        .is_err()
    {
        return u32::MAX;
    }
    u32::from_le_bytes(buf)
}

fn attach_then_clean(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    fs.mark_clean().map_err(|_| "clean")
}

fn thaw_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    // Measure from after the attach, which writes the journal superblock but
    // leaves the in-use stamp to the thaw.
    if !matches!(fs.attach_journal(), Ok(Some(_))) {
        return Err("attach");
    }
    PROBE_FIRST.store(u64::MAX, Ordering::Relaxed);
    fs.create_file(2, b"thaw.txt")
        .map(|_| ())
        .map_err(|_| "create")
}

slopos_testing::stest!(
    name = test_ext4_clean_stamp_thaws_before_the_next_write,
    suite = fs
);

/// Home block of synthetic log slot `i`. Slot 0 keeps a block to itself — a
/// payload must not land on the log's own superblock — and past the spare
/// range the list repeats, which no test here reads back through.
fn synth_slot_block(i: u32) -> u32 {
    let pool = HOME_FIRST - SPARE_BASE - 1;
    match i {
        0 => SPARE_BASE,
        _ => SPARE_BASE + 1 + (i - 1) % pool,
    }
}

/// A journal over spare blocks of an ext2 fixture, for tests that need more
/// slots than a fixture's journal has. Its superblock is written once, so a
/// later attach finds what an earlier one logged.
#[inline(never)]
fn synthetic_log(
    device: &dyn BlockDevice,
    count: u32,
) -> Result<(KBox<Journal>, JournalRecovery), &'static str> {
    synthetic_attach(device, count).map_err(|_| "attach")
}

/// [`synthetic_log`], answering why an attach refused. The log comes back
/// live, as a mount that stamped its volume in use leaves it.
#[inline(never)]
fn synthetic_attach(
    device: &dyn BlockDevice,
    count: u32,
) -> Result<(KBox<Journal>, JournalRecovery), AttachError> {
    let bs = image_block_size(device).map_err(|_| AttachError::BadSuperblock)?;
    let mut runs = JournalRuns::new();
    for i in 0..count {
        let block = synth_slot_block(i);
        match runs.as_mut_slice().last_mut() {
            Some(last) if last.1 + last.2 == block => last.2 += 1,
            _ => runs
                .push((i, block, 1))
                .map_err(|_| AttachError::Fs(Ext4Error::OutOfMemory))?,
        }
    }
    write_synthetic_superblock(device, bs, count).map_err(|_| AttachError::BadSuperblock)?;
    let volume = LogVolume {
        block_size: bs,
        extent: LogExtent {
            first_data_block: 1,
            blocks_count: IMAGE_BLOCKS,
        },
        csum: true,
        bit64: true,
        inode: JOURNAL_INO,
        needs_recovery: true,
    };
    let (mut log, recovery) = Journal::attach(&runs, volume, device)?;
    log.set_live(true, device)?;
    Ok((log, recovery))
}

/// An empty version-2 journal superblock in slot 0, unless one is there.
#[inline(never)]
fn write_synthetic_superblock(
    device: &dyn BlockDevice,
    bs: u32,
    count: u32,
) -> Result<(), &'static str> {
    use slopos_ext4_core::jbd2;
    let at = u64::from(synth_slot_block(0)) * u64::from(bs);
    let mut jsb = KVec::<u8>::zeroed(bs as usize).map_err(|_| "jsb")?;
    device
        .read_at(at, jsb.as_mut_slice())
        .map_err(|_| "read jsb")?;
    if jbd2::Superblock::parse(jsb.as_slice()).is_ok_and(|sb| sb.maxlen == count) {
        return Ok(());
    }
    jsb.as_mut_slice().fill(0);
    let raw = jsb.as_mut_slice();
    raw[0..4].copy_from_slice(&jbd2::MAGIC.to_be_bytes());
    raw[4..8].copy_from_slice(&jbd2::blocktype::SUPERBLOCK_V2.to_be_bytes());
    raw[jbd2::sb_off::BLOCK_SIZE..jbd2::sb_off::BLOCK_SIZE + 4].copy_from_slice(&bs.to_be_bytes());
    raw[jbd2::sb_off::MAXLEN..jbd2::sb_off::MAXLEN + 4].copy_from_slice(&count.to_be_bytes());
    raw[jbd2::sb_off::FIRST..jbd2::sb_off::FIRST + 4].copy_from_slice(&1u32.to_be_bytes());
    raw[jbd2::sb_off::SEQUENCE..jbd2::sb_off::SEQUENCE + 4].copy_from_slice(&1u32.to_be_bytes());
    device.write_at(at, jsb.as_slice()).map_err(|_| "write jsb")
}

/// Its own frame: `mount_params` hands back a whole superblock.
#[inline(never)]
fn image_block_size(device: &dyn BlockDevice) -> Result<u32, &'static str> {
    Ext4Fs::mount_params(device)
        .map(|(_, geom)| geom.block_size())
        .map_err(|_| "mount_params")
}

/// A block logged several times resolves to its newest record, and to nothing
/// once revoked.
pub fn test_ext4_journal_index_answers_the_newest_record() -> TestResult {
    let Some(device) = plain_image() else {
        return TestResult::Skipped;
    };
    match newest_record_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn newest_record_body(device: &dyn BlockDevice) -> Result<(), &'static str> {
    let (mut log, _) = synthetic_log(device, 64)?;
    let target = HOME_FIRST;
    let mut newest = 0u32;
    let mut oldest = 0u32;
    for round in 0..3 {
        newest = log
            .write_record(&[target], device, &mut |_| Some(PAYLOAD))
            .map_err(|_| "write_record")?;
        if round == 0 {
            oldest = newest;
        }
    }
    if newest == oldest {
        return Err("the fixture logged one block three times into one slot");
    }
    if log.resident_slot(target) != Some(newest) {
        return Err("the index did not answer the newest of a block's records");
    }
    log.note_revoke(target).map_err(|_| "note_revoke")?;
    if log.resident_slot(target).is_some() {
        return Err("a revoked block still resolves to a log record");
    }
    Ok(())
}

/// An aborted operation leaves the index as the committed log left it: no
/// mapping for what it logged, and the mapping its revoke cleared back in place.
pub fn test_ext4_journal_index_rewinds_with_an_aborted_operation() -> TestResult {
    let Some(device) = plain_image() else {
        return TestResult::Skipped;
    };
    match index_rewind_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn index_rewind_body(device: &dyn BlockDevice) -> Result<(), &'static str> {
    let (mut log, _) = synthetic_log(device, 64)?;
    let kept = HOME_FIRST;
    log.begin_op();
    // Logged twice, so the restore has to put two mappings back in the order
    // that leaves the newer one answering.
    let mut kept_slot = 0u32;
    for _ in 0..2 {
        kept_slot = log
            .write_record(&[kept], device, &mut |_| Some(PAYLOAD))
            .map_err(|_| "write_record")?;
    }
    log.commit_op(device).map_err(|_| "commit_op")?;
    log.seal(device).map_err(|_| "seal")?;

    let head = log.head();
    let aborted = [HOME_FIRST + 1, HOME_FIRST + 2, HOME_FIRST + 3];
    log.begin_op();
    // Revoked from inside the operation that aborts, so the rewind has to put
    // a committed mapping back as well as drop its own.
    log.note_revoke(kept).map_err(|_| "note_revoke")?;
    log.write_record(&aborted, device, &mut |_| Some(PAYLOAD))
        .map_err(|_| "write_record")?;
    log.abort_op();

    if log.head() != head {
        return Err("the rewind left the head past where the operation began");
    }
    for block in aborted {
        if log.resident_slot(block).is_some() {
            return Err("a block an aborted operation logged still resolves to a record");
        }
    }
    if log.resident_slot(kept) != Some(kept_slot) {
        return Err("the rewind did not restore the newest mapping the operation revoked");
    }
    Ok(())
}

/// A journal with more blocks than the kernel can index is used up to the
/// cap, not refused, and the front of it still replays.
pub fn test_ext4_journal_uses_the_front_of_an_oversized_log() -> TestResult {
    let Some(device) = plain_image() else {
        return TestResult::Skipped;
    };
    match oversized_log_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn oversized_log_body(device: &dyn BlockDevice) -> Result<(), &'static str> {
    let bs = image_block_size(device)?;
    let mut payload = KVec::<u8>::zeroed(bs as usize).map_err(|_| "payload")?;
    payload.as_mut_slice()[..PAYLOAD.len()].copy_from_slice(PAYLOAD);
    let target = HOME_FIRST;

    let (mut log, _) = synthetic_log(device, MAX_LOG_SLOTS + 8)?;
    if log.capacity() != MAX_LOG_SLOTS - 1 {
        return Err("a log past the cap was not truncated to it");
    }
    log.write_record(&[target], device, &mut |_| Some(payload.as_slice()))
        .map_err(|_| "write_record")?;
    log.commit_op(device).map_err(|_| "commit_op")?;
    log.write_pending(device)
        .map_err(|_| "write the ring out")?;
    // Dropped without a check point, so the next attach has to find the
    // transaction and apply it — and dropped first, because two capped logs'
    // slot arrays at once are not what this measures.
    drop(log);

    let (log, recovery) = synthetic_log(device, MAX_LOG_SLOTS + 8)?;
    if recovery.transactions != 1 || recovery.blocks != 1 {
        return Err("the capped log did not replay its committed transaction");
    }
    if log.capacity() != MAX_LOG_SLOTS - 1 {
        return Err("the replaying attach disagreed with the cap");
    }
    drop(log);
    payload.as_mut_slice().fill(0);
    device
        .read_at(target as u64 * bs as u64, payload.as_mut_slice())
        .map_err(|_| "read")?;
    if &payload.as_slice()[..PAYLOAD.len()] != PAYLOAD {
        return Err("the replay did not reach the home location");
    }
    Ok(())
}

/// Blocks one transaction logs, as a batched write's metadata does: more than
/// 256, which a headroom that did not scale with the log would refuse.
const BIG_TXN_BLOCKS: u32 = 400;

/// The room the log promises an operation scales with the log, so a
/// transaction of [`BIG_TXN_BLOCKS`] commits instead of failing
/// `BlockCache::commit_op`'s slot check with `NoSpace`.
pub fn test_ext4_journal_headroom_admits_a_large_transaction() -> TestResult {
    let Some(device) = plain_image() else {
        return TestResult::Skipped;
    };
    match large_transaction_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn large_transaction_body(device: &dyn BlockDevice) -> Result<(), &'static str> {
    let (mut log, _) = synthetic_log(device, 2048)?;
    let per_record = log.max_entries() as u32;
    let want = BIG_TXN_BLOCKS + BIG_TXN_BLOCKS.div_ceil(per_record) + 1;
    if want <= 256 {
        return Err("the fixture's transaction is no bigger than 256 blocks");
    }
    // Whenever the log claims headroom it must hold a whole transaction:
    // `Ext4Fs::transaction` admits an operation on exactly that claim.
    while log.has_headroom() {
        if log.free_slots() < want {
            return Err("the log claimed headroom for a transaction it has no room for");
        }
        log.spill(HOME_FIRST, PAYLOAD, device)
            .map_err(|_| "spill")?;
    }

    log.write_pending(device)
        .map_err(|_| "write the ring out")?;
    log.reset(device).map_err(|_| "reset")?;
    let mut targets = KVec::<u32>::with_capacity(per_record as usize).map_err(|_| "targets")?;
    let mut done = 0u32;
    while done < BIG_TXN_BLOCKS {
        let take = (BIG_TXN_BLOCKS - done).min(per_record);
        targets.clear();
        for k in 0..take {
            targets.push(1 + done + k).map_err(|_| "targets")?;
        }
        log.write_record(targets.as_slice(), device, &mut |_| Some(PAYLOAD))
            .map_err(|_| "a transaction the log promised room for was refused")?;
        done += take;
    }
    log.commit_op(device)
        .map_err(|_| "a transaction the log promised room for was refused")?;
    log.seal(device)
        .map_err(|_| "the commit record of a transaction the log promised room for was refused")?;
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_index_answers_the_newest_record,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_journal_index_rewinds_with_an_aborted_operation,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_journal_uses_the_front_of_an_oversized_log,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_journal_headroom_admits_a_large_transaction,
    suite = fs
);

/// Blocks the extent test writes in one call: past the cache's flush-run
/// bound, so a coalesced phase is still several requests.
const EXTENT_BLOCKS: u32 = 64;

/// Journal blocks an extent write's commit may carry ahead of its barrier: a
/// descriptor and the metadata blocks the write dirties, with room to spare.
const RECORD_ALLOWANCE: usize = 16;

/// Byte *i* of the extent, so a misplaced segment mismatches rather than
/// reading as the zeros a sparse read would also give.
fn extent_byte(i: usize) -> u8 {
    (i % 251) as u8
}

static EXT_WRITES: AtomicUsize = AtomicUsize::new(0);
static EXT_BYTES: AtomicUsize = AtomicUsize::new(0);
static EXT_BARRIERS: AtomicUsize = AtomicUsize::new(0);
/// Requests and bytes taken *before* the first barrier: the ordered-writeback
/// data and the journal blocks the commit block waits behind.
static EXT_PRE_WRITES: AtomicUsize = AtomicUsize::new(0);
static EXT_PRE_BYTES: AtomicUsize = AtomicUsize::new(0);
/// The measurement, lifted out of a body whose only error channel is a
/// `&'static str` the assertion needs numbers alongside.
static EXT_SEEN_WRITES: AtomicUsize = AtomicUsize::new(0);
static EXT_SEEN_BYTES: AtomicUsize = AtomicUsize::new(0);
static EXT_SEEN_BARRIERS: AtomicUsize = AtomicUsize::new(0);
static EXT_SEEN_BLOCK_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Records the *length* of every write request, so a gathered write counts
/// once and carries its whole run: requests measured apart from bytes.
struct ExtentDevice {
    inner: MemoryBlockDevice,
}

impl ExtentDevice {
    fn new(inner: MemoryBlockDevice) -> Self {
        Self::rearm();
        Self { inner }
    }

    fn rearm() {
        EXT_WRITES.store(0, Ordering::Relaxed);
        EXT_BYTES.store(0, Ordering::Relaxed);
        EXT_BARRIERS.store(0, Ordering::Relaxed);
        EXT_PRE_WRITES.store(0, Ordering::Relaxed);
        EXT_PRE_BYTES.store(0, Ordering::Relaxed);
    }

    fn note(len: usize) {
        EXT_WRITES.fetch_add(1, Ordering::Relaxed);
        EXT_BYTES.fetch_add(len, Ordering::Relaxed);
        if EXT_BARRIERS.load(Ordering::Relaxed) == 0 {
            EXT_PRE_WRITES.fetch_add(1, Ordering::Relaxed);
            EXT_PRE_BYTES.fetch_add(len, Ordering::Relaxed);
        }
    }
}

impl BlockDevice for ExtentDevice {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
        self.inner.read_at(offset, buffer)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<(), BlockDeviceError> {
        Self::note(buffer.len());
        self.inner.write_at(offset, buffer)
    }

    fn write_vectored(&self, offset: u64, segs: &[&[u8]]) -> Result<(), BlockDeviceError> {
        Self::note(segs.iter().map(|seg| seg.len()).sum());
        self.inner.write_vectored(offset, segs)
    }

    fn capacity(&self) -> u64 {
        self.inner.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }

    fn flush(&self) -> Result<(), BlockDeviceError> {
        EXT_BARRIERS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// A multi-block extent costs requests in proportion to the bytes it moves,
/// not the blocks it touches, and the ordered-writeback phases stay separate
/// while it does. One `write_at` per block would make a 64-block extent 64
/// round trips against a device that takes a run.
pub fn test_ext4_journal_write_extent_coalesces_its_requests() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ExtentDevice::new(image);
    if let Err(msg) = with_log(&device, extent_body) {
        return fail!("{}", msg);
    }
    // A fresh mount, so the bytes come off the medium rather than the cache
    // that wrote them: only here is a misplaced segment visible.
    if let Err(msg) = with_log(&device, extent_verify) {
        return fail!("{}", msg);
    }

    let bs = EXT_SEEN_BLOCK_SIZE.load(Ordering::Relaxed).max(1);
    let requests = EXT_SEEN_WRITES.load(Ordering::Relaxed);
    let bytes = EXT_SEEN_BYTES.load(Ordering::Relaxed);
    let blocks = bytes / bs;
    let extent = bs * EXTENT_BLOCKS as usize;

    if EXT_SEEN_BARRIERS.load(Ordering::Relaxed) == 0 {
        return fail!("an ordered write's commit waited behind no barrier");
    }
    // `data=ordered`: the extent precedes the commit's barrier, beside at most
    // the journal blocks that describe the file.
    let records = RECORD_ALLOWANCE * bs;
    if bytes < extent || bytes > extent + records {
        return fail!(
            "{} bytes went out before the barrier, not the extent's {} and its records",
            bytes,
            extent
        );
    }
    if requests * 8 > blocks {
        return fail!(
            "the extent went home in {} requests for {} blocks; a coalesced phase needs far fewer",
            requests,
            blocks
        );
    }
    TestResult::Pass
}

fn extent_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let bs = fs.block_size() as usize;
    let len = bs * EXTENT_BLOCKS as usize;
    let mut buffer = KVec::<u8>::zeroed(len).map_err(|_| "buffer")?;
    for (i, byte) in buffer.as_mut_slice().iter_mut().enumerate() {
        *byte = extent_byte(i);
    }
    // The write defers its data to the next sync, so the sync is where the
    // ordered phases are counted.
    let ino = fs.create_file(2, b"extent.bin").map_err(|_| "create")?;
    let written = fs
        .write_file(ino, 0, buffer.as_slice())
        .map_err(|_| "write")?;
    if written != len {
        return Err("the extent write was short");
    }
    ExtentDevice::rearm();
    fs.sync().map_err(|_| "sync")?;
    EXT_SEEN_WRITES.store(EXT_PRE_WRITES.load(Ordering::Relaxed), Ordering::Relaxed);
    EXT_SEEN_BYTES.store(EXT_PRE_BYTES.load(Ordering::Relaxed), Ordering::Relaxed);
    EXT_SEEN_BARRIERS.store(EXT_BARRIERS.load(Ordering::Relaxed), Ordering::Relaxed);
    EXT_SEEN_BLOCK_SIZE.store(bs, Ordering::Relaxed);
    fs.mark_clean().map_err(|_| "clean")
}

fn extent_verify(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs.resolve_path(b"/extent.bin").map_err(|_| "resolve")?;
    let bs = fs.block_size() as usize;
    let len = bs * EXTENT_BLOCKS as usize;
    let mut buffer = KVec::<u8>::zeroed(len).map_err(|_| "buffer")?;
    if fs
        .read_file(ino, 0, buffer.as_mut_slice())
        .map_err(|_| "read")?
        != len
    {
        return Err("the extent read back short");
    }
    for (i, byte) in buffer.as_slice().iter().enumerate() {
        if *byte != extent_byte(i) {
            return Err("a gathered write put a block at the wrong device offset");
        }
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_write_extent_coalesces_its_requests,
    suite = fs
);

/// A small write overwritten by a large one: a cache miss and a check point
/// must both answer the newer bytes.
///
/// A log that kept its mapping of the older copy would have a miss read it
/// back and the check point write it home: every member of an archive whose
/// header's small write was logged would begin with those zeros.
pub fn test_ext4_journal_home_write_outranks_an_older_logged_copy() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, relog_then_reread) {
        return fail!("{}", msg);
    }
    match with_log(&device, relog_verify) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("after the check point: {}", msg),
    }
}

/// The same two writes, committed and never check-pointed: the replay must not
/// put the logged copy back over the home write that superseded it.
pub fn test_ext4_journal_replay_keeps_a_home_write_over_an_older_logged_copy() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, relog_unsynced) {
        return fail!("{}", msg);
    }
    match with_log(&device, relog_replay) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("after the replay: {}", msg),
    }
}

const RELOG_SMALL: &[u8] = b"a small write the large one overwrites";

fn relog_writes(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs.create_file(2, b"relog.bin").map_err(|_| "create")?;
    fs.write_file(ino, 0, RELOG_SMALL)
        .map_err(|_| "small write")?;
    let len = fs.block_size() as usize * EXTENT_BLOCKS as usize;
    let mut buffer = KVec::<u8>::zeroed(len).map_err(|_| "buffer")?;
    for (i, byte) in buffer.as_mut_slice().iter_mut().enumerate() {
        *byte = extent_byte(i);
    }
    if fs
        .write_file(ino, 0, buffer.as_slice())
        .map_err(|_| "large write")?
        != len
    {
        return Err("the large write was short");
    }
    Ok(())
}

fn relog_matches(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs.resolve_path(b"/relog.bin").map_err(|_| "resolve")?;
    let len = fs.block_size() as usize * EXTENT_BLOCKS as usize;
    let mut buffer = KVec::<u8>::zeroed(len).map_err(|_| "buffer")?;
    if fs
        .read_file(ino, 0, buffer.as_mut_slice())
        .map_err(|_| "read")?
        != len
    {
        return Err("the file read back short");
    }
    for (i, byte) in buffer.as_slice().iter().enumerate() {
        if *byte != extent_byte(i) {
            return Err("the file reads back the logged copy, not the home write");
        }
    }
    Ok(())
}

fn relog_then_reread(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    relog_writes(fs)?;
    fs.cache_drop_clean_for_test();
    relog_matches(fs)?;
    fs.cache_drop_clean_for_test();
    fs.sync().map_err(|_| "sync")?;
    fs.mark_clean().map_err(|_| "clean")
}

fn relog_verify(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    relog_matches(fs)
}

fn relog_unsynced(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    relog_writes(fs)?;
    // Committed to the medium, never check pointed.
    fs.commit_log().map_err(|_| "commit")
}

fn relog_replay(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    match fs.attach_journal() {
        Ok(Some(recovery)) if recovery.replayed() => relog_matches(fs),
        Ok(_) => Err("the log held committed transactions and replayed none"),
        Err(_) => Err("attach failed on the remount"),
    }
}

slopos_testing::stest!(
    name = test_ext4_journal_home_write_outranks_an_older_logged_copy,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_journal_replay_keeps_a_home_write_over_an_older_logged_copy,
    suite = fs
);

/// Answers one block differently on every read after the first: replay's scan
/// and its later passes each read the block, and must not trust them to agree.
struct TamperDevice {
    inner: MemoryBlockDevice,
    /// Offset whose block is altered, or `u64::MAX` for none.
    target: AtomicU64,
    reads: AtomicUsize,
}

/// The byte a tampered read flips: inside the first tag of a descriptor.
const TAMPER_BYTE: usize = 13;

impl TamperDevice {
    fn new(inner: MemoryBlockDevice) -> Self {
        Self {
            inner,
            target: AtomicU64::new(u64::MAX),
            reads: AtomicUsize::new(0),
        }
    }

    fn arm(&self, offset: u64) {
        self.reads.store(0, Ordering::Relaxed);
        self.target.store(offset, Ordering::Relaxed);
    }

    fn disarm(&self) {
        self.target.store(u64::MAX, Ordering::Relaxed);
    }
}

impl BlockDevice for TamperDevice {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
        self.inner.read_at(offset, buffer)?;
        if offset == self.target.load(Ordering::Relaxed)
            && buffer.len() > TAMPER_BYTE
            && self.reads.fetch_add(1, Ordering::Relaxed) > 0
        {
            buffer[TAMPER_BYTE] ^= 0x40;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<(), BlockDeviceError> {
        self.inner.write_at(offset, buffer)
    }

    fn write_vectored(&self, offset: u64, segs: &[&[u8]]) -> Result<(), BlockDeviceError> {
        self.inner.write_vectored(offset, segs)
    }

    fn capacity(&self) -> u64 {
        self.inner.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }
}

/// Home blocks the fixture's two transactions target: past every slot the
/// synthetic log takes, so a replay's own writes never land on the log.
const TAMPER_WIDE_HOME: u32 = HOME_FIRST;
const TAMPER_TAIL_HOME: u32 = HOME_FIRST + 1;
const TAMPER_SLOTS: u32 = 300;
const FIRST_DESCRIPTOR_SLOT: u32 = 1;

/// A descriptor that reads differently after the scan checked it is refused
/// before anything is written home.
pub fn test_ext4_journal_block_that_reads_differently_is_refused() -> TestResult {
    let Some(image) = plain_image() else {
        return TestResult::Skipped;
    };
    let device = TamperDevice::new(image);
    match tamper_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn tamper_body(device: &TamperDevice) -> Result<(), &'static str> {
    let bs = image_block_size(device)?;
    let honest = tamper_replay(device, bs, false)?;
    if honest != Some(2) {
        return Err("the fixture's two committed transactions did not both replay");
    }
    if tamper_replay(device, bs, true)? != None {
        return Err("a descriptor that changed between reads was replayed");
    }
    Ok(())
}

/// Lay the two-transaction log down and replay it from a fresh attach,
/// answering how many transactions it applied, or `None` if it refused.
#[inline(never)]
fn tamper_replay(
    device: &TamperDevice,
    bs: u32,
    tamper: bool,
) -> Result<Option<u32>, &'static str> {
    let mut payload = KVec::<u8>::zeroed(bs as usize).map_err(|_| "payload")?;
    payload.as_mut_slice()[..PAYLOAD.len()].copy_from_slice(PAYLOAD);
    for home in [TAMPER_WIDE_HOME, TAMPER_TAIL_HOME] {
        let zeros = KVec::<u8>::zeroed(bs as usize).map_err(|_| "zeros")?;
        device
            .write_at(u64::from(home) * u64::from(bs), zeros.as_slice())
            .map_err(|_| "clear home")?;
    }
    device.disarm();
    tamper_fill(device, payload.as_slice())?;
    if tamper {
        device.arm(u64::from(synth_slot_block(FIRST_DESCRIPTOR_SLOT)) * u64::from(bs));
    }
    let attached = synthetic_attach(device, TAMPER_SLOTS);
    device.disarm();
    let applied = match attached {
        Ok((log, recovery)) => {
            drop(log);
            Some(recovery.transactions)
        }
        Err(AttachError::Corrupt) => None,
        Err(_) => return Err("the attach failed for a reason other than the tamper"),
    };
    let tail = home_byte(device, TAMPER_TAIL_HOME, bs)?;
    match applied {
        Some(_) if tail != PAYLOAD[0] => Err("the tail transaction never reached its home"),
        None if tail != 0 || home_byte(device, TAMPER_WIDE_HOME, bs)? != 0 => {
            Err("a refused replay wrote home first")
        }
        _ => Ok(applied),
    }
}

/// Write a full-width descriptor's transaction and a one-block one, each
/// committed, and drop the log without writing anything home.
#[inline(never)]
fn tamper_fill(device: &TamperDevice, payload: &[u8]) -> Result<(), &'static str> {
    let (mut log, _) = synthetic_log(device, TAMPER_SLOTS)?;
    let wide = log.max_entries();
    let mut targets = KVec::<u32>::zeroed(wide).map_err(|_| "targets")?;
    targets.as_mut_slice().fill(TAMPER_WIDE_HOME);
    log.begin_op();
    log.write_record(targets.as_slice(), device, &mut |_| Some(payload))
        .map_err(|_| "write_record")?;
    log.commit_op(device).map_err(|_| "commit_op")?;
    log.seal(device).map_err(|_| "seal")?;
    log.begin_op();
    log.write_record(&[TAMPER_TAIL_HOME], device, &mut |_| Some(payload))
        .map_err(|_| "write_record")?;
    log.commit_op(device).map_err(|_| "commit_op")?;
    log.seal(device).map_err(|_| "seal")?;
    log.write_pending(device)
        .map_err(|_| "write the ring out")?;
    drop(log);
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_block_that_reads_differently_is_refused,
    suite = fs
);

/// Clearing a list the drain could not read would leak its orphans until
/// `e2fsck`.
pub fn test_ext4_orphan_drain_keeps_a_list_it_could_not_read() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match with_log(&device, unreadable_orphan_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn unreadable_orphan_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"o").map_err(|_| "create")?;
    fs.write_file(ino, 0, b"x").map_err(|_| "write")?;
    if fs.detach_entry(2, b"o").map_err(|_| "detach")?.is_none() {
        return Err("detaching a fresh file left no orphan");
    }
    fs.sync().map_err(|_| "sync")?;
    fs.cache_drop_clean_for_test();

    PROBE_INTERRUPTS.store(true, Ordering::Relaxed);
    let drained = fs.drain_orphans();
    PROBE_INTERRUPTS.store(false, Ordering::Relaxed);
    if drained.is_ok() {
        return Err("a drain that could not read its head succeeded");
    }
    if fs.orphan_head() != ino {
        return Err("a drain that could not read its head dropped the list");
    }
    match fs.drain_orphans() {
        Ok(1) => Ok(()),
        _ => Err("the list did not drain once it could be read"),
    }
}

slopos_testing::stest!(
    name = test_ext4_orphan_drain_keeps_a_list_it_could_not_read,
    suite = fs
);

/// Two writeback passes interleave, as a transaction's own last-resort check
/// point and the mount's pass can: the one opened first must not check point a
/// logged copy of a block the later one has already put home a newer copy of,
/// then emptied the log behind.
pub fn test_ext4_lagging_pass_never_puts_an_older_copy_home() -> TestResult {
    let Some(image) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&image, interleave_two_passes) {
        return fail!("{}", msg);
    }
    match with_log(&image, unlinked_name_stays_gone) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

const RESURRECTED: &[u8] = b"resurrected";

fn interleave_two_passes(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let dir = fs.create_directory(2, b"d").map_err(|_| "mkdir")?;
    fs.sync().map_err(|_| "sync")?;
    fs.create_file(dir, RESURRECTED).map_err(|_| "create")?;
    let block = fs.block_of_for_test(dir, 0).map_err(|_| "map dir")?;

    let mut early = fs.begin_sync();
    while !early.checkpointing_for_test() {
        fs.sync_step(&mut early, usize::MAX)
            .map_err(|_| "early pass")?;
    }
    let opened = fs.journal_head();
    fs.unlink_entry(dir, RESURRECTED).map_err(|_| "unlink")?;
    let unlinked = fs.journal_head();
    fs.create_file(2, b"later").map_err(|_| "create later")?;
    if !(opened < unlinked && unlinked < fs.journal_head()) {
        return Err("the log was emptied under the early pass");
    }
    let newest = fs
        .journal_newest_slot_for_test(block)
        .ok_or("the directory block is not in the log")?;

    let mut late = fs.begin_sync();
    while !late.checkpointing_for_test() {
        fs.sync_step(&mut late, usize::MAX)
            .map_err(|_| "late pass")?;
    }
    fs.cache_drop_clean_for_test();
    while late.cursor_for_test() <= newest {
        if late.is_done() {
            return Err("the late pass finished before the early one could run");
        }
        fs.sync_step(&mut late, 1).map_err(|_| "late step")?;
    }
    while !early.is_done() {
        fs.sync_step(&mut early, usize::MAX)
            .map_err(|_| "early finish")?;
    }
    while !late.is_done() {
        fs.sync_step(&mut late, usize::MAX)
            .map_err(|_| "late finish")?;
    }
    if fs.journal_head() != 1 {
        return Err("the late pass did not empty the log");
    }
    Ok(())
}

fn unlinked_name_stays_gone(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    if fs.resolve_path(b"/d").is_err() || fs.resolve_path(b"/later").is_err() {
        return Err("the passes lost a name that was never removed");
    }
    match fs.resolve_path(b"/d/resurrected") {
        Err(Ext4Error::PathNotFound) => Ok(()),
        Ok(_) => Err("an unlinked name came back on the medium"),
        Err(_) => Err("the directory could not be read back"),
    }
}

slopos_testing::stest!(
    name = test_ext4_lagging_pass_never_puts_an_older_copy_home,
    suite = fs
);

/// Operations on one file's inode, all inside one compound.
const COMPOUND_OPS: u16 = 16;

fn compound_mode(k: u16) -> u16 {
    0o400 | (k & 0o77)
}

/// Slots the log has taken since `start`, refusing a log emptied in between:
/// a check point there would measure nothing.
fn slots_since(fs: &Ext4Fs<'_>, start: u32) -> Result<u32, &'static str> {
    fs.journal_head()
        .checked_sub(start)
        .ok_or("the log was emptied under the measurement")
}

/// Operations that change the same blocks inside one compound cost the log a
/// slot per distinct block, not one per block per operation: every one after
/// the first rewrites the images the first appended. The compound's one
/// commit covers the images as they finally stand, so a replay applies the
/// last operation.
pub fn test_ext4_journal_compound_logs_each_block_once() -> TestResult {
    let Some(device) = journal_image() else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_log(&device, compound_body) {
        return fail!("staging: {}", msg);
    }
    match with_log(&device, compound_replay) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

fn compound_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    attach(fs)?;
    let ino = fs.create_file(2, b"modes.txt").map_err(|_| "create")?;
    // Out to the medium, so the compound below starts in an empty ring.
    fs.commit_log().map_err(|_| "commit")?;
    let start = fs.journal_head();
    fs.set_mode(ino, compound_mode(0)).map_err(|_| "set_mode")?;
    let one = slots_since(fs, start)?;
    if one == 0 {
        return Err("the first operation logged nothing");
    }
    for k in 1..COMPOUND_OPS {
        fs.set_mode(ino, compound_mode(k)).map_err(|_| "set_mode")?;
    }
    if slots_since(fs, start)? != one {
        return Err("operations on blocks already in the compound appended records");
    }
    fs.commit_log().map_err(|_| "commit")?;
    if slots_since(fs, start)? != one + 1 {
        return Err("the compound took other than one commit record");
    }
    Ok(())
}

fn compound_replay(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let recovery = match fs.attach_journal() {
        Ok(Some(recovery)) => recovery,
        Ok(None) => return Err("no log on the remount"),
        Err(_) => return Err("attach failed on the remount"),
    };
    if recovery.transactions != 2 {
        return Err("the replay did not find the create and the compound");
    }
    let ino = fs
        .resolve_path(b"/modes.txt")
        .map_err(|_| "the replay did not restore the name")?;
    let mode = fs.read_inode(ino).map_err(|_| "read inode")?.mode;
    if mode & 0o7777 != compound_mode(COMPOUND_OPS - 1) {
        return Err("the replay applied an image older than the compound's last");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_compound_logs_each_block_once,
    suite = fs
);

/// Home blocks the cache-level compound fixtures change: past every slot the
/// synthetic log takes.
const COMPOUND_A: u32 = HOME_FIRST;
const COMPOUND_B: u32 = HOME_FIRST + 1;
const COMPOUND_C: u32 = HOME_FIRST + 2;
const COMPOUND_LOG_SLOTS: u32 = 64;

/// A cache over a synthetic log on `device`. Boxed, both of them: a cache
/// alone is most of a 2 KiB frame.
#[inline(never)]
fn compound_cache(device: &dyn BlockDevice, bs: u32) -> Result<KBox<BlockCache>, &'static str> {
    let (log, _) = synthetic_log(device, COMPOUND_LOG_SLOTS)?;
    let mut cache = BlockCache::new_boxed(bs, CACHE_ENTRIES_MIN).map_err(|_| "cache")?;
    cache.install_journal(log).map_err(|_| "install")?;
    Ok(cache)
}

/// One operation: every byte of every block in `blocks` becomes `value`,
/// and the operation commits — or rolls back, as a failed one does.
fn fill_op(
    cache: &mut BlockCache,
    device: &dyn BlockDevice,
    blocks: &[u32],
    value: u8,
) -> Result<(), &'static str> {
    cache.begin_op();
    for &block in blocks {
        let filled = match cache.get(BlockNum(block), device) {
            Ok(mut cached) => {
                cached.data_mut().fill(value);
                true
            }
            Err(_) => false,
        };
        if !filled {
            cache.rollback_op();
            return Err("get");
        }
    }
    if cache.commit_op(device).is_err() {
        cache.rollback_op();
        return Err("commit");
    }
    Ok(())
}

/// The first byte of `block`'s home location.
fn home_byte(device: &dyn BlockDevice, block: u32, bs: u32) -> Result<u8, &'static str> {
    let mut buf = KVec::<u8>::zeroed(bs as usize).map_err(|_| "buffer")?;
    device
        .read_at(u64::from(block) * u64::from(bs), buf.as_mut_slice())
        .map_err(|_| "read home")?;
    Ok(buf.as_slice()[0])
}

/// Replay what `device`'s synthetic log holds and answer how many
/// transactions it applied.
fn replay_synthetic(device: &dyn BlockDevice) -> Result<u32, &'static str> {
    let (log, recovery) = synthetic_log(device, COMPOUND_LOG_SLOTS)?;
    drop(log);
    Ok(recovery.transactions)
}

/// A copy whose first word is the journal magic, which the log must escape.
const MAGIC_PAYLOAD: &[u8] = &[0xC0, 0x3B, 0x39, 0x98, b'e', b's', b'c'];

/// A record spilled before its operation commits goes out escaped, checksummed
/// and under a sealed descriptor, so the transaction that commits it replays.
pub fn test_ext4_journal_spilled_record_is_settled_on_its_way_out() -> TestResult {
    let Some(image) = plain_image() else {
        return TestResult::Skipped;
    };
    match spilled_body(&image) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn spilled_body(device: &dyn BlockDevice) -> Result<(), &'static str> {
    let bs = image_block_size(device)?;
    let (mut log, _) = synthetic_log(device, COMPOUND_LOG_SLOTS)?;
    log.begin_op();
    log.spill(HOME_FIRST, MAGIC_PAYLOAD, device)
        .map_err(|_| "spill")?;
    log.write_pending(device)
        .map_err(|_| "the write-out inside the operation")?;
    log.commit_op(device).map_err(|_| "commit")?;
    log.write_pending(device)
        .map_err(|_| "the write-out of the commit")?;
    device.flush().map_err(|_| "flush")?;
    drop(log);
    if replay_synthetic(device)? != 1 {
        return Err("the transaction holding the spilled record did not replay");
    }
    if home_byte(device, HOME_FIRST, bs)? != MAGIC_PAYLOAD[0] {
        return Err("the escaped copy came home without its magic");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_spilled_record_is_settled_on_its_way_out,
    suite = fs
);

/// A torn ring write applies none of the compound: cut short, the replay keeps
/// the commit before it; missing a block, it is refused before anything lands.
pub fn test_ext4_journal_torn_compound_replays_none_of_it() -> TestResult {
    for lost_block in [false, true] {
        let Some(image) = plain_image() else {
            return TestResult::Skipped;
        };
        let device = ProbeDevice::new(image);
        if let Err(msg) = torn_compound(&device, lost_block) {
            let tear = if lost_block {
                "a lost block"
            } else {
                "a cut-short write"
            };
            return fail!("{}: {}", tear, msg);
        }
    }
    TestResult::Pass
}

#[inline(never)]
fn torn_compound(device: &ProbeDevice, lost_block: bool) -> Result<(), &'static str> {
    let bs = image_block_size(device)?;
    let b_before = home_byte(device, COMPOUND_B, bs)?;
    let mut cache = compound_cache(device, bs)?;
    fill_op(&mut cache, device, &[COMPOUND_A], 1)?;
    cache.sync_log(device).map_err(|_| "the durable baseline")?;
    let start = cache.journal_head();
    for value in 2..5u8 {
        fill_op(&mut cache, device, &[COMPOUND_A, COMPOUND_B], value)?;
    }
    // A header and two payloads, whatever the number of operations.
    if cache.journal_head() != start + 3 {
        return Err("the compound took a slot per block per operation");
    }
    if lost_block {
        // The ring's second block is A's image, which every operation after
        // the first rewrote.
        PROBE_DROP_IN.store(2, Ordering::Relaxed);
        let written = cache.sync_log(device);
        PROBE_DROP_IN.store(0, Ordering::Relaxed);
        written.map_err(|_| "the ring write")?;
    } else {
        // All but B's image, and no commit record.
        let cut = cache.journal_head() - 1;
        cache
            .write_log_until(device, cut, usize::MAX)
            .map_err(|_| "the partial ring write")?;
    }
    // The crash: nothing else of this mount reaches the medium.
    drop(cache);

    let a_now = home_byte(device, COMPOUND_A, bs)?;
    match synthetic_attach(device, COMPOUND_LOG_SLOTS) {
        Ok((_, recovery)) if !lost_block && recovery.transactions == 1 => {}
        Ok(_) if lost_block => return Err("a commit over a lost block was replayed"),
        Ok(_) => return Err("the replay kept other than the one durable commit"),
        Err(AttachError::Corrupt) if lost_block => {
            if home_byte(device, COMPOUND_A, bs)? != a_now {
                return Err("a refused replay wrote home first");
            }
            return Ok(());
        }
        Err(_) => return Err("the attach failed"),
    }
    if home_byte(device, COMPOUND_A, bs)? != 1 || home_byte(device, COMPOUND_B, bs)? != b_before {
        return Err("the replay applied part of a torn compound");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_torn_compound_replays_none_of_it,
    suite = fs
);

/// Ring slots for the abort fixture: the first operation's three and the
/// second's rewrites fit, a third that appends another block does not.
const ABORT_RING: usize = 9;

/// An operation that aborts inside a compound — its commit found the ring
/// full and the write-out failed — leaves the images the compound's earlier
/// operations put in the ring as they were: a re-read answers the last
/// committed contents, and so does a replay.
pub fn test_ext4_journal_abort_in_a_compound_keeps_earlier_images() -> TestResult {
    let Some(image) = plain_image() else {
        return TestResult::Skipped;
    };
    let device = ProbeDevice::new(image);
    match compound_abort(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn compound_abort(device: &ProbeDevice) -> Result<(), &'static str> {
    let bs = image_block_size(device)?;
    let c_before = home_byte(device, COMPOUND_C, bs)?;
    let mut cache = compound_cache(device, bs)?;
    if let Some(journal) = cache.journal_mut() {
        journal.shrink_ring_for_test(ABORT_RING);
    }
    fill_op(&mut cache, device, &[COMPOUND_A, COMPOUND_B], 1)?;
    let head = cache.journal_head();
    fill_op(&mut cache, device, &[COMPOUND_A, COMPOUND_B], 2)?;
    if cache.journal_head() != head {
        return Err("the second operation appended instead of rewriting");
    }
    PROBE_REFUSES.store(true, Ordering::Relaxed);
    let doomed = fill_op(&mut cache, device, &[COMPOUND_A, COMPOUND_B, COMPOUND_C], 3);
    PROBE_REFUSES.store(false, Ordering::Relaxed);
    if doomed.is_ok() {
        return Err("an operation whose commit could not be written succeeded");
    }
    // The failed write-out sealed the compound first; nothing past that
    // commit record outlives the abort.
    if cache.journal_head() != head + 1 {
        return Err("the abort kept records of its own or rewound committed ones");
    }
    for block in [COMPOUND_A, COMPOUND_B] {
        let cached = cache.get(BlockNum(block), device).map_err(|_| "re-read")?;
        if cached.data().iter().any(|&b| b != 2) {
            return Err("a re-read after the abort did not answer the compound's last image");
        }
    }
    let c_now = cache
        .get(BlockNum(COMPOUND_C), device)
        .map_err(|_| "re-read")?
        .data()[0];
    if c_now != c_before {
        return Err("the aborted operation's own block kept its change");
    }
    cache
        .sync_log(device)
        .map_err(|_| "the ring write once the device recovers")?;
    drop(cache);

    if replay_synthetic(device)? != 1 {
        return Err("the replay did not find the compound as one transaction");
    }
    if home_byte(device, COMPOUND_A, bs)? != 2
        || home_byte(device, COMPOUND_B, bs)? != 2
        || home_byte(device, COMPOUND_C, bs)? != c_before
    {
        return Err("the replay did not apply exactly the committed images");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_journal_abort_in_a_compound_keeps_earlier_images,
    suite = fs
);
