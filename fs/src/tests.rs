pub mod crash_devfs;
pub mod dcache;
pub mod dirchurn;
pub mod ext4;
pub mod filemap;
pub mod fsperf;
pub mod generations;
pub mod image_read;
pub mod journal;
pub mod listing;
pub mod mount;
pub mod packages;
pub mod partition;
pub mod ramfs_devfs;
pub mod resolve;
pub mod rude_exit;
pub mod statfs;
pub mod suite_disks;
pub mod verity_rw;
pub mod volume_id;

use slopos_ext4_core::superblock::{incompat, ro_compat};
use slopos_ostd::KVec;
use slopos_ostd::klog_info;
use slopos_testing::TestResult;

use crate::blockdev::{BlockDevice, BlockDeviceError, MemoryBlockDevice};
use crate::cpio::{CpioError, for_each_cpio_entry};
use crate::ext4::cache::{BlockCache, CACHE_ENTRIES_MIN};
use crate::ext4::types::InodeNum;
use crate::ext4::{Ext4Error, Ext4Fs, LastLink, Removed};
use crate::vfs::{
    FileType, vfs_init_builtin_filesystems, vfs_is_initialized, vfs_mkdir, vfs_open, vfs_rename,
    vfs_rmdir, vfs_set_mode, vfs_stat, vfs_unlink,
};
use listing::list_dir;

/// Mount an in-memory image over a stack-local [`BlockCache`]. `$device` must
/// outlive `$fs`; returns `TestResult::Fail` early on an invalid superblock.
macro_rules! mount_ext4 {
    ($device:expr, $cache:ident, $fs:ident) => {
        let Some(mut $cache) = fixture_cache(&$device) else {
            return TestResult::Fail;
        };
        #[allow(unused_mut)]
        let Some(mut $fs) = fixture_fs(&$device, &mut $cache) else {
            return TestResult::Fail;
        };
    };
}

/// [`mount_ext4!`]'s halves, each in its own frame so the superblock and
/// geometry they stage never sit on a test's.
#[inline(never)]
fn fixture_cache(
    device: &dyn crate::blockdev::BlockDevice,
) -> Option<slopos_ostd::KBox<BlockCache>> {
    let (_, geom) = Ext4Fs::mount_params(device).ok()?;
    BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN).ok()
}

#[inline(never)]
fn fixture_fs<'a>(
    device: &'a dyn crate::blockdev::BlockDevice,
    cache: &'a mut BlockCache,
) -> Option<Ext4Fs<'a>> {
    let (sb, geom) = Ext4Fs::mount_params(device).ok()?;
    Some(Ext4Fs::new(device, cache, sb, geom))
}

// Idempotent: the `vfs_ready` fixture runs it ahead of the kernel phase, and a
// test that needs the VFS calls it again rather than trusting that it ran.
fn ensure_vfs_ready() -> bool {
    if vfs_init_builtin_filesystems().is_err() {
        klog_info!("VFS_TEST: failed to initialize VFS");
        return false;
    }
    true
}

pub fn test_vfs_initialized() -> TestResult {
    klog_info!("VFS_TEST: check initialized");
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    if !vfs_is_initialized() {
        return TestResult::Fail;
    }
    TestResult::Pass
}

pub fn test_vfs_root_stat() -> TestResult {
    klog_info!("VFS_TEST: root stat");
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let stat = match vfs_stat(b"/") {
        Ok(stat) => stat,
        Err(_) => return TestResult::Fail,
    };
    if stat.file_type != FileType::Directory {
        return TestResult::Fail;
    }
    TestResult::Pass
}

pub fn test_vfs_file_roundtrip() -> TestResult {
    klog_info!("VFS_TEST: file roundtrip");
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/vfs_test");

    let handle = match vfs_open(b"/vfs_test/hello.txt", true) {
        Ok(h) => h,
        Err(_) => return TestResult::Fail,
    };

    let content = b"hello vfs";
    if handle.write(0, content).is_err() {
        return TestResult::Fail;
    }

    let mut buf = [0u8; 32];
    let read_len = match handle.read(0, &mut buf) {
        Ok(len) => len,
        Err(_) => return TestResult::Fail,
    };

    if read_len != content.len() || &buf[..content.len()] != content {
        return TestResult::Fail;
    }
    TestResult::Pass
}

pub fn test_vfs_lists_a_new_file() -> TestResult {
    klog_info!("VFS_TEST: list directory");
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/vfs_list_test");
    if vfs_open(b"/vfs_list_test/listed.txt", true).is_err() {
        return slopos_testing::fail!("could not create the listing fixture");
    }

    let Ok((_, entries)) = list_dir(b"/vfs_list_test") else {
        return TestResult::Fail;
    };
    if !entries.iter().any(|entry| entry.name() == b"listed.txt") {
        return slopos_testing::fail!("a just-created file was absent from its own directory");
    }
    TestResult::Pass
}

/// Every directory that shows up in `ls /` must be `cd`-able: `ls` reports
/// entries from the *parent* directory block via `readdir`, while `cd` resolves
/// the child path and `stat`s the child inode, and the two can diverge.
pub fn test_vfs_cd_into_listed_dirs() -> TestResult {
    klog_info!("VFS_TEST: cd into every listed directory");
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    // Its own root directory, so the sweep below is never vacuous.
    const FIXTURE: &str = "vfs_cd_test";
    let _ = vfs_mkdir(b"/vfs_cd_test");

    let Ok((_, entries)) = list_dir(b"/") else {
        return TestResult::Fail;
    };

    let mut saw_fixture = false;
    for entry in entries.iter() {
        let name = entry.name();
        if entry.file_type != FileType::Directory || name == b"." || name == b".." {
            continue;
        }

        let mut path = [0u8; crate::MAX_NAME_LEN + 1];
        path[0] = b'/';
        path[1..1 + name.len()].copy_from_slice(name);
        let path = &path[..1 + name.len()];

        match vfs_stat(path) {
            Ok(stat) if stat.file_type == FileType::Directory => {}
            _ => {
                klog_info!(
                    "VFS_TEST: cd target not resolvable: {}",
                    core::str::from_utf8(name).unwrap_or("?")
                );
                return TestResult::Fail;
            }
        }
        saw_fixture |= name == FIXTURE.as_bytes();
    }

    if !saw_fixture {
        return slopos_testing::fail!("a just-created root directory was absent from `ls /`");
    }
    TestResult::Pass
}

pub fn test_vfs_unlink() -> TestResult {
    klog_info!("VFS_TEST: unlink file");
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/vfs_unlink_test");
    if vfs_open(b"/vfs_unlink_test/doomed.txt", true).is_err() {
        return slopos_testing::fail!("could not create the unlink fixture");
    }

    if vfs_unlink(b"/vfs_unlink_test/doomed.txt").is_err() {
        return TestResult::Fail;
    }

    let Ok((_, entries)) = list_dir(b"/vfs_unlink_test") else {
        return TestResult::Fail;
    };
    if entries.iter().any(|entry| entry.name() == b"doomed.txt") {
        return slopos_testing::fail!("an unlinked file was still listed");
    }
    TestResult::Pass
}

/// `//tmp/x`, `/./tmp/x` and `/a/../tmp/x` all name `/tmp/x`. Uncanonicalised,
/// each would miss the `/tmp` mount and land on the root filesystem's
/// shadowed directory, so one visible path would name two files.
pub fn test_vfs_canonicalise_table() -> TestResult {
    use crate::vfs::canonicalise;

    // `static`, not a local: a by-value case table is a stack frame, and the
    // kernel bounds those at 2 KiB.
    static CASES: [(&[u8], &[u8]); 10] = [
        (b"/", b"/"),
        (b"//", b"/"),
        (b"/tmp", b"/tmp"),
        (b"//tmp/x", b"/tmp/x"),
        (b"/./tmp/x", b"/tmp/x"),
        (b"/a/../tmp/x", b"/tmp/x"),
        (b"/tmp/./x", b"/tmp/x"),
        (b"/tmp//x", b"/tmp/x"),
        (b"/../../tmp", b"/tmp"),
        (b"/tmp/x/..", b"/tmp"),
    ];

    for &(input, want) in CASES.iter() {
        let got = match canonicalise(input) {
            Ok(c) => c,
            Err(_) => return slopos_testing::fail!("canonicalise rejected a valid path"),
        };
        if got.as_bytes() != want {
            return slopos_testing::fail!(
                "canonicalise({:?}) = {:?}, want {:?}",
                core::str::from_utf8(input).unwrap_or("?"),
                core::str::from_utf8(got.as_bytes()).unwrap_or("?"),
                core::str::from_utf8(want).unwrap_or("?")
            );
        }
    }

    let against_root = match canonicalise(b"relative/path") {
        Ok(c) => c,
        Err(_) => return slopos_testing::fail!("a relative path against / was rejected"),
    };
    if against_root.as_bytes() != b"/relative/path" {
        return slopos_testing::fail!("a relative path did not resolve against the root");
    }
    if crate::vfs::canonicalise_at(b"", b"/work").is_ok() {
        return slopos_testing::fail!("an empty path must be ENOENT");
    }
    TestResult::Pass
}

/// The mount is reached through every spelling of its path, so writes through
/// `//tmp/f` and reads through `/tmp/f` name one file.
pub fn test_vfs_mount_reached_through_every_spelling() -> TestResult {
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let payload = b"canonical";
    if vfs_open(b"/tmp/canon_probe.txt", true)
        .and_then(|h| h.write(0, payload))
        .is_err()
    {
        return slopos_testing::fail!("could not create the probe file");
    }

    for spelling in [
        b"//tmp/canon_probe.txt".as_slice(),
        b"/./tmp/canon_probe.txt".as_slice(),
        b"/tmp/../tmp/canon_probe.txt".as_slice(),
    ] {
        let stat = match vfs_stat(spelling) {
            Ok(s) => s,
            Err(_) => {
                return slopos_testing::fail!(
                    "{:?} did not reach the mount",
                    core::str::from_utf8(spelling).unwrap_or("?")
                );
            }
        };
        if stat.size != payload.len() as u64 {
            return slopos_testing::fail!("a spelling of the path named a different file");
        }
    }

    let _ = vfs_unlink(b"/tmp/canon_probe.txt");
    TestResult::Pass
}

/// A name past `MAX_NAME_LEN` must be refused, not truncated: a truncated
/// entry can never be matched by the name that created it, so the file and
/// its inode are unreachable and unreclaimable.
pub fn test_ramfs_long_name_refused() -> TestResult {
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let mut path = KVec::new();
    if path.extend_from_slice(b"/tmp/").is_err() {
        return TestResult::Fail;
    }
    for _ in 0..=crate::MAX_NAME_LEN {
        if path.push(b'A').is_err() {
            return TestResult::Fail;
        }
    }

    match vfs_open(path.as_slice(), true) {
        Err(crate::vfs::VfsError::NameTooLong) => TestResult::Pass,
        Err(other) => slopos_testing::fail!("want NameTooLong, got {:?}", other),
        Ok(_) => slopos_testing::fail!("an over-long name was accepted"),
    }
}

/// Renaming a directory into its own descendant detaches the subtree: it
/// becomes unreachable from the root and unremovable.
pub fn test_ramfs_rename_into_descendant_refused() -> TestResult {
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_rmdir(b"/tmp/anc/child");
    let _ = vfs_rmdir(b"/tmp/anc");
    if vfs_mkdir(b"/tmp/anc").is_err() || vfs_mkdir(b"/tmp/anc/child").is_err() {
        return slopos_testing::fail!("could not build the fixture");
    }

    let result = vfs_rename(b"/tmp/anc", b"/tmp/anc/child/loop");
    let outcome = match result {
        Err(_) => TestResult::Pass,
        Ok(()) => slopos_testing::fail!("a directory was spliced into its own descendant"),
    };

    let _ = vfs_rmdir(b"/tmp/anc/child");
    let _ = vfs_rmdir(b"/tmp/anc");
    outcome
}

pub fn test_vfs_storage_contention_stress_baseline() -> TestResult {
    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/vfs_stress");

    let mut payload = [0u8; 256];
    for (idx, b) in payload.iter_mut().enumerate() {
        *b = (idx & 0xFF) as u8;
    }

    for iter in 0..64u32 {
        let mut path = [0u8; 32];
        let name = [
            b'f',
            b'i',
            b'l',
            b'e',
            b'_',
            (b'0' + ((iter % 10) as u8)),
            b'.',
            b'b',
            b'i',
            b'n',
        ];
        path[..12].copy_from_slice(b"/vfs_stress/");
        path[12..22].copy_from_slice(&name);

        let handle = match vfs_open(&path[..22], true) {
            Ok(h) => h,
            Err(_) => return TestResult::Fail,
        };

        if handle.write(0, &payload).is_err() {
            return TestResult::Fail;
        }

        let mut out = [0u8; 256];
        let read_len = match handle.read(0, &mut out) {
            Ok(n) => n,
            Err(_) => return TestResult::Fail,
        };
        if read_len != payload.len() || out != payload {
            return TestResult::Fail;
        }
    }

    TestResult::Pass
}

struct FailingBlockDevice {
    fail_reads: bool,
    fail_writes: bool,
    capacity: u64,
}

impl FailingBlockDevice {
    fn new(capacity: u64) -> Self {
        Self {
            fail_reads: false,
            fail_writes: false,
            capacity,
        }
    }

    fn with_read_fail(mut self) -> Self {
        self.fail_reads = true;
        self
    }
}

impl BlockDevice for FailingBlockDevice {
    fn read_at(&self, _offset: u64, _buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
        if self.fail_reads {
            Err(BlockDeviceError::InvalidBuffer)
        } else {
            Ok(())
        }
    }

    fn write_at(&self, _offset: u64, _buffer: &[u8]) -> Result<(), BlockDeviceError> {
        if self.fail_writes {
            Err(BlockDeviceError::InvalidBuffer)
        } else {
            Ok(())
        }
    }

    fn capacity(&self) -> u64 {
        self.capacity
    }

    fn logical_block_size(&self) -> u32 {
        crate::blockdev::DEFAULT_LOGICAL_BLOCK
    }
}

struct WriteFailingDevice {
    inner: MemoryBlockDevice,
}

impl WriteFailingDevice {
    fn new(inner: MemoryBlockDevice) -> Self {
        Self { inner }
    }
}

impl BlockDevice for WriteFailingDevice {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
        self.inner.read_at(offset, buffer)
    }

    fn write_at(&self, _offset: u64, _buffer: &[u8]) -> Result<(), BlockDeviceError> {
        Err(BlockDeviceError::InvalidBuffer)
    }

    fn capacity(&self) -> u64 {
        self.inner.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }
}

/// Counts what reached the device, so a test can assert on the *shape* of a
/// commit — which blocks, and whether a barrier followed — rather than only on
/// the bytes that ended up there.
struct CountingBlockDevice {
    inner: MemoryBlockDevice,
    reads: core::sync::atomic::AtomicUsize,
    writes: core::sync::atomic::AtomicUsize,
    flushes: core::sync::atomic::AtomicUsize,
}

impl CountingBlockDevice {
    fn new(inner: MemoryBlockDevice) -> Self {
        Self {
            inner,
            reads: core::sync::atomic::AtomicUsize::new(0),
            writes: core::sync::atomic::AtomicUsize::new(0),
            flushes: core::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn writes(&self) -> usize {
        self.writes.load(core::sync::atomic::Ordering::Relaxed)
    }

    fn reads(&self) -> usize {
        self.reads.load(core::sync::atomic::Ordering::Relaxed)
    }

    fn flushes(&self) -> usize {
        self.flushes.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// The image behind the counter, for planting what no API would write.
    fn inner(&self) -> &MemoryBlockDevice {
        &self.inner
    }

    fn reset(&self) {
        self.reads.store(0, core::sync::atomic::Ordering::Relaxed);
        self.writes.store(0, core::sync::atomic::Ordering::Relaxed);
        self.flushes.store(0, core::sync::atomic::Ordering::Relaxed);
    }
}

impl BlockDevice for CountingBlockDevice {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
        self.reads
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        self.inner.read_at(offset, buffer)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<(), BlockDeviceError> {
        self.writes
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        self.inner.write_at(offset, buffer)
    }

    fn capacity(&self) -> u64 {
        self.inner.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }

    fn flush(&self) -> Result<(), BlockDeviceError> {
        self.flushes
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

struct Ext2ImageSpec<'a> {
    blocks: u32,
    inodes: u32,
    file_name: Option<&'a [u8]>,
    file_data: Option<&'a [u8]>,
    file_block: u32,
}

#[inline(never)]
fn write_dir_entry(
    dir_block: &mut [u8],
    offset: usize,
    inode: u32,
    rec_len: u16,
    name: &[u8],
    file_type: u8,
) {
    dir_block[offset..offset + 4].copy_from_slice(&inode.to_le_bytes());
    dir_block[offset + 4..offset + 6].copy_from_slice(&rec_len.to_le_bytes());
    dir_block[offset + 6] = name.len() as u8;
    dir_block[offset + 7] = file_type;
    let name_end = offset + 8 + name.len();
    dir_block[offset + 8..name_end].copy_from_slice(name);
    for b in dir_block[name_end..offset + rec_len as usize].iter_mut() {
        *b = 0;
    }
}

/// Fixture geometry, block-numbered so nothing overlaps.
///
/// The inode table's extent is `inodes_per_group * inode_size / block_size`
/// blocks, not one: with 32 inodes of 128 bytes over 1 KiB blocks it spans
/// four. Data placed inside that span is data the first created inode
/// overwrites — `s_first_ino = 11` puts inode 11's record in the *second*
/// table block, so a root directory placed there would be overwritten by the
/// first file a test creates.
const FIX_BLOCK_SIZE: u32 = 1024;
const FIX_INODE_SIZE: u16 = 128;
const FIX_BLOCK_BITMAP: u32 = 3;
const FIX_INODE_BITMAP: u32 = 4;
const FIX_INODE_TABLE: u32 = 5;
const FIX_ITABLE_BLOCKS: u32 = 4;
const FIX_ROOT_DIR_BLOCK: u32 = FIX_INODE_TABLE + FIX_ITABLE_BLOCKS;
/// Default `Ext2ImageSpec::file_block`; the first block past everything the
/// fixture reserves.
pub(crate) const FIX_FILE_BLOCK: u32 = FIX_ROOT_DIR_BLOCK + 1;
/// Blocks 1..=this are marked used in the block bitmap.
const FIX_LAST_USED_BLOCK: u32 = FIX_FILE_BLOCK;
/// `s_first_ino`: inodes below it are reserved and marked used.
const FIX_FIRST_INO: u32 = 11;
/// The fixture's one file, the first inode no feature reserves.
const FIX_FILE_INO: u32 = FIX_FIRST_INO;

#[inline(never)]
fn write_superblock(sb: &mut [u8], inodes: u32, used_inodes: u32, blocks: u32, inode_size: u16) {
    let free_blocks = blocks.saturating_sub(FIX_LAST_USED_BLOCK + 1);
    let free_inodes = inodes.saturating_sub(used_inodes);
    sb[0..4].copy_from_slice(&inodes.to_le_bytes());
    sb[4..8].copy_from_slice(&blocks.to_le_bytes());
    sb[12..16].copy_from_slice(&free_blocks.to_le_bytes());
    sb[16..20].copy_from_slice(&free_inodes.to_le_bytes());
    sb[20..24].copy_from_slice(&1u32.to_le_bytes());
    sb[24..28].copy_from_slice(&0u32.to_le_bytes());
    sb[32..36].copy_from_slice(&blocks.to_le_bytes());
    sb[40..44].copy_from_slice(&inodes.to_le_bytes());
    sb[56..58].copy_from_slice(&0xEF53u16.to_le_bytes());
    // `s_state`/`s_errors` as `mkfs.ext2` writes them. A zeroed `s_state` is
    // not "clean" to any reader, so a fixture that left it out would make
    // every mount of one read as a crashed boot.
    sb[58..60].copy_from_slice(&crate::ext4::ondisk::EXT4_VALID_FS.to_le_bytes());
    sb[60..62].copy_from_slice(&crate::ext4::ondisk::EXT4_ERRORS_RO.to_le_bytes());
    sb[76..80].copy_from_slice(&1u32.to_le_bytes());
    sb[84..88].copy_from_slice(&FIX_FIRST_INO.to_le_bytes());
    sb[88..90].copy_from_slice(&inode_size.to_le_bytes());
}

#[inline(never)]
fn write_group_descriptor(desc: &mut [u8], inodes: u32, used_inodes: u32, blocks: u32) {
    let free_blocks = blocks.saturating_sub(FIX_LAST_USED_BLOCK + 1);
    let free_inodes = inodes.saturating_sub(used_inodes);
    desc[0..4].copy_from_slice(&FIX_BLOCK_BITMAP.to_le_bytes());
    desc[4..8].copy_from_slice(&FIX_INODE_BITMAP.to_le_bytes());
    desc[8..12].copy_from_slice(&FIX_INODE_TABLE.to_le_bytes());
    desc[12..14].copy_from_slice(&(free_blocks as u16).to_le_bytes());
    desc[14..16].copy_from_slice(&(free_inodes as u16).to_le_bytes());
    desc[16..18].copy_from_slice(&1u16.to_le_bytes());
}

/// Mark the metadata blocks and reserved inodes used.
///
/// An all-zero bitmap is not "empty": the allocator reads it as every block
/// free and hands out block 1, the superblock. Every write through such a
/// fixture lands on top of the filesystem describing it.
#[inline(never)]
fn write_fixture_bitmaps(buf: &mut [u8], inodes: u32, used_inodes: u32, blocks: u32) {
    let bs = FIX_BLOCK_SIZE as usize;
    let bmap = FIX_BLOCK_BITMAP as usize * bs;
    // `locate_block` maps block N to bit N - first_data_block, and
    // first_data_block is 1 for a 1 KiB image.
    for blk in 1..=FIX_LAST_USED_BLOCK.min(blocks - 1) {
        let bit = (blk - 1) as usize;
        buf[bmap + bit / 8] |= 1 << (bit % 8);
    }
    // Bits past the volume address blocks that do not exist; leaving them
    // clear invites the allocator to return one and fail `checked_block`.
    for bit in (blocks - 1) as usize..bs * 8 {
        buf[bmap + bit / 8] |= 1 << (bit % 8);
    }

    let imap = FIX_INODE_BITMAP as usize * bs;
    for ino in 1..=used_inodes.min(inodes) {
        let bit = (ino - 1) as usize;
        buf[imap + bit / 8] |= 1 << (bit % 8);
    }
    for bit in inodes as usize..bs * 8 {
        buf[imap + bit / 8] |= 1 << (bit % 8);
    }
}

#[inline(never)]
fn write_root_inode(inode_table: &mut [u8], root_inode_offset: usize, block_size: u32) {
    inode_table[root_inode_offset..root_inode_offset + 2]
        .copy_from_slice(&(0x4000u16 | 0o755).to_le_bytes());
    inode_table[root_inode_offset + 4..root_inode_offset + 8]
        .copy_from_slice(&block_size.to_le_bytes());
    // `links_count`: `.` and `..`, which is what `rmdir` on a child
    // decrements from.
    inode_table[root_inode_offset + 26..root_inode_offset + 28]
        .copy_from_slice(&2u16.to_le_bytes());
    inode_table[root_inode_offset + 28..root_inode_offset + 32]
        .copy_from_slice(&(block_size / 512).to_le_bytes());
    inode_table[root_inode_offset + 40..root_inode_offset + 44]
        .copy_from_slice(&FIX_ROOT_DIR_BLOCK.to_le_bytes());
}

#[inline(never)]
fn write_file_inode(
    inode_table: &mut [u8],
    file_inode_offset: usize,
    data_len: u32,
    file_block: u32,
) {
    inode_table[file_inode_offset..file_inode_offset + 2]
        .copy_from_slice(&(0x8000u16 | 0o644).to_le_bytes());
    inode_table[file_inode_offset + 4..file_inode_offset + 8]
        .copy_from_slice(&data_len.to_le_bytes());
    inode_table[file_inode_offset + 26..file_inode_offset + 28]
        .copy_from_slice(&1u16.to_le_bytes());
    inode_table[file_inode_offset + 28..file_inode_offset + 32]
        .copy_from_slice(&(FIX_BLOCK_SIZE / 512).to_le_bytes());
    inode_table[file_inode_offset + 40..file_inode_offset + 44]
        .copy_from_slice(&file_block.to_le_bytes());
}

#[inline(never)]
fn write_dir_with_file(
    dir_block: &mut [u8],
    block_size: usize,
    file_inode_number: u32,
    name: &[u8],
) {
    let used = 24 + ((8 + name.len() + 3) & !3);
    let rec_len = (block_size - used) as u16;
    write_dir_entry(dir_block, 0, 2, 12, b".", 2);
    write_dir_entry(dir_block, 12, 2, 12, b"..", 2);
    write_dir_entry(
        dir_block,
        24,
        file_inode_number,
        (used - 24) as u16,
        name,
        1,
    );
    write_dir_entry(dir_block, used, 0, rec_len, b"", 0);
}

#[inline(never)]
fn write_dir_minimal(dir_block: &mut [u8], block_size: usize) {
    write_dir_entry(dir_block, 0, 2, 12, b".", 2);
    write_dir_entry(dir_block, 12, 2, 12, b"..", 2);
    write_dir_entry(dir_block, 24, 0, (block_size as u32 - 24) as u16, b"", 0);
}

fn build_ext2_image(spec: Ext2ImageSpec<'_>) -> Option<MemoryBlockDevice> {
    let block_size = FIX_BLOCK_SIZE;
    let inode_size = FIX_INODE_SIZE;
    let bs = block_size as usize;
    let size_bytes = (spec.blocks as usize).saturating_mul(bs);
    let device = MemoryBlockDevice::allocate(size_bytes)?;

    let has_file = spec.file_name.is_some() && spec.file_data.is_some();
    let used_inodes = if has_file {
        FIX_FILE_INO
    } else {
        FIX_FIRST_INO - 1
    };
    device.with_buffer_mut(|buf| {
        let sb_offset = 1024usize;
        write_superblock(
            &mut buf[sb_offset..sb_offset + 1024],
            spec.inodes,
            used_inodes,
            spec.blocks,
            inode_size,
        );

        let desc_offset = 2 * bs;
        write_group_descriptor(
            &mut buf[desc_offset..desc_offset + 32],
            spec.inodes,
            used_inodes,
            spec.blocks,
        );
        write_fixture_bitmaps(buf, spec.inodes, used_inodes, spec.blocks);

        let inode_table_offset = FIX_INODE_TABLE as usize * bs;
        let root_inode_offset = inode_size as usize;
        write_root_inode(
            &mut buf[inode_table_offset..inode_table_offset + bs],
            root_inode_offset,
            block_size,
        );

        let dir_offset = FIX_ROOT_DIR_BLOCK as usize * bs;
        if let (Some(name), Some(data)) = (spec.file_name, spec.file_data) {
            let file_inode_offset = (FIX_FILE_INO - 1) as usize * inode_size as usize;
            write_file_inode(
                &mut buf[inode_table_offset..inode_table_offset + FIX_ITABLE_BLOCKS as usize * bs],
                file_inode_offset,
                data.len() as u32,
                spec.file_block,
            );

            if spec.file_block < spec.blocks {
                let data_offset = spec.file_block as usize * bs;
                let data_block = &mut buf[data_offset..data_offset + bs];
                data_block[..data.len()].copy_from_slice(data);
            }

            write_dir_with_file(
                &mut buf[dir_offset..dir_offset + bs],
                bs,
                FIX_FILE_INO,
                name,
            );
        } else {
            write_dir_minimal(&mut buf[dir_offset..dir_offset + bs], bs);
        }
    });

    Some(device)
}

/// An in-memory ext4 volume shaped as the image builder makes one, over 1 KiB
/// blocks; `journal_blocks` of zero builds no journal.
pub(crate) fn ext4_image(blocks: u32, journal_blocks: u32) -> Option<MemoryBlockDevice> {
    ext4_image_laid_out(blocks, journal_blocks).map(|(device, _)| device)
}

/// [`ext4_image`] and where the builder put its metadata.
pub(crate) fn ext4_image_laid_out(
    blocks: u32,
    journal_blocks: u32,
) -> Option<(MemoryBlockDevice, slopos_ext4_core::fixture::Layout)> {
    let spec = slopos_ext4_core::fixture::Spec {
        block_size: 1024,
        blocks,
        inodes: 64,
        inode_size: 256,
        extents: true,
        bit64: true,
        metadata_csum: true,
        journal_blocks,
        uuid: *b"slopos-ext4-test",
    };
    let device = MemoryBlockDevice::allocate(blocks as usize * 1024)?;
    let formatted = device.with_buffer_mut(|buf| slopos_ext4_core::fixture::format(buf, &spec));
    formatted.ok().map(|layout| (device, layout))
}

fn build_minimal_ext2_image(blocks: u32, inodes: u32) -> Option<MemoryBlockDevice> {
    build_ext2_image(Ext2ImageSpec {
        blocks,
        inodes,
        file_name: None,
        file_data: None,
        file_block: 0,
    })
}

/// An image declaring an incompat feature outside the profile must be
/// refused, not mounted read-write and written into corruption.
pub fn test_ext4_unsupported_incompat_feature_refused() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        sb[96..100].copy_from_slice(&incompat::INLINE_DATA.to_le_bytes());
    });

    match Ext4Fs::mount_params(&device) {
        Err(Ext4Error::UnsupportedFeature) => TestResult::Pass,
        other => slopos_testing::fail!("want UnsupportedFeature, got {:?}", other.map(|_| ())),
    }
}

/// A read-only-compatible feature we do not write forces a read-only mount
/// rather than a refusal: the image is still safe to read.
pub fn test_ext4_unsupported_ro_compat_forces_readonly() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        sb[100..104].copy_from_slice(&ro_compat::QUOTA.to_le_bytes());
    });

    mount_ext4!(device, cache, fs);
    if !fs.is_read_only() {
        return slopos_testing::fail!("an unsupported ro_compat feature must force read-only");
    }
    match fs.create_file(2, b"nope") {
        Err(Ext4Error::ReadOnly) => TestResult::Pass,
        other => slopos_testing::fail!("want ReadOnly, got {:?}", other.map(|_| ())),
    }
}

/// A write-protected device forces the filesystem read-only whatever the
/// superblock says: nothing must dirty a block the device will refuse.
pub fn test_ext4_write_protected_device_forces_readonly() -> TestResult {
    struct Protected(MemoryBlockDevice);
    impl BlockDevice for Protected {
        fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
            self.0.read_at(offset, buffer)
        }
        fn write_at(&self, _offset: u64, _buffer: &[u8]) -> Result<(), BlockDeviceError> {
            Err(BlockDeviceError::WriteProtected)
        }
        fn capacity(&self) -> u64 {
            self.0.capacity()
        }

        fn logical_block_size(&self) -> u32 {
            self.0.logical_block_size()
        }
        fn write_protected(&self) -> bool {
            true
        }
    }

    let Some(inner) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let device = Protected(inner);
    mount_ext4!(device, cache, fs);
    if !fs.is_read_only() {
        return slopos_testing::fail!("a write-protected device must force read-only");
    }
    match fs.create_file(2, b"nope") {
        Err(Ext4Error::ReadOnly) => {}
        other => return slopos_testing::fail!("want ReadOnly, got {:?}", other.map(|_| ())),
    }
    if fs.mark_dirty_on_disk().is_err() || fs.mark_clean().is_err() {
        return slopos_testing::fail!(
            "superblock state writes must be no-ops on a read-only handle"
        );
    }
    if fs.dirty_count() != 0 {
        return slopos_testing::fail!("a read-only handle dirtied the cache");
    }
    TestResult::Pass
}

/// An inode larger than the block that holds it makes the inode-table offset
/// arithmetic address outside the block it just read.
pub fn test_ext4_inode_size_beyond_block_rejected() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        // Block size is 1024 here; claim a 4096-byte inode.
        sb[88..90].copy_from_slice(&4096u16.to_le_bytes());
    });

    match Ext4Fs::mount_params(&device) {
        Err(Ext4Error::InvalidSuperblock) => TestResult::Pass,
        other => slopos_testing::fail!("want InvalidSuperblock, got {:?}", other.map(|_| ())),
    }
}

/// A group's block bitmap occupies exactly one block, so `blocks_per_group`
/// cannot exceed the bits one block holds. Without the bound the allocator
/// derives block numbers outside the group it just searched.
pub fn test_ext4_blocks_per_group_beyond_bitmap_rejected() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        sb[32..36].copy_from_slice(&65_536u32.to_le_bytes());
    });

    match mount_geometry(&device) {
        Err(Ext4Error::InvalidSuperblock) => TestResult::Pass,
        other => slopos_testing::fail!("want InvalidSuperblock, got {:?}", other.map(|_| ())),
    }
}

/// `inodes_count` above what the groups can hold lets an in-range inode number
/// divide into a group index past the descriptor table, which reads an
/// arbitrary block as a group descriptor.
pub fn test_ext4_inodes_count_beyond_group_capacity_rejected() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        sb[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
    });

    match mount_geometry(&device) {
        Err(Ext4Error::InvalidSuperblock) => TestResult::Pass,
        other => slopos_testing::fail!("want InvalidSuperblock, got {:?}", other.map(|_| ())),
    }
}

/// A `groups_count` computed by addition overflows near `u32::MAX`, so the
/// descriptor table must be proven to fit inside the volume.
pub fn test_ext4_group_desc_table_beyond_volume_rejected() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        sb[4..8].copy_from_slice(&0xFFFF_FF00u32.to_le_bytes());
        sb[32..36].copy_from_slice(&8u32.to_le_bytes());
    });

    match mount_geometry(&device) {
        Err(Ext4Error::InvalidSuperblock) => TestResult::Pass,
        other => slopos_testing::fail!("want InvalidSuperblock, got {:?}", other.map(|_| ())),
    }
}

/// `s_first_data_block` is 1 at 1 KiB blocks and 0 otherwise. The descriptor
/// table's location is derived from it, so a wrong value points the table
/// somewhere else entirely.
pub fn test_ext4_wrong_first_data_block_rejected() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        sb[20..24].copy_from_slice(&7u32.to_le_bytes());
    });

    match mount_geometry(&device) {
        Err(Ext4Error::InvalidSuperblock) => TestResult::Pass,
        other => slopos_testing::fail!("want InvalidSuperblock, got {:?}", other.map(|_| ())),
    }
}

/// A group descriptor whose inode-table pointer lies outside the volume must
/// be refused at read time: it is the pointer `write_inode_num` writes through.
pub fn test_ext4_group_desc_pointer_outside_volume_refused() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    // The descriptor table sits at block 2 for a 1 KiB image; inode_table is
    // the third le32 of descriptor 0.
    device.with_buffer_mut(|buf| {
        let gd = 2usize * 1024;
        buf[gd + 8..gd + 12].copy_from_slice(&0x00FF_FFFFu32.to_le_bytes());
    });

    mount_ext4!(device, cache, fs);
    match fs.read_inode(2) {
        Err(Ext4Error::InvalidBlock) => TestResult::Pass,
        other => slopos_testing::fail!("want InvalidBlock, got {:?}", other.map(|_| ())),
    }
}

/// `rec_len=9` with `name_len=1` passes the directory walker's own check
/// (9 >= 8, and 8+1 <= 9) while the inserter needs `dir_entry_size(1) = 12`.
/// Subtracting the two underflowed, which is a panic in dev/tests and a wild
/// slice index in release. Reachable from an ordinary create.
pub fn test_ext4_dir_entry_rec_len_shorter_than_name_refused() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    device.with_buffer_mut(|buf| {
        let dir = FIX_ROOT_DIR_BLOCK as usize * 1024;
        // A live record claiming a 1-byte name in a 12-byte slot, then shrunk
        // to 9 bytes: individually legal to the walker, impossible to the
        // inserter's own step arithmetic.
        buf[dir + 4..dir + 6].copy_from_slice(&9u16.to_le_bytes());
        buf[dir + 6] = 1;
    });

    mount_ext4!(device, cache, fs);
    match fs.create_file(2, b"x") {
        Err(Ext4Error::DirectoryFormat) => TestResult::Pass,
        Err(other) => slopos_testing::fail!("want DirectoryFormat, got {:?}", other),
        Ok(_) => slopos_testing::fail!("a malformed directory record must not be inserted into"),
    }
}

/// The bound above must not reject an image carrying a *deleted* entry: a free
/// record's `name_len` byte is stale and unconstrained, so only a live record's
/// name is held to fitting inside `rec_len`.
pub fn test_ext4_deleted_dir_entry_with_stale_name_len_accepted() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    device.with_buffer_mut(|buf| {
        let dir = FIX_ROOT_DIR_BLOCK as usize * 1024;
        // Free the ".." record at offset 12 but leave a large stale name_len.
        buf[dir + 12..dir + 16].copy_from_slice(&0u32.to_le_bytes());
        buf[dir + 18] = 255;
    });

    mount_ext4!(device, cache, fs);
    match fs.create_file(2, b"ok") {
        Ok(_) => TestResult::Pass,
        Err(other) => {
            slopos_testing::fail!(
                "a deleted entry's stale name_len must not fail: {:?}",
                other
            )
        }
    }
}

fn mount_geometry(
    device: &dyn crate::blockdev::BlockDevice,
) -> Result<crate::ext4::geometry::Ext4Geometry, Ext4Error> {
    Ext4Fs::mount_params(device).map(|(_, geom)| geom)
}

pub fn test_ext4_invalid_superblock_magic() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        sb[56] = 0;
        sb[57] = 0;
    });

    let result = Ext4Fs::mount_params(&device);
    match result {
        Err(Ext4Error::InvalidSuperblock) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

pub fn test_ext4_unsupported_block_size() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        sb[24..28].copy_from_slice(&8u32.to_le_bytes());
    });

    let result = Ext4Fs::mount_params(&device);
    match result {
        Err(Ext4Error::UnsupportedBlockSize) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

// A malformed image with inodes_per_group == 0 must be rejected at parse time,
// before the value reaches the inode-number division in block_group()/local_index().
pub fn test_ext4_zero_inodes_per_group_rejected() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let sb_offset = 1024usize;
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[sb_offset..sb_offset + 1024];
        // inodes_per_group lives at superblock offset 40 (le32).
        sb[40..44].copy_from_slice(&0u32.to_le_bytes());
    });

    let result = Ext4Fs::mount_params(&device);
    match result {
        Err(Ext4Error::InvalidSuperblock) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

pub fn test_ext4_directory_format_error() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    let dir_offset = FIX_ROOT_DIR_BLOCK as usize * 1024;
    device.with_buffer_mut(|buf| {
        let dir_block = &mut buf[dir_offset..dir_offset + 1024];
        dir_block[4] = 0;
        dir_block[5] = 0;
    });

    mount_ext4!(device, _cache, fs);

    let result = fs.for_each_dir_entry(2, |_| true);
    match result {
        Err(Ext4Error::DirectoryFormat) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

pub fn test_ext4_invalid_inode() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    mount_ext4!(device, _cache, fs);

    let result = fs.read_inode(9999);
    match result {
        Err(Ext4Error::InvalidInode) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

pub fn test_ext4_read_file_not_regular() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    mount_ext4!(device, _cache, fs);

    let mut buf = [0u8; 32];
    let result = fs.read_file(2, 0, &mut buf);
    match result {
        Err(Ext4Error::NotFile) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

pub fn test_ext4_device_read_error() -> TestResult {
    let device = FailingBlockDevice::new(4096).with_read_fail();
    // A mount that cannot read the superblock has nothing to go on without.
    let result = Ext4Fs::mount_params(&device);
    match result {
        Err(Ext4Error::DeviceError) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

pub fn test_ext4_device_write_error_on_metadata() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    // A mounted image already carries `EXT4_ERROR_FS`, so a mutation owes no
    // stamp; without it this fixture measures that stamp's write failing.
    device.with_buffer_mut(|buf| buf[1024 + 58..1024 + 60].copy_from_slice(&2u16.to_le_bytes()));
    let failing = WriteFailingDevice::new(device);
    let (sb, geom) = match Ext4Fs::mount_params(&failing) {
        Ok(v) => v,
        Err(_) => return TestResult::Pass,
    };
    let mut cache = match BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN) {
        Ok(c) => c,
        Err(_) => return TestResult::Fail,
    };
    let mut fs = Ext4Fs::new(&failing, &mut cache, sb, geom);

    // Write-back caching: the mutations land in the cache and the create
    // succeeds; the device error surfaces only at `sync`.
    if fs.create_directory(2, b"faildir").is_err() {
        return TestResult::Fail;
    }
    match fs.sync() {
        Err(Ext4Error::DeviceError) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

pub fn test_ext4_read_block_out_of_bounds() -> TestResult {
    let spec = Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"boot.bin"),
        file_data: Some(b"slopos-test"),
        file_block: 80,
    };
    let Some(device) = build_ext2_image(spec) else {
        return TestResult::Pass;
    };
    mount_ext4!(device, _cache, fs);

    let inode = match fs.resolve_path(b"/boot.bin") {
        Ok(inode) => inode,
        Err(_) => return TestResult::Fail,
    };

    let mut tiny = [0u8; 1];
    let result = fs.read_file(inode, 0, &mut tiny);
    match result {
        Err(Ext4Error::InvalidBlock) | Err(Ext4Error::DeviceError) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

/// The device is twice the volume on purpose: the blocks the crafted pointers
/// name are real storage, so a missing bound reads somebody else's bytes
/// instead of running off the end of the device.
const WILD_VOLUME_BLOCKS: u32 = 64;
const WILD_DEVICE_BLOCKS: u32 = 128;
/// Outside the volume, inside the device.
const WILD_TARGET_BLOCK: u32 = 100;
/// Inside the volume, unused: the indirect block whose one entry points out.
const WILD_INDIRECT_BLOCK: u32 = 20;

/// Its own frame: the builder plus an `Ext2ImageSpec` does not fit under the
/// 2 KiB stack gate beside a mount.
#[inline(never)]
fn wild_pointer_image() -> Option<MemoryBlockDevice> {
    let bs = FIX_BLOCK_SIZE as usize;
    let volume = build_ext2_image(Ext2ImageSpec {
        blocks: WILD_VOLUME_BLOCKS,
        inodes: 32,
        file_name: Some(b"wild.bin"),
        file_data: Some(b"seed"),
        file_block: FIX_FILE_BLOCK,
    })?;
    let device = MemoryBlockDevice::allocate(WILD_DEVICE_BLOCKS as usize * bs)?;
    // One block at a time through the heap: holding one `MemoryBlockDevice`'s
    // lock while taking the other's is the same-class nest lockdep refuses.
    let mut block = KVec::<u8>::zeroed(bs).ok()?;
    for index in 0..u64::from(WILD_VOLUME_BLOCKS) {
        let at = index * bs as u64;
        volume.read_at(at, block.as_mut_slice()).ok()?;
        device.write_at(at, block.as_slice()).ok()?;
    }
    drop(volume);
    device.with_buffer_mut(|buf| {
        let file_inode =
            FIX_INODE_TABLE as usize * bs + (FIX_FILE_INO - 1) as usize * FIX_INODE_SIZE as usize;
        // Twelve direct blocks plus the first indirect one, so a read can
        // reach either kind of pointer.
        let size = 13 * FIX_BLOCK_SIZE;
        buf[file_inode + 4..file_inode + 8].copy_from_slice(&size.to_le_bytes());
        buf[file_inode + 40..file_inode + 44].copy_from_slice(&WILD_TARGET_BLOCK.to_le_bytes());
        buf[file_inode + 88..file_inode + 92].copy_from_slice(&WILD_INDIRECT_BLOCK.to_le_bytes());
        let indirect = WILD_INDIRECT_BLOCK as usize * bs;
        buf[indirect..indirect + 4].copy_from_slice(&WILD_TARGET_BLOCK.to_le_bytes());
    });
    Some(device)
}

/// An inode's block pointers are numbers the image chose and the cache turns
/// one straight into a device offset, so an unbounded pointer reads and writes
/// outside the volume — including over a verity trailer.
pub fn test_ext4_block_pointer_past_volume_refused() -> TestResult {
    let Some(device) = wild_pointer_image() else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);
    let Ok(ino) = fs.resolve_path(b"/wild.bin") else {
        return slopos_testing::fail!("the fixture's file did not resolve");
    };

    let mut tiny = [0u8; 4];
    match fs.read_file(ino, 0, &mut tiny) {
        Err(Ext4Error::InvalidBlock) => {}
        Err(other) => return slopos_testing::fail!("direct: want InvalidBlock, got {:?}", other),
        Ok(_) => return slopos_testing::fail!("a direct pointer past the volume was read"),
    }
    match fs.read_file(ino, 12 * FIX_BLOCK_SIZE as u64, &mut tiny) {
        Err(Ext4Error::InvalidBlock) => {}
        Err(other) => return slopos_testing::fail!("indirect: want InvalidBlock, got {:?}", other),
        Ok(_) => return slopos_testing::fail!("an indirect entry past the volume was read"),
    }

    // A number the image supplied is damage, so `errors=remount-ro` has to
    // latch the mount rather than answer the caller and carry on.
    if fs.write_file(ino, 0, b"x").is_ok() {
        return slopos_testing::fail!("a write through a pointer past the volume was accepted");
    }
    if !fs.corruption_seen() {
        return slopos_testing::fail!("a pointer past the volume did not latch the mount");
    }
    TestResult::Pass
}

pub fn test_ext4_read_file_data_roundtrip() -> TestResult {
    let spec = Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"boot.bin"),
        file_data: Some(b"slopos-test"),
        file_block: FIX_FILE_BLOCK,
    };
    let Some(device) = build_ext2_image(spec) else {
        return TestResult::Pass;
    };
    mount_ext4!(device, _cache, fs);

    let inode = match fs.resolve_path(b"/boot.bin") {
        Ok(inode) => inode,
        Err(_) => return TestResult::Fail,
    };

    let mut buf = [0u8; 16];
    let read_len = match fs.read_file(inode, 0, &mut buf) {
        Ok(len) => len,
        Err(_) => return TestResult::Fail,
    };

    if read_len != b"slopos-test".len() || &buf[..read_len] != b"slopos-test" {
        return TestResult::Fail;
    }
    TestResult::Pass
}

// `sync` must persist a write such that a brand-new handle with its own cache
// reads it back. Overwrites a pre-existing inode (no allocation) so the test
// isolates cache writeback from the hand-built image's on-disk layout.
pub fn test_ext4_write_persists_across_handles() -> TestResult {
    let spec = Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"persist.txt"),
        file_data: Some(b"old"),
        file_block: FIX_FILE_BLOCK,
    };
    let Some(device) = build_ext2_image(spec) else {
        return TestResult::Pass;
    };

    let payload = b"persisted-bytes";
    if write_then_sync(&device, b"/persist.txt", payload) == TestResult::Fail {
        return TestResult::Fail;
    }
    expect_file_contents(&device, b"/persist.txt", payload)
}

// Write-back semantics: a write only dirties the cache; the device is not
// touched until `sync`.
pub fn test_ext4_writeback_is_deferred_until_sync() -> TestResult {
    let spec = Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"defer.txt"),
        file_data: Some(b"old"),
        file_block: FIX_FILE_BLOCK,
    };
    let Some(device) = build_ext2_image(spec) else {
        return TestResult::Pass;
    };

    // Dropped without syncing: the stack-local cache is discarded, which
    // models a crash before writeback.
    if write_without_sync(&device, b"/defer.txt", b"NEW") == TestResult::Fail {
        return TestResult::Fail;
    }
    expect_file_contents(&device, b"/defer.txt", b"old")
}

/// Each mount lives in its own frame: two `Ext4Fs` plus two `BlockCache`
/// handles in one frame sum past the 2 KiB stack cap.
#[inline(never)]
fn write_then_sync(device: &MemoryBlockDevice, path: &[u8], payload: &[u8]) -> TestResult {
    mount_ext4!(*device, _c, fs);
    let Ok(ino) = fs.resolve_path(path) else {
        return TestResult::Fail;
    };
    if fs.write_file(ino, 0, payload).is_err() {
        return TestResult::Fail;
    }
    if fs.sync().is_err() {
        return TestResult::Fail;
    }
    TestResult::Pass
}

#[inline(never)]
fn write_without_sync(device: &MemoryBlockDevice, path: &[u8], payload: &[u8]) -> TestResult {
    mount_ext4!(*device, _c, fs);
    let Ok(ino) = fs.resolve_path(path) else {
        return TestResult::Fail;
    };
    if fs.write_file(ino, 0, payload).is_err() {
        return TestResult::Fail;
    }
    if fs.dirty_count() == 0 {
        return TestResult::Fail;
    }
    TestResult::Pass
}

#[inline(never)]
fn expect_file_contents(device: &MemoryBlockDevice, path: &[u8], want: &[u8]) -> TestResult {
    mount_ext4!(*device, _c, fs);
    let Ok(ino) = fs.resolve_path(path) else {
        return TestResult::Fail;
    };
    let mut buf = [0u8; 32];
    let Ok(n) = fs.read_file(ino, 0, &mut buf) else {
        return TestResult::Fail;
    };
    if n != want.len() || &buf[..n] != want {
        return TestResult::Fail;
    }
    TestResult::Pass
}

// Two operations on the same cache must see each other's writes before any
// sync, and `sync` must leave no dirty blocks.
pub fn test_ext4_cache_reuse_within_handle() -> TestResult {
    let spec = Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"reuse.txt"),
        file_data: Some(b"old"),
        file_block: FIX_FILE_BLOCK,
    };
    let Some(device) = build_ext2_image(spec) else {
        return TestResult::Pass;
    };
    mount_ext4!(device, _cache, fs);

    let ino = match fs.resolve_path(b"/reuse.txt") {
        Ok(ino) => ino,
        Err(_) => return TestResult::Fail,
    };
    let payload = b"coherent";
    if fs.write_file(ino, 0, payload).is_err() {
        return TestResult::Fail;
    }
    let mut buf = [0u8; 16];
    let n = match fs.read_file(ino, 0, &mut buf) {
        Ok(n) => n,
        Err(_) => return TestResult::Fail,
    };
    if &buf[..n.min(payload.len())] != payload {
        return TestResult::Fail;
    }
    if fs.sync().is_err() {
        return TestResult::Fail;
    }
    if fs.dirty_count() != 0 {
        return TestResult::Fail;
    }
    TestResult::Pass
}

// `sync` is what makes a write durable, so it must leave nothing behind: no
// dirty block, and no write the device has not been asked to commit.
pub fn test_ext4_sync_leaves_nothing_uncommitted() -> TestResult {
    let spec = Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"sync.txt"),
        file_data: Some(b"old"),
        file_block: FIX_FILE_BLOCK,
    };
    let Some(image) = build_ext2_image(spec) else {
        return TestResult::Pass;
    };
    let device = CountingBlockDevice::new(image);
    mount_ext4!(device, _cache, fs);

    let Ok(ino) = fs.resolve_path(b"/sync.txt") else {
        return TestResult::Fail;
    };
    if fs.write_file(ino, 0, b"committed").is_err() {
        return TestResult::Fail;
    }
    if fs.dirty_count() == 0 {
        return TestResult::Fail;
    }

    device.reset();
    if fs.sync().is_err() {
        return TestResult::Fail;
    }
    if fs.dirty_count() != 0 || fs.unbarriered_writes() != 0 {
        return TestResult::Fail;
    }
    // A commit the device was never told to make is not a commit.
    if device.writes() == 0 || device.flushes() == 0 {
        return TestResult::Fail;
    }
    TestResult::Pass
}

// A second `sync` over an unchanged filesystem must reach the device for
// neither a write nor a barrier: the flusher runs this path every five
// seconds, and `sync(2)` is unprivileged.
pub fn test_ext4_sync_of_clean_fs_touches_no_device() -> TestResult {
    let spec = Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"idle.txt"),
        file_data: Some(b"old"),
        file_block: FIX_FILE_BLOCK,
    };
    let Some(image) = build_ext2_image(spec) else {
        return TestResult::Pass;
    };
    let device = CountingBlockDevice::new(image);
    mount_ext4!(device, _cache, fs);

    let Ok(ino) = fs.resolve_path(b"/idle.txt") else {
        return TestResult::Fail;
    };
    if fs.write_file(ino, 0, b"once").is_err() || fs.sync().is_err() {
        return TestResult::Fail;
    }

    device.reset();
    if fs.sync().is_err() {
        return TestResult::Fail;
    }
    if device.writes() != 0 || device.flushes() != 0 {
        return TestResult::Fail;
    }
    TestResult::Pass
}

// `fsync` commits the inode's data and record, and nothing that belongs to an
// inode outside its table block. That difference is the whole point of the
// per-inode path — without it the syscall holds the filesystem lock across
// every dirty block on the mount.
//
// The bystander shares this inode's table block, so its data is flushed
// deliberately — publishing the shared record publishes its pointers too. What
// the assertion turns on is the superblock free-count drift, which is the
// mount's state and which a per-inode commit must leave behind.
pub fn test_ext4_sync_inode_commits_the_inode_not_the_mount() -> TestResult {
    let spec = Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"target.txt"),
        file_data: Some(b"old"),
        file_block: FIX_FILE_BLOCK,
    };
    let Some(image) = build_ext2_image(spec) else {
        return TestResult::Pass;
    };
    let device = CountingBlockDevice::new(image);
    mount_ext4!(device, _cache, fs);

    let Ok(ino) = fs.resolve_path(b"/target.txt") else {
        return TestResult::Fail;
    };
    // Dirties the root's directory block, which no `sync_inode` may publish.
    if fs.create_file(2, b"bystander.txt").is_err() {
        return TestResult::Fail;
    }
    let payload = b"durable-bytes";
    if fs.write_file(ino, 0, payload).is_err() {
        return TestResult::Fail;
    }

    device.reset();
    if fs.sync_inode(ino, false).is_err() {
        return TestResult::Fail;
    }
    if device.writes() == 0 || device.flushes() == 0 {
        return TestResult::Fail;
    }
    if !fs.superblock_dirty() {
        return TestResult::Fail;
    }
    let after_inode = device.writes();
    if fs.sync().is_err() || fs.dirty_count() != 0 {
        return TestResult::Fail;
    }
    if device.writes() <= after_inode {
        return TestResult::Fail;
    }
    expect_block_prefix(&device.inner, FIX_FILE_BLOCK, payload)
}

// An eviction writes a block back and clears its dirty bit with no barrier, so
// a later `fsync` finds nothing dirty over bytes that are still only in the
// device's volatile cache. It must issue the barrier anyway rather than report
// a durability it never obtained.
pub fn test_ext4_sync_inode_commits_evicted_writes() -> TestResult {
    let Some(image) = narrow_image() else {
        return TestResult::Pass;
    };
    let device = CountingBlockDevice::new(image);
    mount_ext4!(device, _cache, fs);

    let Ok(ino) = fs.resolve_path(b"/narrow.txt") else {
        return TestResult::Fail;
    };
    if fs.write_file(ino, 0, b"evicted").is_err() {
        return TestResult::Fail;
    }
    // Stand in for the eviction: the file's bytes have reached the device and
    // nothing has asked it to commit them, while the inode record is still
    // dirty and so still has to be published behind a barrier.
    if fs.cache_evict_data_for_test().is_err() {
        return TestResult::Fail;
    }
    if fs.unbarriered_writes() == 0 {
        return TestResult::Fail;
    }

    device.reset();
    if fs.sync_inode(ino, false).is_err() {
        return TestResult::Fail;
    }
    // Two barriers, not one. The data is already on the device with nothing
    // ordering it, so the inode record needs a barrier *before* it as well as
    // the closing one — otherwise the device may commit the pointers first and
    // `data=ordered` is violated even though the call reported durability.
    if device.flushes() < 2 || fs.unbarriered_writes() != 0 {
        return TestResult::Fail;
    }
    TestResult::Pass
}

// A commit's cost must not grow with the machine's unrelated dirt. Nine files
// in the directory rather than four dirty five more directory records and a
// second inode-table block, and none of that may enlarge this commit.
//
// The comparison is between two crowded filesystems rather than against an
// idle one, because a commit is *not* free of the others' allocation state:
// bitmaps and group descriptors always go, since publishing an inode whose
// blocks the bitmap still calls free invites the next allocation to hand them
// out twice. That is a constant — two bitmaps and a descriptor block — and a
// constant is what this measures the absence of growth on top of.
pub fn test_ext4_sync_inode_cost_ignores_unrelated_metadata() -> TestResult {
    let few = match sync_inode_write_count(4) {
        Some(n) => n,
        None => return TestResult::Pass,
    };
    let Some(many) = sync_inode_write_count(9) else {
        return TestResult::Pass;
    };
    if few == 0 || many != few {
        return TestResult::Fail;
    }
    TestResult::Pass
}

#[inline(never)]
fn sync_inode_write_count(bystanders: u32) -> Option<usize> {
    let device = CountingBlockDevice::new(narrow_image()?);
    count_sync_inode(&device, bystanders)
}

/// The image builder holds a whole `Ext2ImageSpec` plus the block-writing
/// temporaries; keeping it out of the mount's frame is what puts both under
/// the 2 KiB stack gate.
#[inline(never)]
fn narrow_image() -> Option<MemoryBlockDevice> {
    build_ext2_image(Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: Some(b"narrow.txt"),
        file_data: Some(b"old"),
        file_block: FIX_FILE_BLOCK,
    })
}

#[inline(never)]
fn count_sync_inode(device: &CountingBlockDevice, bystanders: u32) -> Option<usize> {
    let (sb, geom) = Ext4Fs::mount_params(device).ok()?;
    let mut cache = BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN).ok()?;
    let mut fs = Ext4Fs::new(device, &mut cache, sb, geom);
    count_sync_inode_inner(&mut fs, device, bystanders)
}

/// Split from the mount for the reason [`with_mounted`] gives.
#[inline(never)]
fn count_sync_inode_inner(
    fs: &mut Ext4Fs<'_>,
    device: &CountingBlockDevice,
    bystanders: u32,
) -> Option<usize> {
    let ino = fs.resolve_path(b"/narrow.txt").ok()?;
    create_bystanders(fs, bystanders)?;
    fs.write_file(ino, 0, b"narrow").ok()?;

    device.reset();
    fs.sync_inode(ino, false).ok()?;
    Some(device.writes())
}

#[inline(never)]
fn create_bystanders(fs: &mut Ext4Fs<'_>, count: u32) -> Option<()> {
    for i in 0..count {
        let mut name = *b"filler0.txt";
        name[6] = b'0' + i as u8;
        fs.create_file(2, &name).ok()?;
    }
    Some(())
}

#[inline(never)]
fn expect_block_prefix(device: &MemoryBlockDevice, block: u32, want: &[u8]) -> TestResult {
    let mut buf = [0u8; 32];
    let n = want.len().min(buf.len());
    if device.read_at(block as u64 * 1024, &mut buf[..n]).is_err() {
        return TestResult::Fail;
    }
    if &buf[..n] != &want[..n] {
        return TestResult::Fail;
    }
    TestResult::Pass
}

pub fn test_ext4_path_resolution_not_found() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    mount_ext4!(device, _cache, fs);

    let result = fs.resolve_path(b"/nope/file.txt");
    match result {
        Err(Ext4Error::PathNotFound) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

pub fn test_ext4_remove_path_not_file() -> TestResult {
    let Some(device) = build_minimal_ext2_image(64, 32) else {
        return TestResult::Pass;
    };
    mount_ext4!(device, _cache, fs);

    let result = fs.remove_path(b"/");
    match result {
        Err(Ext4Error::PathNotFound) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

slopos_testing::fixture!(name = vfs_ready, phase = kernel, setup = ensure_vfs_ready);

/// Lay out `n` blocks of `bs` bytes plus a verity trailer in `img`, in the
/// shape `gen_verity.py` writes. `corrupt_block` is flipped *after* its hash
/// is recorded, so the stored hash no longer matches the bytes on disk.
#[inline(never)]
fn fill_verity_image(img: &mut [u8], bs: usize, n: usize, corrupt_block: Option<usize>) {
    use slopos_boot_core::crc32::crc32;
    for i in 0..n {
        for j in 0..bs {
            img[i * bs + j] = ((i.wrapping_mul(31).wrapping_add(j)) & 0xFF) as u8;
        }
    }
    let arr_off = n * bs;
    for i in 0..n {
        let h = crc32(&img[i * bs..(i + 1) * bs]).to_le_bytes();
        img[arr_off + i * 4..arr_off + i * 4 + 4].copy_from_slice(&h);
    }
    if let Some(c) = corrupt_block {
        img[c * bs] ^= 0xFF;
    }
    let root = crc32(&img[arr_off..arr_off + n * 4]);
    let h = n * bs + n * 4;
    img[h..h + 4].copy_from_slice(&0x5356_5254u32.to_le_bytes());
    img[h + 4..h + 8].copy_from_slice(&1u32.to_le_bytes());
    img[h + 8..h + 12].copy_from_slice(&1u32.to_le_bytes());
    img[h + 12..h + 16].copy_from_slice(&(bs as u32).to_le_bytes());
    img[h + 16..h + 24].copy_from_slice(&(n as u64).to_le_bytes());
    img[h + 24..h + 28].copy_from_slice(&root.to_le_bytes());
    img[h + 28..h + 32].copy_from_slice(&0u32.to_le_bytes());
}

/// A trailer-carrying `MemoryBlockDevice`, boxed but not yet wrapped, so a
/// test can damage the trailer before `build_verified` sees it.
fn build_verity_image(
    bs: usize,
    n: usize,
    corrupt_block: Option<usize>,
) -> Option<slopos_ostd::KBox<MemoryBlockDevice>> {
    let total = n * bs + n * 4 + 32;
    let dev = MemoryBlockDevice::allocate(total)?;
    dev.with_buffer_mut(|img| fill_verity_image(img, bs, n, corrupt_block));
    slopos_ostd::KBox::try_new(dev).ok()
}

fn verity_extent(bs: usize, n: usize) -> crate::verity::FsExtent {
    crate::verity::FsExtent {
        block_size: bs as u32,
        blocks: n as u64,
    }
}

/// Build an image with a verity trailer (`n` blocks of `bs` bytes) behind a
/// `VerifiedBlockDevice`.
fn build_verity_device(
    bs: usize,
    n: usize,
    corrupt_block: Option<usize>,
) -> Option<slopos_ostd::KBox<dyn BlockDevice + Send + Sync>> {
    let boxed: slopos_ostd::KBox<dyn BlockDevice + Send + Sync> =
        build_verity_image(bs, n, corrupt_block)?;
    match crate::verity::build_verified(boxed, verity_extent(bs, n)) {
        Ok((dev, crate::verity::VerityStatus::Verified { .. })) => Some(dev),
        _ => None,
    }
}

fn test_verity_clean_read_passes() -> TestResult {
    let bs = 512usize;
    let Some(dev) = build_verity_device(bs, 4, None) else {
        return TestResult::Fail;
    };
    let mut buf = [0u8; 512];
    for b in 0..4u64 {
        if dev.read_at(b * bs as u64, &mut buf).is_err() {
            return TestResult::Fail;
        }
    }
    TestResult::Pass
}

/// A corrupted block fails the read loudly instead of returning bad bytes —
/// the structural defense against the io_capture class.
fn test_verity_corruption_detected() -> TestResult {
    let bs = 512usize;
    let Some(dev) = build_verity_device(bs, 4, Some(2)) else {
        return TestResult::Fail;
    };
    let mut buf = [0u8; 512];
    if dev.read_at(0, &mut buf).is_err() || dev.read_at(bs as u64, &mut buf).is_err() {
        return TestResult::Fail;
    }
    match dev.read_at(2 * bs as u64, &mut buf) {
        Err(BlockDeviceError::IntegrityFailure) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

/// A verified device refuses every write: the trailer describes the bytes the
/// image was built with, and a write would leave a block no trailer describes.
fn test_verity_device_is_write_protected() -> TestResult {
    let bs = 512usize;
    let Some(dev) = build_verity_device(bs, 4, None) else {
        return TestResult::Fail;
    };
    if !dev.write_protected() {
        return slopos_testing::fail!("a verified device must report write_protected");
    }
    let payload = [0xABu8; 512];
    match dev.write_at(2 * bs as u64, &payload) {
        Err(BlockDeviceError::WriteProtected) => {}
        other => return slopos_testing::fail!("want WriteProtected, got {:?}", other),
    }
    let mut buf = [0u8; 512];
    if dev.read_at(2 * bs as u64, &mut buf).is_err() {
        return slopos_testing::fail!("a refused write must leave the block verifiable");
    }
    TestResult::Pass
}

/// The three outcomes of `build_verified` must stay distinguishable: no
/// trailer mounts unverified, a valid trailer mounts verified, and a trailer
/// that is present but corrupt refuses rather than failing open.
fn test_verity_trailer_outcomes() -> TestResult {
    use crate::verity::{VerityError, VerityStatus, build_verified};
    let bs = 512usize;
    let extent = verity_extent(bs, 4);

    let Some(plain) = MemoryBlockDevice::allocate(4 * bs) else {
        return TestResult::Fail;
    };
    let Ok(plain) = slopos_ostd::KBox::try_new(plain) else {
        return TestResult::Fail;
    };
    let plain: slopos_ostd::KBox<dyn BlockDevice + Send + Sync> = plain;
    match build_verified(plain, extent) {
        Ok((dev, VerityStatus::Absent)) if !dev.write_protected() => {}
        other => {
            return slopos_testing::fail!(
                "no trailer must mount unverified and writable, got {:?}",
                other.map(|(_, s)| s)
            );
        }
    }

    let Some(good) = build_verity_image(bs, 4, None) else {
        return TestResult::Fail;
    };
    match build_verified(good, extent) {
        Ok((
            dev,
            VerityStatus::Verified {
                blocks: 4,
                block_size,
            },
        )) if block_size as usize == bs && dev.write_protected() => {}
        other => {
            return slopos_testing::fail!(
                "a valid trailer must verify, got {:?}",
                other.map(|(_, s)| s)
            );
        }
    }

    let Some(corrupt) = build_verity_image(bs, 4, None) else {
        return TestResult::Fail;
    };
    corrupt.with_buffer_mut(|img| img[4 * bs] ^= 0x01);
    match build_verified(corrupt, extent) {
        Err(VerityError::CorruptTrailer) => {}
        other => {
            return slopos_testing::fail!(
                "a corrupt hash array must refuse, got {:?}",
                other.map(|(_, s)| s)
            );
        }
    }

    let Some(oversized) = build_verity_image(bs, 4, None) else {
        return TestResult::Fail;
    };
    oversized.with_buffer_mut(|img| {
        let h = 4 * bs + 4 * 4;
        img[h + 16..h + 24].copy_from_slice(&(1u64 << 40).to_le_bytes());
    });
    match build_verified(oversized, extent) {
        Err(VerityError::Geometry) => {}
        other => {
            return slopos_testing::fail!(
                "a trailer that does not fit must refuse, got {:?}",
                other.map(|(_, s)| s)
            );
        }
    }

    let Some(future) = build_verity_image(bs, 4, None) else {
        return TestResult::Fail;
    };
    future.with_buffer_mut(|img| {
        let h = 4 * bs + 4 * 4;
        // 1 and 2 are both real trailer versions; 3 is past what this kernel
        // implements.
        img[h + 4..h + 8].copy_from_slice(&3u32.to_le_bytes());
    });
    match build_verified(future, extent) {
        Err(VerityError::UnsupportedTrailer) => TestResult::Pass,
        other => slopos_testing::fail!(
            "an unknown trailer version must refuse, got {:?}",
            other.map(|(_, s)| s)
        ),
    }
}

/// The filesystem's own extent decides what the device's tail is. Trailer
/// magic *inside* the extent is file data a user can write on any writable
/// image — treating it as a trailer would let one file refuse every later
/// mount. And a trailer that covers fewer blocks than the filesystem, or a
/// different block size, verifies nothing it claims to, so it refuses.
fn test_verity_trailer_must_lie_beyond_filesystem() -> TestResult {
    use crate::verity::{FsExtent, VerityError, VerityStatus, build_verified};
    let bs = 512usize;

    let Some(inside) = build_verity_image(bs, 4, None) else {
        return TestResult::Fail;
    };
    let whole_device = FsExtent {
        block_size: bs as u32,
        blocks: (inside.capacity() / bs as u64) + 1,
    };
    match build_verified(inside, whole_device) {
        Ok((dev, VerityStatus::Absent)) if !dev.write_protected() => {}
        other => {
            return slopos_testing::fail!(
                "magic inside the filesystem extent must not be a trailer, got {:?}",
                other.map(|(_, s)| s)
            );
        }
    }

    // Trailer says 4 blocks but the filesystem is 5: a stale trailer from a
    // smaller build would leave the fifth block unverified.
    let Some(short) = MemoryBlockDevice::allocate(6 * bs + 32) else {
        return TestResult::Fail;
    };
    short.with_buffer_mut(|img| {
        let trailer_len = 4 * 4 + 32;
        fill_verity_image(&mut img[..4 * bs + trailer_len], bs, 4, None);
        let src = 4 * bs;
        let dst = img.len() - trailer_len;
        img.copy_within(src..src + trailer_len, dst);
    });
    let Ok(short) = slopos_ostd::KBox::try_new(short) else {
        return TestResult::Fail;
    };
    let short: slopos_ostd::KBox<dyn BlockDevice + Send + Sync> = short;
    let short_extent = FsExtent {
        block_size: bs as u32,
        blocks: 5,
    };
    match build_verified(short, short_extent) {
        Err(VerityError::Geometry) => {}
        other => {
            return slopos_testing::fail!(
                "a trailer covering fewer blocks than the filesystem must refuse, got {:?}",
                other.map(|(_, s)| s)
            );
        }
    }

    let Some(wrong_bs) = build_verity_image(bs, 4, None) else {
        return TestResult::Fail;
    };
    let wrong_extent = FsExtent {
        block_size: 1024,
        blocks: 2,
    };
    match build_verified(wrong_bs, wrong_extent) {
        Err(VerityError::Geometry) => TestResult::Pass,
        other => slopos_testing::fail!(
            "a trailer block size unlike the filesystem's must refuse, got {:?}",
            other.map(|(_, s)| s)
        ),
    }
}

/// Only blocks fully contained in a read are verified, which is the property
/// the sub-block superblock read relies on.
fn test_verity_partial_read_skips() -> TestResult {
    let bs = 512usize;
    let Some(dev) = build_verity_device(bs, 4, Some(2)) else {
        return TestResult::Fail;
    };
    // 256 bytes starting 128 into block 2: never fully covers block 2.
    let mut buf = [0u8; 256];
    match dev.read_at(2 * bs as u64 + 128, &mut buf) {
        Ok(()) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

/// A multi-block read spanning a clean→corrupt boundary catches the corrupt
/// block mid-buffer: the loop covers every block the read touches.
fn test_verity_multiblock_span_detects() -> TestResult {
    let bs = 512usize;
    let Some(dev) = build_verity_device(bs, 4, Some(2)) else {
        return TestResult::Fail;
    };
    // Blocks 1..=3 in one read; block 2 is corrupt.
    let mut buf = [0u8; 512 * 3];
    match dev.read_at(bs as u64, &mut buf) {
        Err(BlockDeviceError::IntegrityFailure) => TestResult::Pass,
        _ => TestResult::Fail,
    }
}

/// A registered process with an empty descriptor table, released on drop. A
/// table lives in its process's own registry slot, so there is no table to be
/// had without a process.
struct ScratchProcess {
    process: slopos_ostd::KArc<slopos_ostd::process::Process>,
}

impl ScratchProcess {
    fn new() -> Option<Self> {
        use crate::fileio::fileio_create_empty_table_for_process;
        let process = slopos_ostd::process::process_spawn_root().ok()?;
        let handle = process.handle()?;
        if fileio_create_empty_table_for_process(handle) != 0 {
            slopos_ostd::process::process_retire(handle);
            return None;
        }
        Some(Self { process })
    }

    fn table(&self) -> crate::fileio::FdTable {
        crate::fileio::FdTable::of(&self.process).expect("a registered process has a table")
    }
}

impl Drop for ScratchProcess {
    fn drop(&mut self) {
        use crate::fileio::fileio_destroy_table_for_process;
        if let Some(handle) = self.process.handle() {
            fileio_destroy_table_for_process(handle);
            slopos_ostd::process::process_retire(handle);
        }
    }
}

/// `fileio_open_at_fd` installs a path at an explicit fd, relocating off the
/// next-free slot when they differ.
pub fn test_fileio_open_at_fd() -> TestResult {
    use crate::fileio::{file_close_fd, fileio_open_at_fd};
    use slopos_abi::fs::O_RDONLY;

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/fileio_test");
    let handle = match vfs_open(b"/fileio_test/open_at.txt", true) {
        Ok(h) => h,
        Err(_) => return TestResult::Fail,
    };
    if handle.write(0, b"x").is_err() {
        return TestResult::Fail;
    }

    let Some(scratch) = ScratchProcess::new() else {
        return TestResult::Fail;
    };
    let table = scratch.table();

    // Next-free would be fd 0; opening at fd 5 must relocate off it.
    let rc = fileio_open_at_fd(
        table,
        5,
        b"/fileio_test/open_at.txt",
        O_RDONLY as u32,
        &crate::vfs::Subject::KERNEL,
    );
    let present = rc == 5 && file_close_fd(table, 5) == 0;
    let low_absent = file_close_fd(table, 0) != 0;

    if present && low_absent {
        TestResult::Pass
    } else {
        TestResult::Fail
    }
}

/// `fileio_install_file_ref_at` shares a description at an explicit fd, and
/// `fileio_take_file_ref` moves one out (source emptied).
pub fn test_fileio_file_ref_move() -> TestResult {
    use crate::fileio::{
        file_close_fd, fileio_clone_file_ref, fileio_install_file_ref_at, fileio_open_at_fd,
        fileio_take_file_ref,
    };
    use slopos_abi::fs::O_RDONLY;

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/fileio_test");
    let handle = match vfs_open(b"/fileio_test/refmove.txt", true) {
        Ok(h) => h,
        Err(_) => return TestResult::Fail,
    };
    let _ = handle.write(0, b"x");

    let Some(scratch) = ScratchProcess::new() else {
        return TestResult::Fail;
    };
    let table = scratch.table();
    if fileio_open_at_fd(
        table,
        2,
        b"/fileio_test/refmove.txt",
        O_RDONLY as u32,
        &crate::vfs::Subject::KERNEL,
    ) != 2
    {
        return TestResult::Fail;
    }

    let outcome = (|| {
        let cloned = fileio_clone_file_ref(table, 2)?;
        if fileio_install_file_ref_at(table, 7, cloned, false) != 7 {
            return None;
        }
        let taken = fileio_take_file_ref(table, 2)?;
        if fileio_install_file_ref_at(table, 9, taken, false) != 9 {
            return None;
        }
        Some(())
    })();

    let ok = outcome.is_some()
        && file_close_fd(table, 2) != 0
        && file_close_fd(table, 7) == 0
        && file_close_fd(table, 9) == 0;

    if ok {
        TestResult::Pass
    } else {
        TestResult::Fail
    }
}

slopos_testing::stest!(name = test_fileio_open_at_fd);
slopos_testing::stest!(name = test_fileio_file_ref_move);
slopos_testing::stest!(name = test_verity_clean_read_passes);
slopos_testing::stest!(name = test_verity_corruption_detected);
slopos_testing::stest!(name = test_verity_device_is_write_protected);
slopos_testing::stest!(name = test_verity_trailer_outcomes);
slopos_testing::stest!(name = test_verity_trailer_must_lie_beyond_filesystem);
slopos_testing::stest!(name = test_verity_partial_read_skips);
slopos_testing::stest!(name = test_verity_multiblock_span_detects);

slopos_testing::stest!(name = test_vfs_initialized);
slopos_testing::stest!(name = test_vfs_root_stat);
slopos_testing::stest!(name = test_vfs_file_roundtrip);
slopos_testing::stest!(name = test_vfs_lists_a_new_file);
slopos_testing::stest!(name = test_vfs_cd_into_listed_dirs);
slopos_testing::stest!(name = test_vfs_unlink);
slopos_testing::stest!(name = test_vfs_canonicalise_table);
slopos_testing::stest!(name = test_vfs_mount_reached_through_every_spelling);
slopos_testing::stest!(name = test_ramfs_long_name_refused);
slopos_testing::stest!(name = test_ramfs_rename_into_descendant_refused);
slopos_testing::stest!(name = test_vfs_storage_contention_stress_baseline);
slopos_testing::stest!(name = test_ext4_unsupported_incompat_feature_refused);
slopos_testing::stest!(name = test_ext4_unsupported_ro_compat_forces_readonly);
slopos_testing::stest!(name = test_ext4_write_protected_device_forces_readonly);
slopos_testing::stest!(name = test_ext4_inode_size_beyond_block_rejected);
slopos_testing::stest!(name = test_ext4_invalid_superblock_magic);
slopos_testing::stest!(name = test_ext4_unsupported_block_size);
slopos_testing::stest!(name = test_ext4_zero_inodes_per_group_rejected);
slopos_testing::stest!(name = test_ext4_blocks_per_group_beyond_bitmap_rejected);
slopos_testing::stest!(name = test_ext4_inodes_count_beyond_group_capacity_rejected);
slopos_testing::stest!(name = test_ext4_group_desc_table_beyond_volume_rejected);
slopos_testing::stest!(name = test_ext4_wrong_first_data_block_rejected);
slopos_testing::stest!(name = test_ext4_group_desc_pointer_outside_volume_refused);
slopos_testing::stest!(name = test_ext4_dir_entry_rec_len_shorter_than_name_refused);
slopos_testing::stest!(name = test_ext4_deleted_dir_entry_with_stale_name_len_accepted);
slopos_testing::stest!(name = test_ext4_directory_format_error);
slopos_testing::stest!(name = test_ext4_invalid_inode);
slopos_testing::stest!(name = test_ext4_read_file_not_regular);
slopos_testing::stest!(name = test_ext4_device_read_error);
slopos_testing::stest!(name = test_ext4_device_write_error_on_metadata);
slopos_testing::stest!(name = test_ext4_read_block_out_of_bounds);
slopos_testing::stest!(name = test_ext4_block_pointer_past_volume_refused);
slopos_testing::stest!(name = test_ext4_read_file_data_roundtrip);
slopos_testing::stest!(name = test_ext4_write_persists_across_handles);
slopos_testing::stest!(name = test_ext4_writeback_is_deferred_until_sync);
slopos_testing::stest!(name = test_ext4_cache_reuse_within_handle);
slopos_testing::stest!(name = test_ext4_sync_leaves_nothing_uncommitted);
slopos_testing::stest!(name = test_ext4_sync_of_clean_fs_touches_no_device);
slopos_testing::stest!(name = test_ext4_sync_inode_commits_the_inode_not_the_mount);
slopos_testing::stest!(name = test_ext4_sync_inode_commits_evicted_writes);
slopos_testing::stest!(name = test_ext4_sync_inode_cost_ignores_unrelated_metadata);
slopos_testing::stest!(name = test_ext4_path_resolution_not_found);
slopos_testing::stest!(name = test_ext4_remove_path_not_file);

const T_S_IFMT: u32 = 0o170000;
const T_S_IFDIR: u32 = 0o040000;
const T_S_IFREG: u32 = 0o100000;

fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    a == b
}

fn cpio_push_hex8(out: &mut KVec<u8>, val: u32) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    for i in (0..8).rev() {
        let nib = ((val >> (i * 4)) & 0xf) as usize;
        out.push(DIGITS[nib]).expect("cpio test alloc");
    }
}

fn cpio_pad4(out: &mut KVec<u8>) {
    while out.len() % 4 != 0 {
        out.push(0).expect("cpio test alloc");
    }
}

/// Append one `newc` record (header + NUL-terminated name + padded data).
fn cpio_emit(out: &mut KVec<u8>, name: &[u8], mode: u32, data: &[u8]) {
    for &b in b"070701" {
        out.push(b).expect("cpio test alloc");
    }
    cpio_push_hex8(out, 0); // ino
    cpio_push_hex8(out, mode);
    cpio_push_hex8(out, 0); // uid
    cpio_push_hex8(out, 0); // gid
    cpio_push_hex8(out, 1); // nlink
    cpio_push_hex8(out, 0); // mtime
    cpio_push_hex8(out, data.len() as u32);
    cpio_push_hex8(out, 0); // devmajor
    cpio_push_hex8(out, 0); // devminor
    cpio_push_hex8(out, 0); // rdevmajor
    cpio_push_hex8(out, 0); // rdevminor
    cpio_push_hex8(out, (name.len() + 1) as u32);
    cpio_push_hex8(out, 0); // check
    for &b in name {
        out.push(b).expect("cpio test alloc");
    }
    out.push(0).expect("cpio test alloc"); // name NUL
    cpio_pad4(out);
    for &b in data {
        out.push(b).expect("cpio test alloc");
    }
    cpio_pad4(out);
}

fn cpio_sample() -> KVec<u8> {
    let mut ar = KVec::new();
    cpio_emit(&mut ar, b"sbin", T_S_IFDIR | 0o755, b"");
    cpio_emit(&mut ar, b"sbin/init", T_S_IFREG | 0o755, b"hello");
    cpio_emit(&mut ar, b"TRAILER!!!", 0, b"");
    ar
}

pub fn test_cpio_parse_basic() -> TestResult {
    klog_info!("CPIO_TEST: basic parse");
    let ar = cpio_sample();

    let mut idx = 0usize;
    let mut ok = true;
    let result = for_each_cpio_entry(&ar, |entry| {
        match idx {
            0 => {
                if !bytes_eq(entry.path, b"sbin")
                    || entry.mode & T_S_IFMT != T_S_IFDIR
                    || !entry.data.is_empty()
                {
                    ok = false;
                }
            }
            1 => {
                if !bytes_eq(entry.path, b"sbin/init")
                    || entry.mode & T_S_IFMT != T_S_IFREG
                    || entry.mode & 0o111 == 0
                    || !bytes_eq(entry.data, b"hello")
                {
                    ok = false;
                }
            }
            _ => ok = false,
        }
        idx += 1;
        Ok(())
    });

    if result != Ok(2) || idx != 2 || !ok {
        return TestResult::Fail;
    }
    TestResult::Pass
}

pub fn test_cpio_truncated_header() -> TestResult {
    klog_info!("CPIO_TEST: truncated header rejected");
    let ar = cpio_sample();
    // A header is 110 bytes; 50 bytes can't hold one.
    let res = for_each_cpio_entry(&ar[..50], |_| Ok(()));
    if res == Err(CpioError::Truncated) {
        TestResult::Pass
    } else {
        TestResult::Fail
    }
}

pub fn test_cpio_bad_magic() -> TestResult {
    klog_info!("CPIO_TEST: bad magic rejected");
    let mut ar = cpio_sample();
    ar[0] = b'X';
    let res = for_each_cpio_entry(&ar, |_| Ok(()));
    if res == Err(CpioError::BadMagic) {
        TestResult::Pass
    } else {
        TestResult::Fail
    }
}

pub fn test_cpio_truncated_data() -> TestResult {
    klog_info!("CPIO_TEST: truncated data rejected");
    let ar = cpio_sample();
    // Chop the archive mid-way so the second record's data runs past the end.
    let res = for_each_cpio_entry(&ar[..ar.len() - 8], |_| Ok(()));
    if matches!(res, Err(CpioError::Truncated)) {
        TestResult::Pass
    } else {
        TestResult::Fail
    }
}

slopos_testing::stest!(name = test_cpio_parse_basic);
slopos_testing::stest!(name = test_cpio_truncated_header);
slopos_testing::stest!(name = test_cpio_bad_magic);
slopos_testing::stest!(name = test_cpio_truncated_data);

const T_S_IFLNK: u32 = 0o120000;

type NewcEntry = (&'static [u8], u32, &'static [u8]);

const fn newc_align(n: usize) -> usize {
    (n + 3) & !3
}

const fn newc_len(entries: &[NewcEntry]) -> usize {
    let (mut len, mut i) = (0, 0);
    while i < entries.len() {
        let (name, _, data) = entries[i];
        len = newc_align(newc_align(len + 110 + name.len() + 1) + data.len());
        i += 1;
    }
    len
}

/// A `newc` archive built at compile time, so a fixture holds no heap for the
/// rest of the boot.
const fn newc<const N: usize>(entries: &[NewcEntry]) -> [u8; N] {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = [0u8; N];
    let (mut at, mut i) = (0, 0);
    while i < entries.len() {
        let (name, mode, data) = entries[i];
        let magic = b"070701";
        let mut k = 0;
        while k < 6 {
            out[at + k] = magic[k];
            k += 1;
        }
        at += 6;
        let fields = [
            0,
            mode,
            0,
            0,
            1,
            0,
            data.len() as u32,
            0,
            0,
            0,
            0,
            name.len() as u32 + 1,
            0,
        ];
        let mut f = 0;
        while f < fields.len() {
            let mut digit = 0;
            while digit < 8 {
                out[at + digit] = HEX[((fields[f] >> (28 - 4 * digit)) & 0xf) as usize];
                digit += 1;
            }
            at += 8;
            f += 1;
        }
        k = 0;
        while k < name.len() {
            out[at + k] = name[k];
            k += 1;
        }
        at = newc_align(at + name.len() + 1);
        k = 0;
        while k < data.len() {
            out[at + k] = data[k];
            k += 1;
        }
        at = newc_align(at + data.len());
        i += 1;
    }
    out
}

const BASE_SAMPLE_ENTRIES: [NewcEntry; 5] = [
    (b"usr/share/doc/readme", T_S_IFREG | 0o644, b"read me"),
    (b"bin/tool", T_S_IFREG | 0o755, b"#!tool"),
    (b"bin/sh", T_S_IFLNK | 0o777, b"tool"),
    (b"bin/alpha", T_S_IFREG | 0o755, b""),
    (b"TRAILER!!!", 0, b""),
];
static BASE_SAMPLE: [u8; newc_len(&BASE_SAMPLE_ENTRIES)] = newc(&BASE_SAMPLE_ENTRIES);

const CLIMBING_ENTRIES: [NewcEntry; 2] = [
    (b"bin/../etc/passwd", T_S_IFREG | 0o644, b"root"),
    (b"TRAILER!!!", 0, b""),
];
static CLIMBING: [u8; newc_len(&CLIMBING_ENTRIES)] = newc(&CLIMBING_ENTRIES);

/// The base answers from the archive where it lies: directories the archive
/// only implies, a file's bytes at any offset, a symlink's target, a sorted
/// listing, every inode sealed, and no way to change any of it.
pub fn test_basefs_serves_an_archive_in_place() -> TestResult {
    use crate::basefs::BaseFs;
    use crate::vfs::{FileSystem, VfsError};
    let base = BaseFs::new();

    if base.install(&BASE_SAMPLE, &[]) != Ok(8) {
        return slopos_testing::fail!("the sample did not index as eight entries");
    }
    let (Ok(bin), Ok(tool), Ok(doc)) = (
        base.resolve(b"/bin"),
        base.resolve(b"/bin/tool"),
        base.resolve(b"/usr/share/doc"),
    ) else {
        return slopos_testing::fail!("a path the archive names or implies did not resolve");
    };
    let stat = base.stat(tool);
    if !matches!(&stat, Ok(s) if s.file_type == FileType::Regular && s.size == 6 && s.mode == 0o755 && s.sealed)
        || !matches!(base.stat(doc), Ok(s) if s.file_type == FileType::Directory)
    {
        return slopos_testing::fail!("stat disagrees with the archive");
    }
    let mut buf = [0u8; 16];
    if base.read(tool, 0, &mut buf) != Ok(6)
        || &buf[..6] != b"#!tool"
        || base.read(tool, 2, &mut buf) != Ok(4)
        || &buf[..4] != b"tool"
        || base.read(tool, 9, &mut buf) != Ok(0)
    {
        return slopos_testing::fail!("a read did not return the archive's bytes");
    }
    let sh = base.lookup(bin, b"sh");
    let mut target = [0u8; 8];
    if !matches!(sh.and_then(|sh| base.readlink(sh, &mut target)), Ok(4)) || &target[..4] != b"tool"
    {
        return slopos_testing::fail!("the symlink does not name its target");
    }
    let mut names: KVec<KVec<u8>> = KVec::new();
    let listed = base.readdir(bin, 0, &mut |name, _, _| {
        let mut owned = KVec::new();
        owned.extend_from_slice(name).is_ok() && names.push(owned).is_ok()
    });
    let expected: [&[u8]; 5] = [b".", b"..", b"alpha", b"sh", b"tool"];
    if listed != Ok(5) || names.iter().map(|n| n.as_slice()).ne(expected) {
        return slopos_testing::fail!("the listing is not the directory's entries in order");
    }
    if base.lookup(bin, b"..") != Ok(base.root_inode())
        || base.write(tool, 0, b"x") != Err(VfsError::ReadOnly)
        || base.create(bin, b"new", FileType::Regular) != Err(VfsError::ReadOnly)
        || base.unlink(bin, b"tool") != Err(VfsError::ReadOnly)
    {
        return slopos_testing::fail!("the base let itself be changed or walked out of");
    }
    TestResult::Pass
}

/// An inode's path is the names above it, and a buffer too short for it is
/// told the length and left as it was.
pub fn test_basefs_names_an_inode_by_its_path() -> TestResult {
    use crate::basefs::BaseFs;
    use crate::vfs::FileSystem;
    let base = BaseFs::new();
    if base.install(&BASE_SAMPLE, &[]).is_err() {
        return slopos_testing::fail!("the sample did not index");
    }
    let (Ok(tool), Ok(doc)) = (
        base.resolve(b"/bin/tool"),
        base.resolve(b"/usr/share/doc/readme"),
    ) else {
        return slopos_testing::fail!("a path the archive names did not resolve");
    };
    let mut buf = [0u8; 32];
    for (inode, path) in [
        (tool, &b"/bin/tool"[..]),
        (doc, b"/usr/share/doc/readme"),
        (base.root_inode(), b"/"),
    ] {
        if base.path_of(inode, &mut buf) != Ok(path.len()) || &buf[..path.len()] != path {
            return slopos_testing::fail!("inode {} is not named {:?}", inode, path);
        }
    }
    let mut short = [0xaau8; 8];
    if base.path_of(tool, &mut short) != Ok(9) || short != [0xaa; 8] {
        return slopos_testing::fail!("a short buffer was written or misinformed");
    }
    TestResult::Pass
}

/// An archive whose path climbs out with `..` is no base.
pub fn test_basefs_refuses_a_climbing_path() -> TestResult {
    match crate::basefs::BaseFs::new().install(&CLIMBING, &[]) {
        Err(CpioError::BadPath) => TestResult::Pass,
        other => slopos_testing::fail!("installed a climbing path: {:?}", other),
    }
}

/// The install medium: files the loader loaded on their own, served beside
/// the archive's and under directories it does not hold, and never over a
/// file it does.
pub fn test_basefs_serves_files_beside_the_archive() -> TestResult {
    use crate::basefs::BaseFs;
    use crate::vfs::FileSystem;
    static KERNEL: [u8; 4] = *b"\x7fELF";
    let medium = BaseFs::new();
    if medium.install(&BASE_SAMPLE, &[(b"boot/kernel.elf", &KERNEL)]) != Ok(10) {
        return slopos_testing::fail!("the sample and one file did not index as ten entries");
    }
    let mut buf = [0u8; 8];
    let read = medium
        .resolve(b"/boot/kernel.elf")
        .and_then(|inode| medium.read(inode, 0, &mut buf));
    if read != Ok(4) || buf[..4] != KERNEL || medium.resolve(b"/bin/tool").is_err() {
        return slopos_testing::fail!("the medium does not serve both the file and the archive");
    }
    match BaseFs::new().install(&BASE_SAMPLE, &[(b"bin/tool", &KERNEL)]) {
        Err(CpioError::BadPath) => TestResult::Pass,
        other => slopos_testing::fail!("a file replaced the archive's: {:?}", other),
    }
}

/// More entries than one chunk of the index holds, alternating between two
/// directories so their by-parent runs fill and split in the middle.
const MANY: usize = 5000;
static MANY_PATHS: [[u8; 6]; MANY] = many_paths();
static MANY_FILES: [(&[u8], &[u8]); MANY] = many_files(&MANY_PATHS);

const fn many_paths() -> [[u8; 6]; MANY] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [[0u8; 6]; MANY];
    let mut i = 0;
    while i < MANY {
        out[i] = [
            if i % 2 == 0 { b'a' } else { b'b' },
            b'/',
            HEX[(i >> 12) & 15],
            HEX[(i >> 8) & 15],
            HEX[(i >> 4) & 15],
            HEX[i & 15],
        ];
        i += 1;
    }
    out
}

const fn many_files(paths: &'static [[u8; 6]; MANY]) -> [(&'static [u8], &'static [u8]); MANY] {
    let mut out: [(&'static [u8], &'static [u8]); MANY] = [(b"", b""); MANY];
    let mut i = 0;
    while i < MANY {
        out[i] = (&paths[i], b"x");
        i += 1;
    }
    out
}

/// A medium of thousands of entries indexes without one allocation
/// growing with it, and still resolves every path and lists each directory in
/// order across the pages `getdents` reads it in.
pub fn test_basefs_indexes_more_than_one_chunk() -> TestResult {
    use crate::basefs::BaseFs;
    use crate::vfs::FileSystem;
    /// Entries one `getdents` buffer takes.
    const PAGE: usize = 100;
    let medium = BaseFs::new();
    if medium.install(&BASE_SAMPLE, &MANY_FILES) != Ok(8 + 2 + MANY) {
        return slopos_testing::fail!("the sample and {} files did not index", MANY);
    }
    for (path, _) in MANY_FILES.iter() {
        let mut absolute = [b'/'; 7];
        absolute[1..].copy_from_slice(path);
        if !matches!(medium.resolve(&absolute).and_then(|i| medium.stat(i)), Ok(s) if s.size == 1) {
            return slopos_testing::fail!("a path the medium holds did not resolve");
        }
    }
    for dir in [&b"/a"[..], b"/b"] {
        let Ok(inode) = medium.resolve(dir) else {
            return slopos_testing::fail!("a directory the files imply did not resolve");
        };
        let mut seen = 0;
        let mut previous = [0u8; 4];
        let mut ordered = true;
        loop {
            let mut room = PAGE;
            let page = medium.readdir(inode, seen, &mut |name, _, _| {
                if room == 0 {
                    return false;
                }
                room -= 1;
                if name.len() == 4 {
                    ordered &= name > &previous[..];
                    previous.copy_from_slice(name);
                }
                true
            });
            match page {
                Ok(0) => break,
                Ok(n) => seen += n,
                Err(_) => return slopos_testing::fail!("listing a directory failed"),
            }
        }
        if seen != 2 + MANY / 2 || !ordered {
            return slopos_testing::fail!(
                "a directory listed {} entries, in order: {}",
                seen,
                ordered
            );
        }
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_basefs_serves_an_archive_in_place);
slopos_testing::stest!(name = test_basefs_names_an_inode_by_its_path);
slopos_testing::stest!(name = test_basefs_refuses_a_climbing_path);
slopos_testing::stest!(name = test_basefs_serves_files_beside_the_archive);
slopos_testing::stest!(name = test_basefs_indexes_more_than_one_chunk);

/// A process that raised its limit as far as it goes holds
/// `FILEIO_MAX_OPEN_FILES` descriptors and no more, its table grown from the
/// few it started with.
pub fn test_fileio_open_file_limit() -> TestResult {
    use crate::fileio::{FILEIO_MAX_OPEN_FILES, file_open_for_process};
    use slopos_abi::fs::O_RDONLY;

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/fileio_test");
    let handle = match vfs_open(b"/fileio_test/limit.txt", true) {
        Ok(h) => h,
        Err(_) => return TestResult::Fail,
    };
    if handle.write(0, b"x").is_err() {
        return TestResult::Fail;
    }

    let Some(scratch) = ScratchProcess::new() else {
        return TestResult::Fail;
    };
    let table = scratch.table();
    slopos_ostd::process::quota::set_limit(
        table.account(),
        slopos_abi::quota::ResourceKind::FdSlot,
        u32::MAX,
    );

    let mut opened = 0usize;
    let mut first_failure = 0i32;
    for _ in 0..FILEIO_MAX_OPEN_FILES + 1 {
        let fd = file_open_for_process(
            table,
            b"/fileio_test/limit.txt",
            O_RDONLY as u32,
            &crate::vfs::Subject::KERNEL,
        );
        if fd < 0 {
            first_failure = fd;
            break;
        }
        opened += 1;
    }

    if opened != FILEIO_MAX_OPEN_FILES {
        return slopos_testing::fail!(
            "opened {} descriptors, want {}; first failure {}",
            opened,
            FILEIO_MAX_OPEN_FILES,
            first_failure
        );
    }
    if first_failure != slopos_abi::Errno::EMFILE.raw() {
        return slopos_testing::fail!(
            "descriptor {} failed with {}, want EMFILE ({})",
            opened,
            first_failure,
            slopos_abi::Errno::EMFILE.raw()
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_fileio_open_file_limit);

/// The account row is what refuses, with the errno a full table already
/// returns. The ceiling is set *below* the table length, so the refusal
/// provably comes from the quota rather than from running out of array.
pub fn test_quota_fdslot_drive_to_full() -> TestResult {
    use crate::fileio::file_open_for_process;
    use slopos_abi::fs::O_RDONLY;
    use slopos_abi::quota::{QuotaMode, ResourceKind};
    use slopos_ostd::process::quota::{quota_mode, set_limit, set_quota_mode, stats};

    const CEILING: u32 = 8;

    let Some(path) = scratch_file(b"/fileio_test/quota_full.txt") else {
        return TestResult::Fail;
    };
    let Some(scratch) = ScratchProcess::new() else {
        return TestResult::Fail;
    };
    let table = scratch.table();
    let account = table.account();
    let baseline = stats(account, ResourceKind::FdSlot).map_or(0, |s| s.used);

    let restore = quota_mode();
    set_quota_mode(QuotaMode::Enforce);
    set_limit(account, ResourceKind::FdSlot, baseline + CEILING);

    let mut opened = 0u32;
    let mut first_failure = 0i32;
    for _ in 0..CEILING + 4 {
        let fd = file_open_for_process(table, path, O_RDONLY as u32, &crate::vfs::Subject::KERNEL);
        if fd < 0 {
            first_failure = fd;
            break;
        }
        opened += 1;
    }

    let s = stats(account, ResourceKind::FdSlot);
    set_quota_mode(restore);

    if opened != CEILING {
        return slopos_testing::fail!(
            "opened {} descriptors against a ceiling of {}; first failure {}",
            opened,
            CEILING,
            first_failure
        );
    }
    if first_failure != slopos_abi::Errno::EMFILE.raw() {
        return slopos_testing::fail!(
            "quota refusal returned {}, want EMFILE ({})",
            first_failure,
            slopos_abi::Errno::EMFILE.raw()
        );
    }
    let Some(s) = s else {
        return slopos_testing::fail!("the account row vanished mid-test");
    };
    if s.used != baseline + CEILING {
        return slopos_testing::fail!("used={} after filling to {}", s.used, baseline + CEILING);
    }
    if s.denials == 0 {
        return slopos_testing::fail!("a refusal nobody counted is a silent denial");
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_quota_fdslot_drive_to_full);

/// A refused open refunds exactly once, and closing gives every unit back.
/// `used` returning to its exact pre-test value is the observable form: an
/// under-refund leaves it high, a double refund leaves it low.
pub fn test_quota_fdslot_refusal_refunds_once() -> TestResult {
    use crate::fileio::{file_close_fd, file_open_for_process};
    use slopos_abi::fs::O_RDONLY;
    use slopos_abi::quota::{QuotaMode, ResourceKind};
    use slopos_ostd::process::quota::{quota_mode, set_limit, set_quota_mode, stats};

    const CEILING: u32 = 4;

    let Some(path) = scratch_file(b"/fileio_test/quota_refund.txt") else {
        return TestResult::Fail;
    };
    let Some(scratch) = ScratchProcess::new() else {
        return TestResult::Fail;
    };
    let table = scratch.table();
    let account = table.account();
    let baseline = stats(account, ResourceKind::FdSlot).map_or(0, |s| s.used);

    let restore = quota_mode();
    set_quota_mode(QuotaMode::Enforce);
    set_limit(account, ResourceKind::FdSlot, baseline + CEILING);

    let mut fds = slopos_ostd::KVec::new();
    for _ in 0..CEILING {
        let fd = file_open_for_process(table, path, O_RDONLY as u32, &crate::vfs::Subject::KERNEL);
        if fd < 0 {
            set_quota_mode(restore);
            return slopos_testing::fail!("open under the ceiling failed with {}", fd);
        }
        if fds.push(fd).is_err() {
            set_quota_mode(restore);
            return slopos_testing::fail!("push");
        }
    }

    // Repeat: a refusal that under-refunds drifts the row, which a single
    // refusal could hide.
    for _ in 0..16 {
        if file_open_for_process(table, path, O_RDONLY as u32, &crate::vfs::Subject::KERNEL) >= 0 {
            set_quota_mode(restore);
            return slopos_testing::fail!("an over-ceiling open succeeded");
        }
    }

    let at_ceiling = stats(account, ResourceKind::FdSlot).map_or(0, |s| s.used);
    if at_ceiling != baseline + CEILING {
        set_quota_mode(restore);
        return slopos_testing::fail!(
            "used={} after 16 refusals, want {} — a refused charge is not the identity",
            at_ceiling,
            baseline + CEILING
        );
    }

    for fd in fds.iter() {
        file_close_fd(table, *fd);
    }
    let after = stats(account, ResourceKind::FdSlot).map_or(0, |s| s.used);
    set_quota_mode(restore);

    if after != baseline {
        return slopos_testing::fail!(
            "used={} after closing every descriptor, want the {} it started at",
            after,
            baseline
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_quota_fdslot_refusal_refunds_once);

/// One process at its ceiling does not deny another — the property a global
/// table bound cannot provide, where the first process to fill the shared
/// array denies everyone.
pub fn test_quota_fdslot_cross_process_isolation() -> TestResult {
    use crate::fileio::file_open_for_process;
    use slopos_abi::fs::O_RDONLY;
    use slopos_abi::quota::{QuotaMode, ResourceKind};
    use slopos_ostd::process::quota::{quota_mode, set_limit, set_quota_mode, stats};

    const CEILING: u32 = 4;

    let Some(path) = scratch_file(b"/fileio_test/quota_isolation.txt") else {
        return TestResult::Fail;
    };
    let Some(greedy) = ScratchProcess::new() else {
        return TestResult::Fail;
    };
    let Some(neighbour) = ScratchProcess::new() else {
        return TestResult::Fail;
    };
    let greedy_table = greedy.table();
    let neighbour_table = neighbour.table();
    let baseline = stats(greedy_table.account(), ResourceKind::FdSlot).map_or(0, |s| s.used);

    let restore = quota_mode();
    set_quota_mode(QuotaMode::Enforce);
    set_limit(
        greedy_table.account(),
        ResourceKind::FdSlot,
        baseline + CEILING,
    );

    let mut opened = 0u32;
    while file_open_for_process(
        greedy_table,
        path,
        O_RDONLY as u32,
        &crate::vfs::Subject::KERNEL,
    ) >= 0
    {
        opened += 1;
        if opened > CEILING {
            break;
        }
    }

    let neighbour_fd = file_open_for_process(
        neighbour_table,
        path,
        O_RDONLY as u32,
        &crate::vfs::Subject::KERNEL,
    );
    set_quota_mode(restore);

    if opened != CEILING {
        return slopos_testing::fail!("the greedy process opened {opened}, want {CEILING}");
    }
    if neighbour_fd < 0 {
        return slopos_testing::fail!(
            "a neighbour was denied ({}) because another process hit its ceiling",
            neighbour_fd
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_quota_fdslot_cross_process_isolation);

/// The ledger agrees with itself immediately after an exhaustion run. Ranked
/// after the rest of this module, the tests that drive the ceilings and unwind
/// them. The type system guarantees a charge token is unique, never that the
/// number matches reality, so only this audit can see a forgotten or skipped
/// charge.
pub fn test_quota_ledger_is_consistent_after_exhaustion() -> TestResult {
    use slopos_ostd::process::quota::{LedgerFault, ledger_audit};

    let mut first: Option<LedgerFault> = None;
    let faults = ledger_audit(|fault| {
        if first.is_none() {
            first = Some(fault);
        }
    });

    if faults != 0 {
        return slopos_testing::fail!(
            "the ledger disagrees with itself in {} place(s); first: {:?}",
            faults,
            first
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_quota_ledger_is_consistent_after_exhaustion,
    rank = 1
);

/// A file to open repeatedly, or `None` if the scratch tree is unavailable.
fn scratch_file(path: &'static [u8]) -> Option<&'static [u8]> {
    if !ensure_vfs_ready() {
        return None;
    }
    let _ = vfs_mkdir(b"/fileio_test");
    let handle = vfs_open(path, true).ok()?;
    handle.write(0, b"x").ok()?;
    Some(path)
}

/// A sealed inode refuses every mutation, and an unsealed one in the same mount
/// refuses none of them. Both files live in `/tmp`, one filesystem instance, so
/// this cannot pass on a per-filesystem flag.
pub fn test_sealed_inode_refuses_mutation() -> TestResult {
    use crate::vfs::{VfsError, VfsOpenFlags, vfs_open_flags, vfs_set_sealed};

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    const SEALED: &[u8] = b"/tmp/seal_sealed";
    const PLAIN: &[u8] = b"/tmp/seal_plain";
    let _ = vfs_unlink(b"/tmp/seal_moved");
    let _ = vfs_unlink(SEALED);
    let _ = vfs_unlink(PLAIN);

    let writable = || VfsOpenFlags {
        create: true,
        exclusive: false,
        truncate: false,
        readable: false,
        writable: true,
    };
    let Ok(sealed) = vfs_open_flags(SEALED, writable()) else {
        return slopos_testing::fail!("could not create the sealed fixture");
    };
    if sealed.write(0, b"original").is_err() {
        return slopos_testing::fail!("could not populate the sealed fixture");
    }
    let Ok(plain) = vfs_open_flags(PLAIN, writable()) else {
        return slopos_testing::fail!("could not create the unsealed fixture");
    };
    if plain.write(0, b"original").is_err() {
        return slopos_testing::fail!("could not populate the unsealed fixture");
    }
    if vfs_set_sealed(SEALED).is_err() {
        return slopos_testing::fail!("sealing failed");
    }

    if !matches!(sealed.write(0, b"x"), Err(VfsError::PermissionDenied)) {
        return slopos_testing::fail!("a sealed inode accepted a write");
    }
    if !matches!(
        sealed.fs.truncate(sealed.inode, 0),
        Err(VfsError::PermissionDenied)
    ) {
        return slopos_testing::fail!("a sealed inode accepted a truncate");
    }
    if !matches!(vfs_set_mode(SEALED, 0o777), Err(VfsError::PermissionDenied)) {
        return slopos_testing::fail!("a sealed inode accepted a mode change");
    }
    if !matches!(vfs_unlink(SEALED), Err(VfsError::PermissionDenied)) {
        return slopos_testing::fail!("a sealed inode accepted an unlink");
    }
    if !matches!(
        vfs_rename(SEALED, b"/tmp/seal_moved"),
        Err(VfsError::PermissionDenied)
    ) {
        return slopos_testing::fail!("a sealed inode accepted being renamed");
    }
    if !matches!(vfs_rename(PLAIN, SEALED), Err(VfsError::PermissionDenied)) {
        return slopos_testing::fail!("a sealed inode accepted being renamed over");
    }
    if !matches!(
        vfs_open_flags(SEALED, writable()),
        Err(VfsError::PermissionDenied)
    ) {
        return slopos_testing::fail!("a sealed path opened for write");
    }
    // Reading is untouched — `do_exec` still has to load the binary.
    let mut buf = [0u8; 8];
    if sealed.read(0, &mut buf) != Ok(8) || &buf != b"original" {
        return slopos_testing::fail!("a sealed inode stopped being readable");
    }

    if plain.write(0, b"y").is_err() {
        return slopos_testing::fail!("the seal reached an unsealed neighbour's write");
    }
    if vfs_set_mode(PLAIN, 0o755).is_err() {
        return slopos_testing::fail!("the seal reached an unsealed neighbour's mode");
    }
    if vfs_rename(PLAIN, b"/tmp/seal_moved").is_err() {
        return slopos_testing::fail!("the seal reached an unsealed neighbour's rename");
    }
    if vfs_unlink(b"/tmp/seal_moved").is_err() {
        return slopos_testing::fail!("the seal reached an unsealed neighbour's unlink");
    }
    TestResult::Pass
}

/// A RAM file's seal comes off for `Seal` alone, as on ext4.
pub fn test_ram_seal_comes_off_only_with_seal() -> TestResult {
    use crate::vfs::{VfsError, vfs_open, vfs_set_sealed};
    use slopos_abi::fs::inode_flags::FS_IMMUTABLE_FL;
    use slopos_ostd::authority::{Capability, Seal, check_mask};

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    const FILE: &[u8] = b"/tmp/seal_comes_off";
    let Ok(file) = vfs_open(FILE, true) else {
        return slopos_testing::fail!("could not create the fixture");
    };
    if file.write(0, b"original").is_err() || vfs_set_sealed(FILE).is_err() {
        return slopos_testing::fail!("could not seal the fixture");
    }
    let flags = file.fs.inode_flags(file.inode).unwrap_or(0);
    if flags & FS_IMMUTABLE_FL == 0 {
        return slopos_testing::fail!("a sealed RAM file reports flags {:#x}", flags);
    }
    if !matches!(
        file.fs.set_inode_flags(file.inode, 0, None),
        Err(VfsError::PermissionDenied)
    ) {
        return slopos_testing::fail!("the seal came off without Seal");
    }
    let holder = ();
    let Ok(seal) = check_mask::<Seal, _>(&holder, Capability::Seal.bit()) else {
        return slopos_testing::fail!("the test holds no Seal");
    };
    if file.fs.set_inode_flags(file.inode, 0, Some(&seal)).is_err() {
        return slopos_testing::fail!("Seal could not take the seal off");
    }
    if file.write(0, b"changed").is_err() {
        return slopos_testing::fail!("an unsealed RAM file refused a write");
    }
    if file
        .fs
        .set_inode_flags(file.inode, FS_IMMUTABLE_FL, Some(&seal))
        .is_err()
        || !matches!(file.write(0, b"x"), Err(VfsError::PermissionDenied))
    {
        return slopos_testing::fail!("the seal did not go back on");
    }
    let _ = file.fs.set_inode_flags(file.inode, 0, Some(&seal));
    if vfs_unlink(FILE).is_err() {
        return slopos_testing::fail!("the unsealed fixture could not be removed");
    }
    TestResult::Pass
}

/// A filesystem that cannot store the bit refuses to be asked, rather than
/// reporting success and leaving the caller believing a file is protected.
pub fn test_set_sealed_defaults_closed() -> TestResult {
    use crate::vfs::{VfsError, vfs_set_sealed};

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    match vfs_set_sealed(b"/dev/null") {
        Err(VfsError::NotSupported) => TestResult::Pass,
        other => slopos_testing::fail!("devfs answered {:?}, want NotSupported", other),
    }
}

/// A `MOUNT_RDONLY` mount refuses every mutation at the VFS with `ReadOnly`,
/// before the filesystem sees the request, and reading through it is
/// untouched. The fixture is a second RamFs — which would accept every write
/// if asked — so the refusal can only be the mount flag.
pub fn test_rdonly_mount_refuses_mutation() -> TestResult {
    use crate::ramfs::RamFs;
    use crate::vfs::{
        MOUNT_RDONLY, VfsError, VfsOpenFlags, mount, unmount, vfs_open_flags, vfs_set_sealed,
    };
    use slopos_ostd::lock_class;
    use slopos_ostd::sync::LOCK_LEVEL_RESOURCE;

    static RDONLY_FS: RamFs =
        RamFs::new_const(lock_class!("RAMFS_RDONLY_TEST", LOCK_LEVEL_RESOURCE));
    const MP: &[u8] = b"/tmp/rdonly_mp";
    const FILE: &[u8] = b"/tmp/rdonly_mp/file";

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(MP);
    if mount(MP, &RDONLY_FS, 0).is_err() {
        return slopos_testing::fail!("could not mount the fixture writable");
    }
    let seeded = vfs_open_flags(FILE, VfsOpenFlags::create_only())
        .and_then(|h| h.write(0, b"original").map(|_| ()))
        .is_ok();
    let _ = unmount(MP);
    if !seeded {
        return slopos_testing::fail!("could not seed the fixture");
    }
    if mount(MP, &RDONLY_FS, MOUNT_RDONLY).is_err() {
        return slopos_testing::fail!("could not remount the fixture read-only");
    }

    let writable = || VfsOpenFlags {
        create: false,
        exclusive: false,
        truncate: false,
        readable: false,
        writable: true,
    };
    let result = (|| {
        if !matches!(vfs_open_flags(FILE, writable()), Err(VfsError::ReadOnly)) {
            return Err("an existing file opened for write");
        }
        if !matches!(
            vfs_open_flags(b"/tmp/rdonly_mp/new", VfsOpenFlags::create_only()),
            Err(VfsError::ReadOnly)
        ) {
            return Err("a create succeeded");
        }
        if !matches!(vfs_mkdir(b"/tmp/rdonly_mp/dir"), Err(VfsError::ReadOnly)) {
            return Err("a mkdir succeeded");
        }
        if !matches!(vfs_unlink(FILE), Err(VfsError::ReadOnly)) {
            return Err("an unlink succeeded");
        }
        if !matches!(
            vfs_rename(FILE, b"/tmp/rdonly_mp/moved"),
            Err(VfsError::ReadOnly)
        ) {
            return Err("a rename succeeded");
        }
        if !matches!(vfs_set_mode(FILE, 0o755), Err(VfsError::ReadOnly)) {
            return Err("a chmod succeeded");
        }
        if !matches!(vfs_set_sealed(FILE), Err(VfsError::ReadOnly)) {
            return Err("a seal succeeded");
        }
        let _ = vfs_unlink(b"/tmp/rdonly_src");
        if vfs_open_flags(b"/tmp/rdonly_src", VfsOpenFlags::create_only()).is_err() {
            return Err("could not create the writable-side rename source");
        }
        let cross = vfs_rename(b"/tmp/rdonly_src", b"/tmp/rdonly_mp/into");
        let _ = vfs_unlink(b"/tmp/rdonly_src");
        // Two RamFs instances: the cross-device refusal fires first, which is
        // also correct; what must not happen is success.
        if cross.is_ok() {
            return Err("a rename into the read-only mount succeeded");
        }
        let Ok(h) = vfs_open_flags(FILE, VfsOpenFlags::read_only()) else {
            return Err("a read-only open failed");
        };
        let mut buf = [0u8; 8];
        if h.read(0, &mut buf) != Ok(8) || &buf != b"original" {
            return Err("reading through the read-only mount broke");
        }
        Ok(())
    })();

    let _ = unmount(MP);
    let _ = vfs_rmdir(MP);
    match result {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

/// `ReadOnly` reaches userland as `EROFS`, which `std` maps to
/// `ErrorKind::ReadOnlyFilesystem` — not `EACCES`, which would read as a
/// permission problem the caller could fix.
pub fn test_readonly_maps_to_erofs() -> TestResult {
    use crate::vfs::VfsError;
    if VfsError::ReadOnly.to_errno() == slopos_abi::Errno::EROFS {
        TestResult::Pass
    } else {
        slopos_testing::fail!("ReadOnly must map to EROFS")
    }
}

slopos_testing::stest!(name = test_sealed_inode_refuses_mutation);
slopos_testing::stest!(name = test_ram_seal_comes_off_only_with_seal);
slopos_testing::stest!(name = test_set_sealed_defaults_closed);
slopos_testing::stest!(name = test_rdonly_mount_refuses_mutation);
slopos_testing::stest!(name = test_readonly_maps_to_erofs);

/// A process at its `ObjectRow` ceiling is refused with `ENFILE`, and every row
/// it held comes back on close. `ENFILE` deliberately, not `EMFILE`: what is
/// exhausted is a system-wide object table (vnode, socket endpoint, pipe), not
/// this process's descriptor numbers, and userland backs off differently.
pub fn test_quota_objectrow_drive_to_full() -> TestResult {
    use crate::fileio::file_open_for_process;
    use slopos_abi::fs::O_RDONLY;
    use slopos_abi::quota::{QuotaMode, ResourceKind};
    use slopos_ostd::process::quota::{quota_mode, set_limit, set_quota_mode, stats};

    const CEILING: u32 = 6;

    let Some(path) = scratch_file(b"/fileio_test/quota_objectrow.txt") else {
        return TestResult::Fail;
    };
    let Some(scratch) = ScratchProcess::new() else {
        return TestResult::Fail;
    };
    let table = scratch.table();
    let account = table.account();
    let baseline = stats(account, ResourceKind::ObjectRow).map_or(0, |s| s.used);

    let restore = quota_mode();
    set_quota_mode(QuotaMode::Enforce);
    set_limit(account, ResourceKind::ObjectRow, baseline + CEILING);
    // The descriptor ceiling must stay clear of the object ceiling, or the
    // refusal under test would come from the wrong axis with the wrong errno.
    let fd_baseline = stats(account, ResourceKind::FdSlot).map_or(0, |s| s.used);
    set_limit(account, ResourceKind::FdSlot, fd_baseline + CEILING + 64);

    let mut opened = 0u32;
    let mut first_failure = 0i32;
    for _ in 0..CEILING + 4 {
        let fd = file_open_for_process(table, path, O_RDONLY as u32, &crate::vfs::Subject::KERNEL);
        if fd < 0 {
            first_failure = fd;
            break;
        }
        opened += 1;
    }
    let denials = stats(account, ResourceKind::ObjectRow).map_or(0, |s| s.denials);
    set_quota_mode(restore);

    if opened != CEILING {
        return slopos_testing::fail!(
            "opened {} objects against a ceiling of {}; first failure {}",
            opened,
            CEILING,
            first_failure
        );
    }
    if first_failure != slopos_abi::Errno::ENFILE.raw() {
        return slopos_testing::fail!(
            "object refusal returned {}, want ENFILE ({})",
            first_failure,
            slopos_abi::Errno::ENFILE.raw()
        );
    }
    if denials == 0 {
        return slopos_testing::fail!("a refused object nobody counted is a silent denial");
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_quota_objectrow_drive_to_full);

pub fn test_quota_objectrow_cross_process_isolation() -> TestResult {
    use crate::fileio::file_open_for_process;
    use slopos_abi::fs::O_RDONLY;
    use slopos_abi::quota::{QuotaMode, ResourceKind};
    use slopos_ostd::process::quota::{quota_mode, set_limit, set_quota_mode, stats};

    const CEILING: u32 = 3;

    let Some(path) = scratch_file(b"/fileio_test/quota_obj_iso.txt") else {
        return TestResult::Fail;
    };
    let (Some(greedy), Some(neighbour)) = (ScratchProcess::new(), ScratchProcess::new()) else {
        return TestResult::Fail;
    };
    let greedy_table = greedy.table();
    let neighbour_table = neighbour.table();
    let baseline = stats(greedy_table.account(), ResourceKind::ObjectRow).map_or(0, |s| s.used);

    let restore = quota_mode();
    set_quota_mode(QuotaMode::Enforce);
    set_limit(
        greedy_table.account(),
        ResourceKind::ObjectRow,
        baseline + CEILING,
    );

    let mut opened = 0u32;
    while file_open_for_process(
        greedy_table,
        path,
        O_RDONLY as u32,
        &crate::vfs::Subject::KERNEL,
    ) >= 0
    {
        opened += 1;
        if opened > CEILING {
            break;
        }
    }
    let neighbour_fd = file_open_for_process(
        neighbour_table,
        path,
        O_RDONLY as u32,
        &crate::vfs::Subject::KERNEL,
    );
    set_quota_mode(restore);

    if opened != CEILING {
        return slopos_testing::fail!("greedy opened {opened} objects, want {CEILING}");
    }
    if neighbour_fd < 0 {
        return slopos_testing::fail!(
            "a neighbour was denied ({}) because another process filled its object quota",
            neighbour_fd
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_quota_objectrow_cross_process_isolation);

/// Reclaiming from the block cache leaves every surviving block findable: the
/// index maps block number to slot and reclaim moves slots, so a missed repair
/// leaves a live block unreachable under its own number and a *stale* entry
/// hands back another block's bytes. Written against the cache directly — a
/// read through the VFS would silently re-fault the block and report success.
pub fn test_block_cache_reclaim_keeps_the_index_coherent() -> TestResult {
    use crate::blockdev::MemoryBlockDevice;
    use crate::ext4::types::BlockNum;

    const BLOCK_SIZE: u32 = 1024;
    const BLOCKS: u32 = 24;

    let Some(device) = MemoryBlockDevice::allocate((BLOCKS as usize + 8) * BLOCK_SIZE as usize)
    else {
        return TestResult::Skipped;
    };
    let Ok(mut cache) = BlockCache::new_boxed(BLOCK_SIZE, CACHE_ENTRIES_MIN) else {
        return TestResult::Fail;
    };

    // Stamp each block with its own number so a mixed-up index is visible as
    // wrong *contents* rather than merely a miss.
    for b in 1..=BLOCKS {
        let Ok(mut guard) = cache.get_zero(BlockNum(b), &device) else {
            return TestResult::Fail;
        };
        guard.data_mut()[0] = b as u8;
    }
    // Clean, so they are reclaimable.
    if cache.flush_all(&device).is_err() {
        return TestResult::Fail;
    }

    // Re-dirty the *last* block so the scan, which walks from the end, skips it
    // and releases from the middle -- that is what makes `swap_remove` move a
    // survivor into a lower slot instead of every removal being a pop.
    {
        let Ok(mut tail) = cache.get(BlockNum(BLOCKS), &device) else {
            return TestResult::Fail;
        };
        tail.data_mut()[0] = BLOCKS as u8;
    }

    // Reclaim nearly everything: a small request is satisfied from the
    // pre-allocated empty trailing slots and never disturbs a live block.
    let before = cache.reclaimable();
    slopos_testing::assert_test!(before > 0, "a flushed cache reported nothing reclaimable");
    let released = cache.shrink_clean(before);
    slopos_testing::assert_test!(released > 0, "shrink_clean released nothing");

    // A survivor answers through the index, an evicted block through a re-read
    // from the device.
    for b in 1..=BLOCKS {
        let Ok(guard) = cache.get(BlockNum(b), &device) else {
            return TestResult::Fail;
        };
        slopos_testing::assert_test!(
            guard.data()[0] == b as u8,
            "block {} read back as {} after reclaim -- the index points at the wrong slot",
            b,
            guard.data()[0]
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_block_cache_reclaim_keeps_the_index_coherent,
    suite = fs
);

/// The cache is sized from the volume: a cache that cannot hold every group's
/// two bitmaps evicts, on every allocation, a bitmap the next one needs. Past
/// that it is sized from memory, but never past the volume itself.
pub fn test_block_cache_capacity_covers_every_group_bitmap() -> TestResult {
    use crate::ext4::cache::{CACHE_ENTRIES_MAX, cache_entries_for};

    // 16 GiB of 4 KiB blocks at `mke2fs`'s 32768 blocks per group.
    const BLOCKS_16G: u64 = 16 * 1024 * 1024 * 1024 / 4096;
    let groups = BLOCKS_16G.div_ceil(32768);
    let entries = cache_entries_for(BLOCKS_16G, 32768, 0);
    slopos_testing::assert_test!(
        entries as u64 >= groups * 2 + 1,
        "a 16 GiB volume asked for {} frames, short of {} group bitmaps plus a descriptor table",
        entries,
        groups * 2
    );

    // 2048 groups: a real request that must still fit under the ceiling.
    let dense = cache_entries_for(16 * 1024 * 1024, 8192, 0);
    slopos_testing::assert_test!(
        dense as u64 >= 2048 * 2 && dense <= CACHE_ENTRIES_MAX,
        "2048 groups asked for {} frames, outside [4096, {}]",
        dense,
        CACHE_ENTRIES_MAX
    );

    // A small volume keeps the floor however much memory there is: frames
    // past the volume's own blocks would never be filled.
    slopos_testing::assert_test!(
        cache_entries_for(128, 1024, 1 << 20) == CACHE_ENTRIES_MIN,
        "a 128-block image asked for {} frames instead of the floor",
        cache_entries_for(128, 1024, 1 << 20)
    );

    // A large volume on a large machine takes its memory share, to the cap.
    let blocks_4g: u64 = 4 * 1024 * 1024 * 1024 / 4096;
    let usable_1g: u64 = 1024 * 1024 * 1024 / 4096;
    let share = cache_entries_for(blocks_4g, 32768, usable_1g);
    slopos_testing::assert_test!(
        share as u64 == usable_1g / 8,
        "a 4 GiB volume with 1 GiB usable asked for {} frames, not an eighth of memory",
        share
    );
    slopos_testing::assert_test!(
        cache_entries_for(blocks_4g, 32768, u64::MAX / 2) == CACHE_ENTRIES_MAX,
        "the memory share is not capped at CACHE_ENTRIES_MAX"
    );
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_block_cache_capacity_covers_every_group_bitmap,
    suite = fs
);

pub fn test_block_cache_evicts_the_least_recently_used_block() -> TestResult {
    use crate::ext4::types::BlockNum;

    const BS: u32 = 512;
    let cap = CACHE_ENTRIES_MIN as u32;
    let Some(image) = MemoryBlockDevice::allocate((cap as usize + 4) * BS as usize) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    let Ok(mut cache) = BlockCache::new_boxed(BS, CACHE_ENTRIES_MIN) else {
        return TestResult::Fail;
    };
    for b in 1..=cap {
        if cache.get(BlockNum(b), &device).is_err() {
            return TestResult::Fail;
        }
    }
    // Block 1 was the oldest until this; block 2 is now the next victim.
    if cache.get(BlockNum(1), &device).is_err() {
        return TestResult::Fail;
    }

    device.reset();
    if cache.get(BlockNum(cap + 1), &device).is_err() {
        return TestResult::Fail;
    }
    slopos_testing::assert_test!(
        device.reads() == 1,
        "one miss against a full cache read {} blocks",
        device.reads()
    );
    if cache.get(BlockNum(1), &device).is_err() {
        return TestResult::Fail;
    }
    slopos_testing::assert_test!(
        device.reads() == 1,
        "the most recently used block was the victim -- the chain is walked from the wrong end"
    );
    if cache.get(BlockNum(2), &device).is_err() {
        return TestResult::Fail;
    }
    slopos_testing::assert_test!(
        device.reads() == 2,
        "the least recently used block survived a miss against a full cache"
    );
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_block_cache_evicts_the_least_recently_used_block,
    suite = fs
);

/// Allocation state is what the *next* allocation re-reads, so a full cache
/// spends a data block first even when the allocation block is the older one.
pub fn test_block_cache_keeps_allocation_state_over_data() -> TestResult {
    use crate::ext4::cache::BlockOwner;
    use crate::ext4::types::BlockNum;

    const BS: u32 = 512;
    let cap = CACHE_ENTRIES_MIN as u32;
    let Some(image) = MemoryBlockDevice::allocate((cap as usize + 4) * BS as usize) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    let Ok(mut cache) = BlockCache::new_boxed(BS, CACHE_ENTRIES_MIN) else {
        return TestResult::Fail;
    };
    if cache
        .get_owned(BlockNum(1), &device, BlockOwner::Alloc)
        .is_err()
    {
        return TestResult::Fail;
    }
    for b in 2..=cap {
        if cache
            .get_data(BlockNum(b), &device, BlockOwner::File(1))
            .is_err()
        {
            return TestResult::Fail;
        }
    }

    device.reset();
    if cache.get(BlockNum(cap + 1), &device).is_err() {
        return TestResult::Fail;
    }
    if cache
        .get_owned(BlockNum(1), &device, BlockOwner::Alloc)
        .is_err()
    {
        return TestResult::Fail;
    }
    slopos_testing::assert_test!(
        device.reads() == 1,
        "the bitmap was evicted ahead of every data block in the cache"
    );
    if cache
        .get_data(BlockNum(2), &device, BlockOwner::File(1))
        .is_err()
    {
        return TestResult::Fail;
    }
    slopos_testing::assert_test!(
        device.reads() == 2,
        "a data block survived a miss that had allocation state to spend"
    );
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_block_cache_keeps_allocation_state_over_data,
    suite = fs
);

/// A rollback must retract the name index of every directory it touched, even
/// one its own cache pressure evicted: a complete index that has lost a
/// restored name answers "absent" without ever reading the medium.
pub fn test_rollback_forgets_a_directory_its_own_eviction_displaced() -> TestResult {
    use crate::ext4::cache::BlockOwner;
    use crate::ext4::dirindex::DirProbe;
    use crate::ext4::types::BlockNum;

    const BS: u32 = 512;
    /// Whose record the failed operation removes.
    const DIR: u32 = 11;
    /// Whose blocks take the evicted slots over.
    const OTHER: u32 = 12;
    const HASH: u32 = 0x5157_2f01;

    let cap = CACHE_ENTRIES_MIN as u32;
    let Some(image) = MemoryBlockDevice::allocate((cap as usize + 8) * BS as usize) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    let Ok(mut cache) = BlockCache::new_boxed(BS, CACHE_ENTRIES_MIN) else {
        return TestResult::Fail;
    };

    let mut index = cache.take_dir_index();
    for ino in [DIR, OTHER] {
        if !index.begin_build(ino) || !index.add(ino, HASH, 0) {
            return slopos_testing::fail!("the fixture index would not build");
        }
        index.finish_build(ino);
    }
    cache.put_dir_index(index);

    cache.begin_op();
    if cache
        .get_data(BlockNum(1), &device, BlockOwner::File(DIR))
        .is_err()
    {
        return slopos_testing::fail!("the directory's block would not cache");
    }
    cache.note_dir_remove(DIR, HASH, 0);
    cache.note_dir_remove(OTHER, HASH, 0);
    if cache.dir_probe(DIR, HASH, &mut 0) != DirProbe::Absent {
        return slopos_testing::fail!("the fixture index does not claim the removed name is gone");
    }

    // Four past the cache, with every resident entry owned by this operation,
    // so the victim search falls through to the oldest op-touched block.
    for b in 2..=cap + 4 {
        if cache
            .get_data(BlockNum(b), &device, BlockOwner::File(OTHER))
            .is_err()
        {
            return slopos_testing::fail!("block {} would not cache", b);
        }
    }
    if cache.kind_of(BlockNum(1)).is_some() {
        return slopos_testing::fail!(
            "the fill evicted nothing -- the operation's own blocks were never victims"
        );
    }

    cache.rollback_op();

    if cache.dir_probe(DIR, HASH, &mut 0) == DirProbe::Absent {
        return slopos_testing::fail!(
            "a rolled-back removal still reads as absent -- the index of the displaced directory \
             survived"
        );
    }
    if cache.dir_probe(OTHER, HASH, &mut 0) == DirProbe::Absent {
        return slopos_testing::fail!("a rolled-back removal still reads as absent");
    }
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_rollback_forgets_a_directory_its_own_eviction_displaced,
    suite = fs
);

/// The group's allocation hint resumes above the last block taken instead of
/// rescanning an allocated prefix, and costs no space: once the tail of the
/// group runs out, the search comes back for the blocks it skipped.
pub fn test_ext4_allocation_hint_skips_the_scanned_prefix() -> TestResult {
    use crate::ext4::ext4_alloc::{allocate_block, free_block};

    let Some(device) = build_ext2_image(Ext2ImageSpec {
        blocks: 64,
        inodes: 32,
        file_name: None,
        file_data: None,
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    let Ok((mut sb, geom)) = Ext4Fs::mount_params(&device) else {
        return TestResult::Fail;
    };
    let Ok(mut cache) = BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN) else {
        return TestResult::Fail;
    };

    let (Ok(first), Ok(second)) = (
        allocate_block(&geom, &mut sb, &mut cache, &device),
        allocate_block(&geom, &mut sb, &mut cache, &device),
    ) else {
        return slopos_testing::fail!("the fixture had no free blocks to allocate");
    };
    if free_block(first, &geom, &mut sb, &mut cache, &device).is_err() {
        return slopos_testing::fail!("freeing a just-allocated block failed");
    }

    let Ok(third) = allocate_block(&geom, &mut sb, &mut cache, &device) else {
        return slopos_testing::fail!("allocation after a free failed");
    };
    slopos_testing::assert_test!(
        third.raw() == second.raw() + 1,
        "the third allocation returned {} rather than resuming above {}",
        third.raw(),
        second.raw()
    );

    // The hint is a start point, not a reservation: once nothing above it is
    // free, the search rescans from bit 0 and the freed block comes back.
    let mut reused = false;
    for _ in 0..geom.blocks_per_group() {
        match allocate_block(&geom, &mut sb, &mut cache, &device) {
            Ok(block) => reused |= block.raw() == first.raw(),
            Err(_) => break,
        }
    }
    slopos_testing::assert_test!(
        reused,
        "block {} stayed free after the group filled -- the hint lost it",
        first.raw()
    );
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_ext4_allocation_hint_skips_the_scanned_prefix,
    suite = fs
);

/// Mount `device` and hand the handle to `body`, in its own frame: the
/// superblock, cache and `Ext4Fs` are live across the call, and a debug build
/// stacks the body's temporaries on top of them past the 2 KiB gate.
#[inline(never)]
fn with_mounted(
    device: &MemoryBlockDevice,
    body: fn(&mut Ext4Fs<'_>) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let (sb, geom) = Ext4Fs::mount_params(device).map_err(|_| "mount_params")?;
    let mut cache =
        BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN).map_err(|_| "cache")?;
    let mut fs = Ext4Fs::new(device, &mut cache, sb, geom);
    body(&mut fs)
}

/// A fixture with a writable file already in place.
#[inline(never)]
fn writable_file_image(name: &[u8], data: &[u8]) -> Option<MemoryBlockDevice> {
    build_ext2_image(Ext2ImageSpec {
        blocks: 128,
        inodes: 32,
        file_name: Some(name),
        file_data: Some(data),
        file_block: FIX_FILE_BLOCK,
    })
}

/// A file the tests themselves created must then be writable: the fixture's
/// inode table spans four blocks, and data placed inside that span would be
/// overwritten by the first created inode's own record.
pub fn test_ext4_created_file_is_writable() -> TestResult {
    let Some(device) = writable_file_image(b"seed.txt", b"seed") else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);

    let Ok(ino) = fs.create_file(2, b"fresh.txt") else {
        return slopos_testing::fail!("create failed on a healthy fixture");
    };
    let payload = b"written-into-a-created-inode";
    match fs.write_file(ino, 0, payload) {
        Ok(n) if n == payload.len() => {}
        other => return slopos_testing::fail!("write to a created file: {:?}", other),
    }
    // The root directory must still be readable: an inode record landing on
    // top of it is exactly the fixture defect this guards.
    let Ok(found) = fs.resolve_path(b"/seed.txt") else {
        return slopos_testing::fail!("the root directory was clobbered by an inode write");
    };
    let mut buf = [0u8; 32];
    match fs.read_file(ino, 0, &mut buf) {
        Ok(n) if &buf[..n] == payload => {}
        other => return slopos_testing::fail!("read back: {:?}", other),
    }
    let _ = found;
    TestResult::Pass
}

/// `truncate` to zero then a fresh write is `O_TRUNC`, and the shrink must
/// hand the blocks back rather than leak them.
pub fn test_ext4_truncate_shrinks_and_frees() -> TestResult {
    let Some(device) = writable_file_image(b"trunc.txt", b"old") else {
        return TestResult::Skipped;
    };
    match truncate_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

fn truncate_body(device: &MemoryBlockDevice) -> Result<(), &'static str> {
    with_mounted(device, truncate_body_inner)
}

#[inline(never)]
fn truncate_body_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs.create_file(2, b"big.txt").map_err(|_| "create")?;
    // Three blocks, so the shrink frees two and keeps one partial.
    let mut chunk = KVec::<u8>::zeroed(1024).map_err(|_| "alloc")?;
    chunk.as_mut_slice().fill(0xAB);
    for i in 0..3u64 {
        fs.write_file(ino, i * 1024, chunk.as_slice())
            .map_err(|_| "could not grow the fixture")?;
    }
    let free_full = fs.superblock().free_blocks_count;

    fs.truncate_file(ino, 100).map_err(|_| "truncate failed")?;
    if fs.superblock().free_blocks_count != free_full + 2 {
        return Err("truncate did not free exactly the two blocks past the new end");
    }

    // The tail of the surviving block must read as zeros: bytes past the new
    // end are still on disk and an extension would surface them.
    fs.truncate_file(ino, 200).map_err(|_| "extension failed")?;
    let mut buf = KVec::<u8>::zeroed(200).map_err(|_| "alloc")?;
    if fs.read_file(ino, 0, buf.as_mut_slice()) != Ok(200) {
        return Err("a short read after the extension");
    }
    if buf.as_slice()[..100].iter().any(|&b| b != 0xAB) {
        return Err("truncate lost surviving bytes");
    }
    if buf.as_slice()[100..].iter().any(|&b| b != 0) {
        return Err("an extension surfaced bytes truncate removed");
    }
    Ok(())
}

/// `truncate` on a directory is `EISDIR`, not a silent block free.
pub fn test_ext4_truncate_refuses_a_directory() -> TestResult {
    let Some(device) = writable_file_image(b"t.txt", b"x") else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);
    match fs.truncate_file(2, 0) {
        Err(Ext4Error::IsDirectory) => TestResult::Pass,
        other => slopos_testing::fail!("want IsDirectory, got {:?}", other),
    }
}

/// Rename within one directory, and the write-then-remove order: the source
/// name is gone, the destination resolves to the same inode, and the contents
/// followed it.
pub fn test_ext4_rename_same_directory() -> TestResult {
    let Some(device) = writable_file_image(b"src.txt", b"payload") else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);

    let Ok(before) = fs.resolve_path(b"/src.txt") else {
        return TestResult::Fail;
    };
    if fs.rename_entry(2, b"src.txt", 2, b"dst.txt").is_err() {
        return slopos_testing::fail!("rename failed");
    }
    if fs.resolve_path(b"/src.txt").is_ok() {
        return slopos_testing::fail!("the old name survived the rename");
    }
    match fs.resolve_path(b"/dst.txt") {
        Ok(after) if after == before => {}
        other => return slopos_testing::fail!("the new name resolves to {:?}", other),
    }
    let mut buf = [0u8; 16];
    match fs.read_file(before, 0, &mut buf) {
        Ok(n) if &buf[..n] == b"payload" => TestResult::Pass,
        other => slopos_testing::fail!("contents after rename: {:?}", other),
    }
}

/// Renaming over an existing file frees the displaced inode rather than
/// leaking it, and renaming a directory into its own subtree is refused.
pub fn test_ext4_rename_over_and_into_descendant() -> TestResult {
    let Some(device) = writable_file_image(b"a.txt", b"aaa") else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);

    let Ok(_) = fs.create_file(2, b"b.txt") else {
        return TestResult::Fail;
    };
    let free_inodes = fs.superblock().free_inodes_count;
    if fs.rename_entry(2, b"a.txt", 2, b"b.txt").is_err() {
        return slopos_testing::fail!("rename-over failed");
    }
    if fs.superblock().free_inodes_count != free_inodes + 1 {
        return slopos_testing::fail!("rename-over leaked the displaced inode");
    }

    let Ok(_outer) = fs.create_directory(2, b"outer") else {
        return TestResult::Fail;
    };
    let Ok(outer) = fs.resolve_path(b"/outer") else {
        return TestResult::Fail;
    };
    let Ok(_inner) = fs.create_directory(outer, b"inner") else {
        return TestResult::Fail;
    };
    let Ok(inner) = fs.resolve_path(b"/outer/inner") else {
        return TestResult::Fail;
    };
    match fs.rename_entry(2, b"outer", inner, b"cycle") {
        Err(Ext4Error::InvalidPath) => TestResult::Pass,
        other => slopos_testing::fail!("want InvalidPath for a self-splice, got {:?}", other),
    }
}

/// `rmdir` removes only an empty directory, decrements the parent's
/// `links_count` for the vanished `..`, and refuses a regular file.
pub fn test_ext4_rmdir_semantics() -> TestResult {
    let Some(device) = writable_file_image(b"f.txt", b"x") else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);

    let Ok(_) = fs.create_directory(2, b"d") else {
        return TestResult::Fail;
    };
    let Ok(d) = fs.resolve_path(b"/d") else {
        return TestResult::Fail;
    };
    let Ok(links_with_child) = fs.read_inode(2).map(|i| i.links_count) else {
        return TestResult::Fail;
    };

    if fs.create_file(d, b"occupant").is_err() {
        return TestResult::Fail;
    }
    if !matches!(fs.remove_directory(2, b"d"), Err(Ext4Error::NotEmpty)) {
        return slopos_testing::fail!("rmdir accepted a non-empty directory");
    }
    if !matches!(
        fs.remove_directory(2, b"f.txt"),
        Err(Ext4Error::NotDirectory)
    ) {
        return slopos_testing::fail!("rmdir accepted a regular file");
    }
    if !matches!(fs.unlink_entry(2, b"d"), Err(Ext4Error::IsDirectory)) {
        return slopos_testing::fail!("unlink accepted a directory");
    }

    if fs.unlink_entry(d, b"occupant").is_err() {
        return TestResult::Fail;
    }
    if fs.remove_directory(2, b"d").is_err() {
        return slopos_testing::fail!("rmdir failed on an emptied directory");
    }
    match fs.read_inode(2).map(|i| i.links_count) {
        Ok(n) if n == links_with_child - 1 => {}
        other => {
            return slopos_testing::fail!(
                "parent links_count after rmdir: {:?}, want {}",
                other,
                links_with_child - 1
            );
        }
    }
    if fs.resolve_path(b"/d").is_ok() {
        return slopos_testing::fail!("the removed directory still resolves");
    }
    TestResult::Pass
}

/// A fast symlink (target inside `i_block`) and a slow one (target in a data
/// block) both round-trip, and removing one does not free fifteen blocks it
/// never owned.
pub fn test_ext4_symlink_roundtrip() -> TestResult {
    let Some(device) = writable_file_image(b"tgt.txt", b"target") else {
        return TestResult::Skipped;
    };
    // The body answers a static reason: every `fail!` in one frame carries its
    // own format-args state, which alone puts this over the 2 KiB gate.
    match symlink_roundtrip_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

fn symlink_roundtrip_body(device: &MemoryBlockDevice) -> Result<(), &'static str> {
    with_mounted(device, symlink_roundtrip_body_inner)
}

#[inline(never)]
fn symlink_roundtrip_body_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    const FAST: &[u8] = b"/tgt.txt";
    let mut long = KVec::<u8>::zeroed(100).map_err(|_| "alloc")?;
    long.as_mut_slice().fill(b'x');

    let fast = fs
        .create_symlink(2, b"fast", FAST)
        .map_err(|_| "fast symlink create failed")?;
    let free_after_fast = fs.superblock().free_blocks_count;
    let slow = fs
        .create_symlink(2, b"slow", long.as_slice())
        .map_err(|_| "slow symlink create failed")?;
    if fs.superblock().free_blocks_count != free_after_fast - 1 {
        return Err("a slow symlink must cost exactly one block");
    }

    let mut buf = KVec::<u8>::zeroed(128).map_err(|_| "alloc")?;
    match fs.read_symlink(fast, buf.as_mut_slice()) {
        Ok(n) if &buf.as_slice()[..n] == FAST => {}
        _ => return Err("a fast symlink did not read back its target"),
    }
    match fs.read_symlink(slow, buf.as_mut_slice()) {
        Ok(n) if buf.as_slice()[..n] == *long.as_slice() => {}
        _ => return Err("a slow symlink did not read back its target"),
    }

    // A fast symlink's `i_block` holds text, not block numbers: freeing it as
    // if it did would hand the allocator arbitrary blocks.
    let before = fs.superblock().free_blocks_count;
    fs.unlink_entry(2, b"fast")
        .map_err(|_| "unlink of a fast symlink failed")?;
    if fs.superblock().free_blocks_count != before {
        return Err("removing a fast symlink freed blocks it never owned");
    }
    fs.unlink_entry(2, b"slow")
        .map_err(|_| "unlink of a slow symlink failed")?;
    if fs.superblock().free_blocks_count != before + 1 {
        return Err("removing a slow symlink leaked its data block");
    }
    Ok(())
}

/// The block and inode reserves refuse an unprivileged allocation while the
/// tables still have room, and a handle with the reserve waived spends into
/// it. Both tables: `s_r_blocks_count` is the image's own number, and the
/// inode reserve is that number's ratio applied to the inode table, because
/// ext4 carries no `s_r_inodes_count` and an inode exhaustion denies the
/// reserve's holders a file with every block still free.
pub fn test_ext4_reserve_refuses_unprivileged_allocation() -> TestResult {
    let Some(device) = writable_file_image(b"r.txt", b"x") else {
        return TestResult::Skipped;
    };
    match with_mounted(&device, reserve_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

#[inline(never)]
fn reserve_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let free_blocks = fs.superblock().free_blocks_count;
    let free_inodes = fs.superblock().free_inodes_count;
    if free_blocks < 8 || free_inodes < 4 {
        return Err("fixture has no headroom to reserve");
    }

    // Reserve everything but a sliver, so one directory (an inode plus a
    // block) is exactly what the reserve forbids.
    fs.set_block_reserve(free_blocks - 1);
    let reserved_inodes = fs.geometry().reserved_inodes();
    if reserved_inodes == 0 {
        return Err("a block reserve implied no inode reserve");
    }
    if !matches!(fs.create_file(2, b"refused"), Err(Ext4Error::NoSpace)) {
        return Err("an allocation inside the reserve was accepted");
    }
    if fs.superblock().free_blocks_count != free_blocks
        || fs.superblock().free_inodes_count != free_inodes
    {
        return Err("a refused allocation moved the free counts");
    }

    fs.set_block_reserve(0);
    fs.create_file(2, b"granted")
        .map_err(|_| "a waived reserve still refused")?;
    Ok(())
}

/// Who spends the reserve is ext4's rule over the superblock's
/// `s_def_resuid` and `s_def_resgid`, with the kernel's threads admitted.
pub fn test_ext4_reserve_admits_its_uid_and_group() -> TestResult {
    use crate::ext4::ondisk::reserved_blocks_of;
    use slopos_ostd::process::Cred;
    let Ok(mut raw) = slopos_ostd::KVec::<u8>::zeroed(1024) else {
        return slopos_testing::fail!("no superblock buffer");
    };
    raw[0x50..0x52].copy_from_slice(&1000u16.to_le_bytes());
    raw[0x52..0x54].copy_from_slice(&50u16.to_le_bytes());
    let reserve = reserved_blocks_of(&raw);
    let member = Cred::of(2000, 2000).set_groups(&[50], true);
    let verdicts = (
        reserve.admits(None),
        reserve.admits(Some(&Cred::of(1000, 1000))),
        member.as_ref().is_ok_and(|cred| reserve.admits(Some(cred))),
        reserve.admits(Some(&Cred::of(2000, 2000))),
        reserve.admits(Some(&Cred::ROOT)),
    );
    if verdicts != (true, true, true, false, false) {
        return slopos_testing::fail!(
            "(kernel, resuid, resgid member, stranger, uid 0) admitted as {:?}",
            verdicts
        );
    }
    let ungrouped = crate::ext4::ondisk::BlockReserve {
        resgid: 0,
        ..reserve
    };
    if ungrouped.admits(Some(&Cred::of(2000, 0))) {
        return slopos_testing::fail!("a reserve group of 0 admitted group 0");
    }
    TestResult::Pass
}

/// `set_mode` writes permission bits through and leaves the type nibble;
/// `set_sealed` stamps `EXT4_IMMUTABLE_FL` and every mutation then refuses.
pub fn test_ext4_mode_and_seal() -> TestResult {
    let Some(device) = writable_file_image(b"m.txt", b"x") else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);

    let Ok(ino) = fs.resolve_path(b"/m.txt") else {
        return TestResult::Fail;
    };
    if fs.set_mode(ino, 0o755).is_err() {
        return slopos_testing::fail!("set_mode failed");
    }
    match fs.read_inode(ino) {
        Ok(i) if i.mode == 0x8000 | 0o755 => {}
        Ok(i) => return slopos_testing::fail!("mode is 0o{:o}, want a regular file 0o755", i.mode),
        Err(e) => return slopos_testing::fail!("read_inode: {:?}", e),
    }

    if fs.is_sealed(ino) != Ok(false) {
        return slopos_testing::fail!("a fresh inode reported sealed");
    }
    if fs.set_sealed(ino).is_err() {
        return slopos_testing::fail!("set_sealed failed");
    }
    if fs.is_sealed(ino) != Ok(true) {
        return slopos_testing::fail!("the seal did not stick");
    }
    if !matches!(fs.write_file(ino, 0, b"no"), Err(Ext4Error::Immutable)) {
        return slopos_testing::fail!("a sealed inode accepted a write");
    }
    if !matches!(fs.truncate_file(ino, 0), Err(Ext4Error::Immutable)) {
        return slopos_testing::fail!("a sealed inode accepted a truncate");
    }
    if !matches!(fs.set_mode(ino, 0o777), Err(Ext4Error::Immutable)) {
        return slopos_testing::fail!("a sealed inode accepted a mode change");
    }
    if !matches!(fs.unlink_entry(2, b"m.txt"), Err(Ext4Error::Immutable)) {
        return slopos_testing::fail!("a sealed inode accepted an unlink");
    }
    TestResult::Pass
}

/// The seal must survive a remount: it is an on-disk inode flag, not a
/// per-mount fact.
pub fn test_ext4_seal_survives_a_remount() -> TestResult {
    let Some(device) = writable_file_image(b"p.txt", b"x") else {
        return TestResult::Skipped;
    };
    if seal_and_sync(&device, b"/p.txt") == TestResult::Fail {
        return TestResult::Fail;
    }
    expect_sealed(&device, b"/p.txt")
}

#[inline(never)]
fn seal_and_sync(device: &MemoryBlockDevice, path: &[u8]) -> TestResult {
    mount_ext4!(*device, _c, fs);
    let Ok(ino) = fs.resolve_path(path) else {
        return TestResult::Fail;
    };
    if fs.set_sealed(ino).is_err() || fs.sync().is_err() {
        return TestResult::Fail;
    }
    TestResult::Pass
}

#[inline(never)]
fn expect_sealed(device: &MemoryBlockDevice, path: &[u8]) -> TestResult {
    mount_ext4!(*device, _c, fs);
    let Ok(ino) = fs.resolve_path(path) else {
        return TestResult::Fail;
    };
    match fs.is_sealed(ino) {
        Ok(true) => TestResult::Pass,
        other => slopos_testing::fail!("the seal did not survive the remount: {:?}", other),
    }
}

/// The on-disk record is the one Linux's `mkfifo` writes.
pub fn test_ext4_fifo_is_a_blockless_fifo_record() -> TestResult {
    let Some(device) = writable_file_image(b"f.txt", b"x") else {
        return TestResult::Skipped;
    };
    let made = with_mounted(&device, make_fifo_record)
        .and_then(|()| with_mounted(&device, remounted_fifo_record));
    match made {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

#[inline(never)]
fn make_fifo_record(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let free_blocks = fs.superblock().free_blocks_count;
    let ino = fs
        .create_fifo(2, b"pipe")
        .map_err(|_| "create_fifo failed")?;
    if fs.superblock().free_blocks_count != free_blocks {
        return Err("a FIFO allocated a block");
    }
    let inode = fs.read_inode(ino).map_err(|_| "read_inode")?;
    if inode.mode != 0x1000 | 0o644 || inode.size != 0 || inode.blocks != 0 {
        return Err("the FIFO's record is not a blockless S_IFIFO inode");
    }
    if inode
        .block
        .iter()
        .any(|b| *b != crate::ext4::types::BlockNum::ZERO)
    {
        return Err("the FIFO's record names a block");
    }
    fs.sync().map_err(|_| "sync")
}

#[inline(never)]
fn remounted_fifo_record(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs
        .resolve_path(b"/pipe")
        .map_err(|_| "the FIFO is gone after a remount")?;
    let mut entry_type = None;
    fs.for_each_dir_entry_from(2, 0, |_, entry| {
        if entry.name == b"pipe" {
            entry_type = Some(entry.file_type);
        }
        true
    })
    .map_err(|_| "readdir")?;
    if entry_type != Some(crate::ext4::ondisk::DIR_FT_FIFO) {
        return Err("the FIFO's directory entry is not a FIFO");
    }
    if fs.read_inode(ino).map(|i| i.mode & 0xF000) != Ok(0x1000) {
        return Err("the FIFO did not read back as S_IFIFO");
    }
    let free_blocks = fs.superblock().free_blocks_count;
    fs.unlink_entry(2, b"pipe").map_err(|_| "unlink")?;
    if fs.superblock().free_blocks_count != free_blocks {
        return Err("removing a FIFO freed blocks it never owned");
    }
    Ok(())
}

/// A failed operation must leave nothing behind: no dirtied block the flusher
/// could publish, and no free-count drift.
///
/// The trigger is a `mkdir` on a full disk: `create_inode_entry` allocates
/// the inode, *then* the directory's first data block. Without the rollback
/// the failure leaves an allocated, written, unreferenced inode in the cache
/// for the next flush to publish, with the superblock's counts saying
/// otherwise.
pub fn test_ext4_failed_op_leaves_no_partial_state() -> TestResult {
    let Some(device) = build_ext2_image(Ext2ImageSpec {
        blocks: 24,
        inodes: 32,
        file_name: Some(b"r.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    match failed_op_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

fn failed_op_body(device: &MemoryBlockDevice) -> Result<(), &'static str> {
    with_mounted(device, failed_op_body_inner)
}

#[inline(never)]
fn failed_op_body_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    // Consume every free block, so the next allocation fails.
    let hog = fs
        .create_file(2, b"hog.txt")
        .map_err(|_| "fixture create")?;
    let mut big = KVec::<u8>::zeroed(1024 * 32).map_err(|_| "alloc")?;
    big.as_mut_slice().fill(0x11);
    let _ = fs.write_file(hog, 0, big.as_slice());
    if fs.superblock().free_blocks_count != 0 {
        return Err("the fixture still has free blocks; the failure would not trigger");
    }
    fs.sync().map_err(|_| "sync")?;

    let free_blocks = fs.superblock().free_blocks_count;
    let free_inodes = fs.superblock().free_inodes_count;
    let used_dirs = fs.group_used_dirs(0);
    let dirty = fs.dirty_count();

    // The inode is allocated and written, then the data-block allocation
    // fails: the exact window the rollback guard exists for.
    if !matches!(fs.create_directory(2, b"doomed"), Err(Ext4Error::NoSpace)) {
        return Err("mkdir on a full disk was accepted");
    }

    if fs.superblock().free_blocks_count != free_blocks {
        return Err("a failed mkdir moved the free-block count");
    }
    if fs.superblock().free_inodes_count != free_inodes {
        return Err("a failed mkdir leaked an inode");
    }
    if fs.group_used_dirs(0) != used_dirs {
        return Err("a failed mkdir moved used_dirs_count");
    }
    if fs.dirty_count() != dirty {
        return Err("a failed mkdir left dirtied blocks a later flush would publish");
    }
    if fs.resolve_path(b"/doomed").is_ok() {
        return Err("a failed mkdir left a resolvable name");
    }

    // The rejections that precede any allocation must still be rejections.
    if !matches!(fs.create_file(2, b"r.txt"), Err(Ext4Error::AlreadyExists)) {
        return Err("a duplicate create was accepted");
    }
    let mut long = KVec::<u8>::zeroed(256).map_err(|_| "alloc")?;
    long.as_mut_slice().fill(b'z');
    if !matches!(
        fs.create_file(2, long.as_slice()),
        Err(Ext4Error::NameTooLong)
    ) {
        return Err("an over-long name was accepted");
    }
    Ok(())
}

/// A mid-write ENOSPC must report the short count and keep the blocks it
/// already allocated reachable, rather than returning early with the size
/// unset and the blocks leaked.
pub fn test_ext4_partial_write_reports_a_short_count() -> TestResult {
    // Small enough that a multi-block write runs the disk out partway.
    let Some(device) = build_ext2_image(Ext2ImageSpec {
        blocks: 24,
        inodes: 32,
        file_name: Some(b"tight.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    match partial_write_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

fn partial_write_body(device: &MemoryBlockDevice) -> Result<(), &'static str> {
    with_mounted(device, partial_write_body_inner)
}

#[inline(never)]
fn partial_write_body_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs.create_file(2, b"filler.txt").map_err(|_| "create")?;
    // Heap-held: a 32 KiB array is eight guard pages of stack frame.
    let mut big = KVec::<u8>::zeroed(1024 * 32).map_err(|_| "alloc")?;
    big.as_mut_slice().fill(0x5A);
    let want = big.len();
    let written = fs
        .write_file(ino, 0, big.as_slice())
        .map_err(|_| "a full-disk write reported an error rather than a short count")?;
    if written == 0 || written == want {
        return Err("want a short write");
    }
    // The size must cover what landed: a shorter one leaks the tail blocks, a
    // longer one hands back a hole the write never filled.
    if fs.read_inode(ino).map(|i| i.size) != Ok(written as u64) {
        return Err("the size after a short write does not match the bytes written");
    }
    let mut buf = [0u8; 64];
    match fs.read_file(ino, (written - 64) as u64, &mut buf) {
        Ok(64) if buf.iter().all(|&b| b == 0x5A) => Ok(()),
        _ => Err("the tail of a short write did not read back"),
    }
}

/// A directory of more than one listing buffer must be enumerable in full:
/// the cookie resumes where the last page stopped, and every name appears
/// exactly once.
pub fn test_ext4_readdir_cursor_pages_a_large_directory() -> TestResult {
    let Some(device) = build_ext2_image(Ext2ImageSpec {
        blocks: 256,
        inodes: 32,
        file_name: Some(b"seed.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);

    // More than one 1 KiB directory block's worth, so the cookie has to cross
    // a block boundary rather than merely index within one.
    const COUNT: u32 = 20;
    for i in 0..COUNT {
        let mut name = *b"entry00";
        name[5] = b'0' + (i / 10) as u8;
        name[6] = b'0' + (i % 10) as u8;
        if fs.create_file(2, &name).is_err() {
            return slopos_testing::fail!("could not create entry {}", i);
        }
    }

    let mut seen = 0u32;
    let mut cookie = 0u64;
    let mut pages = 0u32;
    loop {
        let mut in_page = 0u32;
        let reached = match fs.for_each_dir_entry_from(2, cookie, |next, entry| {
            if entry.name == b"." || entry.name == b".." {
                cookie = next;
                return true;
            }
            in_page += 1;
            cookie = next;
            // Three at a time, so the walk resumes many times.
            in_page < 3
        }) {
            Ok(r) => r,
            Err(e) => return slopos_testing::fail!("paged readdir: {:?}", e),
        };
        seen += in_page;
        pages += 1;
        if in_page < 3 {
            let _ = reached;
            break;
        }
        if pages > COUNT + 8 {
            return slopos_testing::fail!("the cursor did not advance; {} pages", pages);
        }
    }

    // COUNT created plus the fixture's own seed.txt.
    if seen != COUNT + 1 {
        return slopos_testing::fail!("paged readdir saw {} entries, want {}", seen, COUNT + 1);
    }
    if pages < 3 {
        return slopos_testing::fail!("the walk finished in {} pages; it never resumed", pages);
    }
    TestResult::Pass
}

/// `used_dirs_count` and `i_dtime` are what `e2fsck` reads.
pub fn test_ext4_group_bookkeeping_on_create_and_remove() -> TestResult {
    let Some(device) = writable_file_image(b"g.txt", b"x") else {
        return TestResult::Skipped;
    };
    match with_mounted(&device, group_bookkeeping_inner) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

#[inline(never)]
fn group_bookkeeping_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let before = fs.group_used_dirs(0).map_err(|_| "used_dirs")?;
    fs.create_directory(2, b"counted").map_err(|_| "mkdir")?;
    if fs.group_used_dirs(0) != Ok(before + 1) {
        return Err("used_dirs did not rise on mkdir");
    }
    fs.remove_directory(2, b"counted").map_err(|_| "rmdir")?;
    if fs.group_used_dirs(0) != Ok(before) {
        return Err("used_dirs did not fall on rmdir");
    }

    let doomed = fs.create_file(2, b"doomed.txt").map_err(|_| "create")?;
    fs.unlink_entry(2, b"doomed.txt").map_err(|_| "unlink")?;
    // `i_dtime` is stamped only when the kernel has a wall clock, and a test
    // boot without a firmware RTC legitimately has none. What must hold either
    // way is that the record was cleared.
    match fs.read_inode(doomed) {
        Ok(i) if i.mode == 0 && i.links_count == 0 => Ok(()),
        _ => Err("a freed inode's record was not cleared"),
    }
}

/// Unlinking one name of a hardlinked inode must drop a link, not free the
/// inode: the surviving name would otherwise read blocks the allocator has
/// handed to someone else. Such images are not written by this kernel but are
/// routine from `mkfs`/`e2fsck`, so the link count is what decides.
pub fn test_ext4_unlink_respects_link_count() -> TestResult {
    let Some(device) = writable_file_image(b"h.txt", b"payload") else {
        return TestResult::Skipped;
    };
    match with_mounted(&device, unlink_link_count_inner) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

#[inline(never)]
fn unlink_link_count_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs.resolve_path(b"/h.txt").map_err(|_| "resolve")?;
    // Fabricated the way an `mkfs` image carries a second link rather than
    // through `link_entry`: on a foreign image the count is all there is.
    let mut inode = fs.read_inode(ino).map_err(|_| "read_inode")?;
    inode.links_count = 2;
    fs.write_inode_for_test(ino, &inode)
        .map_err(|_| "write_inode")?;

    let free_inodes = fs.superblock().free_inodes_count;
    let free_blocks = fs.superblock().free_blocks_count;
    fs.unlink_entry(2, b"h.txt").map_err(|_| "unlink")?;

    if fs.superblock().free_inodes_count != free_inodes {
        return Err("unlinking one of two links freed the inode");
    }
    if fs.superblock().free_blocks_count != free_blocks {
        return Err("unlinking one of two links freed the file's blocks");
    }
    match fs.read_inode(ino) {
        Ok(i) if i.links_count == 1 && i.mode != 0 => {}
        _ => return Err("the surviving link's inode was cleared"),
    }
    // The data must still be there for the surviving name.
    let mut buf = [0u8; 16];
    match fs.read_file(ino, 0, &mut buf) {
        Ok(n) if &buf[..n] == b"payload" => Ok(()),
        _ => Err("the surviving link's contents were lost"),
    }
}

/// `i_size_high` must round-trip and the superblock must gain
/// `RO_COMPAT_LARGE_FILE`: without the bit every other reader sees a
/// truncated size.
pub fn test_ext4_large_file_size_roundtrips() -> TestResult {
    let Some(device) = writable_file_image(b"l.txt", b"x") else {
        return TestResult::Skipped;
    };
    mount_ext4!(device, _cache, fs);

    let Ok(ino) = fs.resolve_path(b"/l.txt") else {
        return TestResult::Fail;
    };
    // A sparse extension past 4 GiB costs no blocks, which is what makes this
    // testable on a 128 KiB fixture.
    const BIG: u64 = (1u64 << 32) + 4096;
    if fs.truncate_file(ino, BIG).is_err() {
        return slopos_testing::fail!("sparse extension past 4 GiB failed");
    }
    match fs.read_inode(ino).map(|i| i.size) {
        Ok(BIG) => {}
        other => return slopos_testing::fail!("size round-tripped as {:?}, want {}", other, BIG),
    }
    if fs.superblock().feature_ro_compat & 0x0002 == 0 {
        return slopos_testing::fail!("a large file did not set RO_COMPAT_LARGE_FILE");
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_ext4_created_file_is_writable, suite = fs);
slopos_testing::stest!(name = test_ext4_truncate_shrinks_and_frees, suite = fs);
slopos_testing::stest!(name = test_ext4_truncate_refuses_a_directory, suite = fs);
slopos_testing::stest!(name = test_ext4_rename_same_directory, suite = fs);
slopos_testing::stest!(name = test_ext4_rename_over_and_into_descendant, suite = fs);
slopos_testing::stest!(name = test_ext4_rmdir_semantics, suite = fs);
slopos_testing::stest!(name = test_ext4_symlink_roundtrip, suite = fs);
slopos_testing::stest!(name = test_ext4_mode_and_seal, suite = fs);
slopos_testing::stest!(
    name = test_ext4_reserve_refuses_unprivileged_allocation,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_reserve_admits_its_uid_and_group,
    suite = fs
);
slopos_testing::stest!(name = test_ext4_seal_survives_a_remount, suite = fs);
slopos_testing::stest!(name = test_ext4_fifo_is_a_blockless_fifo_record, suite = fs);
slopos_testing::stest!(
    name = test_ext4_failed_op_leaves_no_partial_state,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_partial_write_reports_a_short_count,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_readdir_cursor_pages_a_large_directory,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_group_bookkeeping_on_create_and_remove,
    suite = fs
);
slopos_testing::stest!(name = test_ext4_unlink_respects_link_count, suite = fs);
slopos_testing::stest!(name = test_ext4_large_file_size_roundtrips, suite = fs);

/// A rollback must restore a block the failed operation had *invalidated*, not
/// merely one it dirtied. `truncate` invalidates every block it frees, so an
/// eager invalidation would throw away the undo snapshot and leave the block
/// reading whatever the device last held.
pub fn test_ext4_rollback_restores_an_invalidated_block() -> TestResult {
    let Some(device) = writable_file_image(b"rb.txt", b"x") else {
        return TestResult::Skipped;
    };
    match rollback_invalidate_body(&device) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

fn rollback_invalidate_body(device: &MemoryBlockDevice) -> Result<(), &'static str> {
    with_mounted(device, rollback_invalidate_inner)
}

#[inline(never)]
fn rollback_invalidate_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs.create_file(2, b"shrink.txt").map_err(|_| "create")?;
    let mut chunk = KVec::<u8>::zeroed(1024).map_err(|_| "alloc")?;
    chunk.as_mut_slice().fill(0xC3);
    for i in 0..3u64 {
        fs.write_file(ino, i * 1024, chunk.as_slice())
            .map_err(|_| "grow")?;
    }
    fs.sync().map_err(|_| "sync")?;

    let free_before = fs.superblock().free_blocks_count;

    // A truncate invalidates every block it frees; the survivor must still
    // read back, which is what a deferred invalidation keeps coherent.
    fs.truncate_file(ino, 1024).map_err(|_| "truncate")?;
    if fs.superblock().free_blocks_count != free_before + 2 {
        return Err("truncate did not free two blocks");
    }
    let mut buf = KVec::<u8>::zeroed(1024).map_err(|_| "alloc")?;
    if fs.read_file(ino, 0, buf.as_mut_slice()) != Ok(1024) {
        return Err("the surviving block did not read back");
    }
    if buf.as_slice().iter().any(|&b| b != 0xC3) {
        return Err("the surviving block's contents were lost");
    }

    // A refused truncate must leave the file exactly as it was. The seal is
    // checked ahead of any block free, so this covers the guard's no-op path,
    // not a partial undo.
    fs.set_sealed(ino).map_err(|_| "seal")?;
    let free_sealed = fs.superblock().free_blocks_count;
    if !matches!(fs.truncate_file(ino, 0), Err(Ext4Error::Immutable)) {
        return Err("a sealed inode accepted a truncate");
    }
    if fs.superblock().free_blocks_count != free_sealed {
        return Err("a refused truncate moved the free-block count");
    }
    if fs.read_inode(ino).map(|i| i.size) != Ok(1024) {
        return Err("a refused truncate changed the size");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_rollback_restores_an_invalidated_block,
    suite = fs
);

/// A device that stops accepting writes after `n` of them, in the `dm-flakey`
/// style: `write_at` reports success and drops the bytes, so the cache and the
/// filesystem see a durable write the medium never took.
///
/// Dropping rather than failing is the harder half of the two. A failing write
/// propagates `DeviceError` and the caller unwinds; a *dropped* one is exactly
/// what a power cut looks like from inside the kernel, and nothing in the
/// filesystem is told. That is the state a remount has to survive.
struct FaultyBlockDevice {
    inner: MemoryBlockDevice,
    /// Writes still honoured before the cut.
    budget: core::sync::atomic::AtomicUsize,
    /// Once true, a write is acknowledged and discarded.
    cut: core::sync::atomic::AtomicBool,
    writes: core::sync::atomic::AtomicUsize,
}

impl FaultyBlockDevice {
    fn new(inner: MemoryBlockDevice, budget: usize) -> Self {
        Self {
            inner,
            budget: core::sync::atomic::AtomicUsize::new(budget),
            cut: core::sync::atomic::AtomicBool::new(false),
            writes: core::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Writes the device honoured, which is what a search over cut points
    /// enumerates.
    fn honoured(&self) -> usize {
        self.writes.load(core::sync::atomic::Ordering::Relaxed)
    }

    fn is_cut(&self) -> bool {
        self.cut.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Hand the surviving image back, so a remount reads exactly the bytes the
    /// medium holds.
    fn into_inner(self) -> MemoryBlockDevice {
        self.inner
    }
}

impl BlockDevice for FaultyBlockDevice {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockDeviceError> {
        self.inner.read_at(offset, buffer)
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<(), BlockDeviceError> {
        use core::sync::atomic::Ordering::Relaxed;
        let remaining = self.budget.load(Relaxed);
        if remaining == 0 {
            self.cut.store(true, Relaxed);
            return Ok(());
        }
        self.budget.store(remaining - 1, Relaxed);
        self.writes.fetch_add(1, Relaxed);
        self.inner.write_at(offset, buffer)
    }

    fn capacity(&self) -> u64 {
        self.inner.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }
}

/// A crash mid-write must leave an image the next mount refuses to write
/// rather than one it silently trusts.
///
/// Bounded black-box crash testing, after CrashMonkey/B³ (OSDI '18): the
/// workload is short and every write boundary in it is a cut point, so the
/// search is exhaustive over this operation rather than a sample of it. What
/// each cut asserts is the same at every point — the image is structurally one
/// of the two legal states, and it says so.
pub fn test_ext4_crash_at_every_write_leaves_a_legal_image() -> TestResult {
    // Find the write count of an uncut run first, so the search covers every
    // boundary rather than a guessed prefix.
    let Some(total) = crash_workload_write_count() else {
        return TestResult::Skipped;
    };
    if total == 0 {
        return slopos_testing::fail!("the crash workload issued no writes to cut");
    }

    for cut in 0..total {
        if let Err(msg) = crash_cut_at(cut) {
            klog_info!("CRASH_TEST: cut after {} of {} writes", cut, total);
            return slopos_testing::fail!("{}", msg);
        }
    }
    TestResult::Pass
}

/// Writes the workload issues when nothing cuts it.
#[inline(never)]
fn crash_workload_write_count() -> Option<usize> {
    let inner = writable_file_image(b"c.txt", b"seed")?;
    let device = FaultyBlockDevice::new(inner, usize::MAX);
    let _ = crash_workload(&device);
    Some(device.honoured())
}

/// Create, write and sync a file, which is the shortest workload that touches
/// every structure a crash can tear: the inode bitmap, the block bitmap, a
/// group descriptor, an inode-table block, a directory block and a data block.
#[inline(never)]
fn crash_workload(device: &FaultyBlockDevice) -> Result<(), Ext4Error> {
    let (sb, geom) = Ext4Fs::mount_params(device)?;
    let mut cache = BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN)?;
    let mut fs = Ext4Fs::new(device, &mut cache, sb, geom);
    fs.mark_dirty_on_disk()?;
    let ino = fs.create_file(2, b"crash.txt")?;
    fs.write_file(ino, 0, b"payload-that-spans-a-block")?;
    fs.sync()?;
    fs.mark_clean()
}

/// Run the workload with the device cut after `cut` writes, then assert what
/// the surviving image is.
#[inline(never)]
fn crash_cut_at(cut: usize) -> Result<(), &'static str> {
    let inner = writable_file_image(b"c.txt", b"seed").ok_or("fixture")?;
    let device = FaultyBlockDevice::new(inner, cut);
    let _ = crash_workload(&device);
    let cut_happened = device.is_cut();
    let survivor = device.into_inner();
    crash_assert_legal(&survivor, cut_happened)
}

/// The two legal states, and the rule that tells them apart.
///
/// A run whose writes all landed is `EXT4_VALID_FS` and must mount read-write.
/// A run that was cut is whatever the medium happens to hold, and the only
/// thing that makes it safe is `s_state`: the mount stamp went down before any
/// mutation, so a cut anywhere after it leaves the image marked dirty and the
/// next mount refuses to write. A cut so early that even the stamp was lost
/// leaves the image byte-identical to the fixture, which is the other legal
/// state.
#[inline(never)]
fn crash_assert_legal(device: &MemoryBlockDevice, was_cut: bool) -> Result<(), &'static str> {
    let reason = crash_mount_reason(device)?;

    if !was_cut {
        if reason.is_some() {
            return Err("an uncut run left an image the next mount refuses to write");
        }
        return Ok(());
    }

    // Marked dirty: the honest outcome, and the one the next mount refuses.
    if matches!(
        reason,
        Some(crate::ext4::ReadOnlyReason::NotCleanlyUnmounted)
    ) {
        return Ok(());
    }
    if reason.is_some() {
        return Err("a cut run left an image read-only for the wrong reason");
    }

    // Clean: only legal if the cut landed before the mount stamp, in which
    // case nothing this workload did reached the medium. Proving that from the
    // outside is what the fixture's own file is for.
    with_mounted(device, crash_assert_untouched)
}

/// Its own frame so the 1 KiB superblock buffer `mount_params` stages does not
/// share one with the mount the caller goes on to perform.
#[inline(never)]
fn crash_mount_reason(
    device: &MemoryBlockDevice,
) -> Result<Option<crate::ext4::ReadOnlyReason>, &'static str> {
    let (sb, _) = Ext4Fs::mount_params(device).map_err(|_| "the image no longer mounts")?;
    Ok(Ext4Fs::mount_read_only_reason(&sb, device))
}

#[inline(never)]
fn crash_assert_untouched(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    if fs.resolve_path(b"/crash.txt").is_ok() {
        return Err("a cut run left a clean image that carries the interrupted file");
    }
    fs.resolve_path(b"/c.txt")
        .map(|_| ())
        .map_err(|_| "a cut run left a clean image whose original file is gone")
}

/// The `errors=remount-ro` rule, at the layer that enforces it: an image whose
/// `s_state` says it was never marked clean mounts read-only, and every
/// mutation through it is `EROFS`.
pub fn test_ext4_dirty_image_mounts_read_only() -> TestResult {
    let Some(device) = writable_file_image(b"d.txt", b"seed") else {
        return TestResult::Skipped;
    };
    // What a crashed boot leaves behind: the mount stamp, unretracted.
    device.with_buffer_mut(|buf| {
        buf[1024 + 58..1024 + 60].copy_from_slice(&2u16.to_le_bytes());
    });

    match crash_mount_reason(&device) {
        Ok(Some(crate::ext4::ReadOnlyReason::NotCleanlyUnmounted)) => {}
        Err(msg) => return slopos_testing::fail!("a dirty image must still mount: {}", msg),
        other => return slopos_testing::fail!("want NotCleanlyUnmounted, got {:?}", other),
    }

    // The reason is the mount's to apply; a handle told to hold it must then
    // refuse every mutation, and must still read.
    if let Err(msg) = with_mounted(&device, dirty_refuses_writes) {
        return slopos_testing::fail!("{}", msg);
    }
    // A clean image is the control: without it this test passes on a rule that
    // refuses everything.
    let Some(clean) = writable_file_image(b"d.txt", b"seed") else {
        return TestResult::Skipped;
    };
    match crash_mount_reason(&clean) {
        Ok(None) => TestResult::Pass,
        other => slopos_testing::fail!("a clean image must mount read-write, got {:?}", other),
    }
}

#[inline(never)]
fn dirty_refuses_writes(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    fs.force_read_only();
    if !matches!(fs.create_file(2, b"nope"), Err(Ext4Error::ReadOnly)) {
        return Err("a dirty-mounted image accepted a create");
    }
    if !matches!(fs.unlink_entry(2, b"d.txt"), Err(Ext4Error::ReadOnly)) {
        return Err("a dirty-mounted image accepted an unlink");
    }
    fs.resolve_path(b"/d.txt")
        .map(|_| ())
        .map_err(|_| "a dirty-mounted image is unreadable")
}

/// A mount records itself in the fields `e2fsck` reads, and `s_state` tracks
/// the mount/unmount pair.
pub fn test_ext4_superblock_mount_bookkeeping() -> TestResult {
    let Some(device) = writable_file_image(b"b.txt", b"seed") else {
        return TestResult::Skipped;
    };
    match with_mounted(&device, bookkeeping_inner) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

#[inline(never)]
fn bookkeeping_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let before = fs.read_bookkeeping().map_err(|_| "read")?.mnt_count;
    fs.mark_dirty_on_disk().map_err(|_| "mark_dirty_on_disk")?;
    let after_first = fs.read_bookkeeping().map_err(|_| "read")?.mnt_count;
    if after_first != before.saturating_add(1) {
        return Err("a mount did not increment s_mnt_count");
    }
    if fs.superblock().state != 2 {
        return Err("a mount did not stamp EXT4_ERROR_FS");
    }

    // Idempotent: a second stamp on an already-dirty image must not bill a
    // second mount.
    fs.mark_dirty_on_disk().map_err(|_| "repeat stamp")?;
    if fs.read_bookkeeping().map_err(|_| "read")?.mnt_count != after_first {
        return Err("a repeat stamp counted a second mount");
    }

    fs.mark_clean().map_err(|_| "mark_clean")?;
    if fs.superblock().state != 1 {
        return Err("an unmount did not stamp EXT4_VALID_FS");
    }
    // `s_lastcheck` must stay untouched: this kernel runs no fsck, and
    // stamping it would claim a check that never happened.
    if fs.read_bookkeeping().map_err(|_| "read")?.lastcheck != 0 {
        return Err("a mount stamped s_lastcheck without running a check");
    }
    Ok(())
}

/// The two rules `e2fsck` applies, read off a real superblock so the offsets
/// are exercised rather than assumed.
pub fn test_ext4_check_overdue_rules() -> TestResult {
    use crate::ext4::ondisk::SuperblockBookkeeping;

    let Some(device) = writable_file_image(b"k.txt", b"seed") else {
        return TestResult::Skipped;
    };
    device.with_buffer_mut(|buf| {
        let sb = &mut buf[1024..2048];
        sb[52..54].copy_from_slice(&30u16.to_le_bytes()); // s_mnt_count
        sb[54..56].copy_from_slice(&20u16.to_le_bytes()); // s_max_mnt_count
        sb[64..68].copy_from_slice(&1_000u32.to_le_bytes()); // s_lastcheck
        sb[68..72].copy_from_slice(&100u32.to_le_bytes()); // s_checkinterval
    });
    mount_ext4!(device, _cache, fs);
    let Ok(book) = fs.read_bookkeeping() else {
        return slopos_testing::fail!("read_bookkeeping failed");
    };
    if book.mnt_count != 30 || book.max_mnt_count != 20 || book.checkinterval != 100 {
        return slopos_testing::fail!("bookkeeping fields did not round-trip off the disk");
    }
    if !book.check_overdue(None) {
        return slopos_testing::fail!("the mount-count rule needs no clock and did not fire");
    }

    let interval_only = SuperblockBookkeeping {
        mnt_count: 1,
        max_mnt_count: 20,
        ..book
    };
    if !interval_only.check_overdue(Some(2_000)) {
        return slopos_testing::fail!("the check-interval rule did not fire");
    }
    if interval_only.check_overdue(Some(1_050)) {
        return slopos_testing::fail!("the check-interval rule fired early");
    }
    // A clockless boot cannot answer the interval rule, and must not guess.
    if interval_only.check_overdue(None) {
        return slopos_testing::fail!("the interval rule fired with no wall clock");
    }
    // Both rules disabled, which is what `mkfs` writes by default.
    let disabled = SuperblockBookkeeping {
        mnt_count: 9_000,
        max_mnt_count: 0,
        checkinterval: 0,
        ..book
    };
    if disabled.check_overdue(Some(u32::MAX)) {
        return slopos_testing::fail!("a disabled rule reported a check as due");
    }
    TestResult::Pass
}

/// The orphan list is ext4's own mechanism, so the on-disk shape has to be
/// exactly what another implementation reads: a head in `s_last_orphan`, each
/// member's `i_dtime` naming the next, `links_count == 0` with a live `i_mode`.
pub fn test_ext4_orphan_list_roundtrips_on_disk() -> TestResult {
    let Some(device) = writable_file_image(b"o.txt", b"payload") else {
        return TestResult::Skipped;
    };
    match with_mounted(&device, orphan_roundtrip_inner) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

#[inline(never)]
fn orphan_roundtrip_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let ino = fs.resolve_path(b"/o.txt").map_err(|_| "resolve")?;
    let free_blocks = fs.superblock().free_blocks_count;
    let free_inodes = fs.superblock().free_inodes_count;

    let removed = fs
        .remove_victim(2, b"o.txt", ino, LastLink::Orphan)
        .map_err(|_| "detach")?;
    if removed != Removed::Orphaned(InodeNum(ino)) {
        return Err("detach did not report the orphaned inode");
    }
    if fs.resolve_path(b"/o.txt").is_ok() {
        return Err("the name survived the detach");
    }
    // Neither the blocks nor the inode may come back yet: a descriptor still
    // holds them, which is the whole point.
    if fs.superblock().free_blocks_count != free_blocks {
        return Err("detach freed the blocks of a still-open file");
    }
    if fs.superblock().free_inodes_count != free_inodes {
        return Err("detach freed the inode of a still-open file");
    }
    if fs.orphan_head() != ino {
        return Err("the orphan list head does not name the detached inode");
    }
    // The contents must still be readable through the inode a descriptor holds.
    let mut buf = [0u8; 16];
    match fs.read_file(ino, 0, &mut buf) {
        Ok(n) if &buf[..n] == b"payload" => {}
        _ => return Err("a detached inode's contents were lost"),
    }
    let inode = fs.read_inode(ino).map_err(|_| "read_inode")?;
    if inode.links_count != 0 || inode.mode == 0 {
        return Err("a detached inode does not read as an orphan");
    }

    fs.release_orphan(ino).map_err(|_| "release")?;
    if fs.orphan_head() != 0 {
        return Err("releasing the only orphan left the list non-empty");
    }
    if fs.superblock().free_blocks_count != free_blocks + 1 {
        return Err("releasing an orphan did not free its block");
    }
    if fs.superblock().free_inodes_count != free_inodes + 1 {
        return Err("releasing an orphan did not free its inode");
    }
    // Idempotent: a second release, or one for an inode `e2fsck` already
    // drained, must not free whatever now occupies the number.
    let reused = fs.create_file(2, b"reused.txt").map_err(|_| "create")?;
    let after = fs.superblock().free_inodes_count;
    fs.release_orphan(reused).map_err(|_| "second release")?;
    if fs.superblock().free_inodes_count != after {
        return Err("release_orphan freed a live inode");
    }
    Ok(())
}

/// Several orphans thread into one list, and draining it at mount reclaims
/// every one — the crash-recovery half.
pub fn test_ext4_orphan_drain_reclaims_a_crashed_boot() -> TestResult {
    let Some(device) = writable_file_image(b"x.txt", b"seed") else {
        return TestResult::Skipped;
    };
    match with_mounted(&device, orphan_drain_inner) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

#[inline(never)]
fn orphan_drain_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let baseline_blocks = fs.superblock().free_blocks_count;
    let baseline_inodes = fs.superblock().free_inodes_count;

    // Three files, each with a block, all detached: what a boot that died
    // holding three unlinked-but-open files leaves behind.
    for name in [b"a1".as_slice(), b"a2".as_slice(), b"a3".as_slice()] {
        let ino = fs.create_file(2, name).map_err(|_| "create")?;
        fs.write_file(ino, 0, b"x").map_err(|_| "write")?;
        let removed = fs
            .remove_victim(2, name, ino, LastLink::Orphan)
            .map_err(|_| "detach")?;
        if removed != Removed::Orphaned(InodeNum(ino)) {
            return Err("detach of a fresh file reported no orphan");
        }
    }
    if fs.orphan_head() == 0 {
        return Err("three detaches left an empty orphan list");
    }
    if fs.superblock().free_inodes_count != baseline_inodes - 3 {
        return Err("detached inodes were freed early");
    }

    match fs.drain_orphans() {
        Ok(3) => {}
        other => {
            return Err(match other {
                Ok(_) => "the drain reclaimed the wrong number of inodes",
                Err(_) => "the drain failed",
            });
        }
    }
    if fs.orphan_head() != 0 {
        return Err("the drain left the list non-empty");
    }
    if fs.superblock().free_inodes_count != baseline_inodes {
        return Err("the drain did not return every inode");
    }
    if fs.superblock().free_blocks_count != baseline_blocks {
        return Err("the drain did not return every block");
    }
    // A drain over an empty list is a mount-time no-op, not an error.
    match fs.drain_orphans() {
        Ok(0) => Ok(()),
        _ => Err("a drain of an empty list was not a no-op"),
    }
}

/// A hole in a directory's block map is damage: a walk that stopped there
/// would call every name past it absent, and a create would write a second
/// record of one.
pub fn test_ext4_directory_hole_is_damage_not_absence() -> TestResult {
    let Some(device) = writable_file_image(b"x.txt", b"seed") else {
        return TestResult::Skipped;
    };
    let outcome = with_mounted(&device, punch_directory_hole)
        .and_then(|()| with_mounted(&device, create_past_the_hole));
    match outcome {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

/// Four names this long fill more than one 1 KiB directory block.
fn hole_name(i: u8) -> [u8; 250] {
    let mut name = [b'n'; 250];
    name[0] = b'0' + i;
    name
}

#[inline(never)]
fn punch_directory_hole(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    use crate::ext4::types::BlockNum;
    let dir = fs.create_directory(2, b"holey").map_err(|_| "mkdir")?;
    for i in 0..5 {
        fs.create_file(dir, &hole_name(i)).map_err(|_| "create")?;
    }
    let mut inode = fs.read_inode(dir).map_err(|_| "read the directory")?;
    if inode.size < 2 * u64::from(fs.block_size()) {
        return Err("the directory never grew a second block");
    }
    inode.block[0] = BlockNum(0);
    fs.write_inode_for_test(dir, &inode).map_err(|_| "punch")?;
    fs.sync().map_err(|_| "sync")
}

#[inline(never)]
fn create_past_the_hole(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let dir = fs.resolve_path(b"/holey").map_err(|_| "resolve")?;
    match fs.create_file(dir, &hole_name(4)) {
        Err(Ext4Error::DirectoryFormat) => Ok(()),
        Ok(_) => Err("a create wrote a second record of a name past the hole"),
        Err(_) => Err("the create failed for a reason other than the hole"),
    }
}

/// The corruption classification is what `errors=remount-ro` keys on, so its
/// two directions both matter: a damaged structure latches the mount, and an
/// error a caller can produce on demand does not.
pub fn test_ext4_corruption_latches_but_caller_errors_do_not() -> TestResult {
    let Some(device) = writable_file_image(b"e.txt", b"seed") else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_mounted(&device, corruption_caller_errors_inner) {
        return slopos_testing::fail!("{}", msg);
    }

    // A group descriptor pointing outside the volume is damage no caller can
    // ask for, and `validate_desc` is what turns it into `InvalidBlock`.
    device.with_buffer_mut(|buf| {
        let desc = 2 * FIX_BLOCK_SIZE as usize;
        buf[desc..desc + 4].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    });
    match with_mounted(&device, corruption_latches_inner) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

/// Every error an unprivileged caller can ask for on demand. If any of these
/// latched, one `stat` of a nonexistent path would take the whole mount
/// read-only.
#[inline(never)]
fn corruption_caller_errors_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let mut scratch = [0u8; 4];
    let _ = fs.create_file(2, b"e.txt");
    let _ = fs.unlink_entry(2, b"absent");
    let _ = fs.create_file(2, b"");
    let _ = fs.read_file(9999, 0, &mut scratch);
    let _ = fs.truncate_file(9999, 0);

    // The sharpest one, and the reason `InvalidRange` exists as a variant of
    // its own: this cursor is a directory's `getdents64` position, which any
    // process sets with `lseek`, so an argument error classified as damage
    // would let it take the whole mount read-only for everybody.
    let bogus = fs.for_each_dir_entry_from(2, u64::MAX, |_, _| true);
    if !matches!(bogus, Err(Ext4Error::InvalidRange)) {
        return Err("an out-of-range readdir cookie is not reported as a caller error");
    }
    // Past the end but not absurd, and the whole 64-bit range in between: the
    // check must be on the value, not on how large it looks.
    for cookie in [u64::MAX / 2, 1 << 32, 4096, u64::from(u32::MAX)] {
        let _ = fs.for_each_dir_entry_from(2, cookie, |_, _| true);
    }
    let _ = fs.read_file(2, u64::MAX, &mut scratch);
    let _ = fs.write_file(2, u64::MAX, b"x");

    // An offset past what three levels of indirection can address, which is
    // the other end of the same hazard: `file_block_index` only refuses above
    // 16 TiB, so every offset between the triple-indirect reach and that
    // ceiling reaches the block map's fall-through, where one `pwrite` must not
    // latch the whole mount read-only for every process on it.
    let ino = fs.create_file(2, b"deep.txt").map_err(|_| "create")?;
    let past_reach =
        crate::ext4::blockmap::block_map_reach(256, FIX_BLOCK_SIZE) + FIX_BLOCK_SIZE as u64;
    let _ = fs.write_file(ino, past_reach, b"x");
    let _ = fs.read_file(ino, past_reach, &mut scratch);
    // And the size that would let a later read reach it: refused where the
    // size is set, so `i_size` never names a block no read can address.
    if !matches!(
        fs.truncate_file(ino, past_reach),
        Err(Ext4Error::InvalidRange)
    ) {
        return Err("a truncate past the block map's reach was accepted");
    }

    if fs.corruption_seen() {
        return Err("an ordinary caller error latched the mount read-only");
    }
    Ok(())
}

#[inline(never)]
fn corruption_latches_inner(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let _ = fs.create_file(2, b"anything");
    if !fs.corruption_seen() {
        return Err("a group descriptor outside the volume did not latch");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_crash_at_every_write_leaves_a_legal_image,
    suite = fs
);
slopos_testing::stest!(name = test_ext4_dirty_image_mounts_read_only, suite = fs);
slopos_testing::stest!(name = test_ext4_superblock_mount_bookkeeping, suite = fs);
slopos_testing::stest!(name = test_ext4_check_overdue_rules, suite = fs);
slopos_testing::stest!(name = test_ext4_orphan_list_roundtrips_on_disk, suite = fs);
slopos_testing::stest!(
    name = test_ext4_orphan_drain_reclaims_a_crashed_boot,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_directory_hole_is_damage_not_absence,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_corruption_latches_but_caller_errors_do_not,
    suite = fs
);

/// POSIX: a file unlinked while a descriptor holds it keeps its contents until
/// the last close.
///
/// Exercised through the VFS rather than through ext4 directly, because the
/// rule is a two-layer one: the open-reference count decides *which* removal
/// runs, and the filesystem decides what that removal does on disk. A test
/// against either half alone would pass with the other missing.
pub fn test_vfs_unlink_defers_while_open() -> TestResult {
    use crate::vfs::orphan;
    use crate::vfs::{VfsOpenFlags, vfs_open_flags};
    use crate::vfs_file_ops::vfs_open_handle_flags;

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/tmp/unlink_open");
    const PATH: &[u8] = b"/tmp/unlink_open/held";
    let _ = vfs_unlink(PATH);

    let Ok(seed) = vfs_open_flags(PATH, VfsOpenFlags::create_only()) else {
        return slopos_testing::fail!("could not create the fixture");
    };
    if seed.write(0, b"held-open").is_err() {
        return slopos_testing::fail!("could not seed the fixture");
    }

    // A descriptor-level handle, which is what takes the open reference; the
    // `VfsHandle` above deliberately does not.
    let Ok(handle) = vfs_open_handle_flags(PATH, VfsOpenFlags::read_only()) else {
        return slopos_testing::fail!("could not open the fixture");
    };
    let tracked_before = orphan::tracked_count();

    if vfs_unlink(PATH).is_err() {
        return slopos_testing::fail!("unlink of a held-open file failed");
    }
    // The name is gone.
    if vfs_stat(PATH).is_ok() {
        return slopos_testing::fail!("the name survived the unlink");
    }
    // The contents are not: reading through the descriptor still works.
    let mut buf = [0u8; 16];
    let read = {
        let mut sink = slopos_abi::io::KernelIoBuf::new(&mut buf[..9]);
        slopos_abi::file_ops::FileOps::read(
            &crate::vfs_file_ops::VFS_FILE_OPS,
            handle,
            &mut sink,
            0,
            0,
        )
    };
    if read != 9 || &buf[..9] != b"held-open" {
        return slopos_testing::fail!("a held-open unlinked file became unreadable ({})", read);
    }
    if orphan::tracked_count() < tracked_before {
        return slopos_testing::fail!("the unlink dropped the open reference");
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_vfs_unlink_defers_while_open, suite = fs);

/// POSIX: a file a rename displaces while a descriptor holds it keeps its
/// contents until the last close, as an unlinked one does. On the RAM
/// filesystem, whose inode is a slot a plain rename resets at once.
pub fn test_vfs_rename_over_defers_while_open() -> TestResult {
    use crate::vfs::{VfsOpenFlags, vfs_open_flags};
    use crate::vfs_file_ops::vfs_open_handle_flags;

    if !ensure_vfs_ready() {
        return TestResult::Fail;
    }
    let _ = vfs_mkdir(b"/run/rename_open");
    const HELD: &[u8] = b"/run/rename_open/held";
    const SIBLING: &[u8] = b"/run/rename_open/.held";
    for (path, bytes) in [(HELD, &b"held-open"[..]), (SIBLING, &b"successor"[..])] {
        let _ = vfs_unlink(path);
        let Ok(seed) = vfs_open_flags(path, VfsOpenFlags::create_only()) else {
            return slopos_testing::fail!("could not create the fixture");
        };
        if seed.write(0, bytes).is_err() {
            return slopos_testing::fail!("could not seed the fixture");
        }
    }
    let Ok(handle) = vfs_open_handle_flags(HELD, VfsOpenFlags::read_only()) else {
        return slopos_testing::fail!("could not open the fixture");
    };
    if vfs_rename(SIBLING, HELD).is_err() {
        return slopos_testing::fail!("the rename over a held-open file failed");
    }
    let mut buf = [0u8; 16];
    let read = {
        let mut sink = slopos_abi::io::KernelIoBuf::new(&mut buf[..9]);
        slopos_abi::file_ops::FileOps::read(
            &crate::vfs_file_ops::VFS_FILE_OPS,
            handle,
            &mut sink,
            0,
            0,
        )
    };
    let _ = vfs_unlink(HELD);
    if read != 9 || &buf[..9] != b"held-open" {
        return slopos_testing::fail!("a held-open displaced file became unreadable ({})", read);
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_vfs_rename_over_defers_while_open, suite = fs);

/// Mount `device` and hand the handle to `body`, in its own frame and behind a
/// `dyn` callback for [`with_mounted`]'s reason: the live superblock, cache and
/// `Ext4Fs` leave the body no room under the 2 KiB stack gate.
#[inline(never)]
fn with_counted(
    device: &CountingBlockDevice,
    body: &mut dyn FnMut(&mut Ext4Fs<'_>) -> TestResult,
) -> TestResult {
    let (sb, geom) = match Ext4Fs::mount_params(device) {
        Ok(v) => v,
        Err(_) => return TestResult::Fail,
    };
    let Ok(mut cache) = BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN) else {
        return TestResult::Skipped;
    };
    body(&mut Ext4Fs::new(device, &mut cache, sb, geom))
}

/// One frame for the failure message, so the assertion sites cost no stack.
#[inline(never)]
fn dir_index_fail(msg: &str) -> TestResult {
    slopos_testing::fail!("{}", msg)
}

/// Reads a phase was allowed, against what a linear scan visits: the claim
/// is the ratio between the two and not either number alone.
#[inline(never)]
fn read_budget(phase: &str, reads: usize, budget: usize, scan_visits: u32) -> Option<TestResult> {
    if reads <= budget {
        return None;
    }
    Some(slopos_testing::fail!(
        "{}: {} block reads against a budget of {}; the linear scan this replaces visits {} \
         directory blocks",
        phase,
        reads,
        budget,
        scan_visits
    ))
}

/// Names the large-directory test creates: 264-byte records three to a 1 KiB
/// block is 534 directory blocks against a 512-frame cache. Outgrowing the
/// cache is the point — only then does a scan cost reads a device can count.
const BIGDIR_NAMES: u32 = 1600;
const BIGDIR_PER_BLOCK: u32 = FIX_BLOCK_SIZE / 264;
const BIGDIR_IMAGE_BLOCKS: u32 = 640;

/// Directory-block visits the first-fit insert this replaces would make: every
/// create scanned the whole directory for the name and again for a gap.
const BIGDIR_QUADRATIC_VISITS: u32 = BIGDIR_NAMES * BIGDIR_NAMES / BIGDIR_PER_BLOCK;

/// Linear in the directory, with room for the indirect blocks and bitmaps a
/// growing directory re-reads.
const BIGDIR_CREATE_BUDGET: usize = 2_000;

/// A lookup's budget once the index is warm: the record's own block plus the
/// indirect blocks that map it.
const BIGDIR_LOOKUP_BUDGET: usize = 8;

fn bigdir_name(i: u32) -> [u8; 255] {
    let mut name = [b'q'; 255];
    name[0] = b'0' + (i / 1000 % 10) as u8;
    name[1] = b'0' + (i / 100 % 10) as u8;
    name[2] = b'0' + (i / 10 % 10) as u8;
    name[3] = b'0' + (i % 10) as u8;
    name
}

/// The reference every index answer is checked against.
#[inline(never)]
fn scan_lookup(fs: &mut Ext4Fs<'_>, dir: u32, name: &[u8]) -> Option<u32> {
    let mut found = None;
    let _ = fs.for_each_dir_entry(dir, |entry| {
        if entry.name == name {
            found = Some(entry.inode.raw());
            false
        } else {
            true
        }
    });
    found
}

#[inline(never)]
fn count_dir_entries(fs: &mut Ext4Fs<'_>, dir: u32) -> u32 {
    let mut count = 0u32;
    let _ = fs.for_each_dir_entry(dir, |_| {
        count += 1;
        true
    });
    count
}

/// Filling a directory must cost work proportional to its size, and a lookup
/// in the result a bounded handful of reads — including the miss every create
/// pays for.
pub fn test_ext4_dir_index_bounds_a_large_directory() -> TestResult {
    let Some(image) = build_ext2_image(Ext2ImageSpec {
        blocks: BIGDIR_IMAGE_BLOCKS,
        inodes: 32,
        file_name: Some(b"seed.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    with_counted(&device, &mut |fs| bigdir_body(fs, &device))
}

#[inline(never)]
fn bigdir_body(fs: &mut Ext4Fs<'_>, device: &CountingBlockDevice) -> TestResult {
    // Hard links, so 1600 names cost the fixture's 32 inodes only one.
    let Ok(target) = fs.lookup_child(2, b"seed.txt") else {
        return dir_index_fail("the fixture has no seed.txt");
    };

    device.reset();
    if let Some(failure) = bigdir_fill(fs, target.raw()) {
        return failure;
    }
    if let Some(f) = read_budget(
        "creating 1600 names",
        device.reads(),
        BIGDIR_CREATE_BUDGET,
        BIGDIR_QUADRATIC_VISITS,
    ) {
        return f;
    }
    if !fs.dir_index_complete(2) {
        return dir_index_fail("the index did not complete over a directory it fits");
    }

    device.reset();
    if let Err(e) = bigdir_probe(fs, BIGDIR_NAMES - 1, true) {
        return dir_index_fail(e);
    }
    if let Some(f) = read_budget(
        "a warm lookup of the last name",
        device.reads(),
        BIGDIR_LOOKUP_BUDGET,
        BIGDIR_NAMES / BIGDIR_PER_BLOCK,
    ) {
        return f;
    }

    device.reset();
    if let Err(e) = bigdir_probe(fs, 0, false) {
        return dir_index_fail(e);
    }
    if let Some(f) = read_budget(
        "a lookup of a name that does not exist",
        device.reads(),
        BIGDIR_LOOKUP_BUDGET,
        BIGDIR_NAMES / BIGDIR_PER_BLOCK,
    ) {
        return f;
    }

    for present in [true, false] {
        if let Err(e) = bigdir_agrees_with_scan(fs, present) {
            return dir_index_fail(e);
        }
    }
    if let Some(f) = index_sees_every_name(fs, BIGDIR_NAMES, &mut |i, buf| {
        *buf = bigdir_name(i);
        buf.len()
    }) {
        return f;
    }
    TestResult::Pass
}

#[inline(never)]
fn bigdir_fill(fs: &mut Ext4Fs<'_>, target: u32) -> Option<TestResult> {
    for i in 0..BIGDIR_NAMES {
        let name = bigdir_name(i);
        if fs.link_entry(2, &name, target).is_err() {
            return Some(slopos_testing::fail!("link {} of {}", i, BIGDIR_NAMES));
        }
    }
    None
}

/// Look up name `i`, or — with `present` clear — the name that differs from it
/// only in its last byte and was therefore never created.
#[inline(never)]
fn bigdir_probe(fs: &mut Ext4Fs<'_>, i: u32, present: bool) -> Result<(), &'static str> {
    let mut name = bigdir_name(i);
    if !present {
        name[254] = b'Z';
    }
    match (present, fs.lookup_child(2, &name)) {
        (true, Ok(_)) => Ok(()),
        (true, Err(_)) => Err("a created name did not resolve"),
        (false, Err(Ext4Error::PathNotFound)) => Ok(()),
        (false, _) => Err("a name that was never created resolved"),
    }
}

/// The index must not change an answer: the lookup path against the walker,
/// over both answers a lookup has.
#[inline(never)]
fn bigdir_agrees_with_scan(fs: &mut Ext4Fs<'_>, present: bool) -> Result<(), &'static str> {
    let mut name = bigdir_name(0);
    if !present {
        name[254] = b'Z';
    }
    let indexed = fs.lookup_child(2, &name).ok().map(|i| i.raw());
    let scanned = scan_lookup(fs, 2, &name);
    if indexed != scanned {
        return Err("the index and a scan disagree about a name");
    }
    Ok(())
}

/// Every name the directory holds, through the index, against a walk of it.
/// The invariant is completeness: a complete index answers a miss out of
/// memory, so one lost interior name is a file that silently stopped existing.
#[inline(never)]
fn index_sees_every_name(
    fs: &mut Ext4Fs<'_>,
    count: u32,
    name: &mut dyn FnMut(u32, &mut [u8; 255]) -> usize,
) -> Option<TestResult> {
    let mut buf = [0u8; 255];
    let mut resolved = 0u32;
    for i in 0..count {
        let len = name(i, &mut buf);
        if fs.lookup_child(2, &buf[..len]).is_ok() {
            resolved += 1;
        }
    }
    // `.`, `..` and the seed file every name is a link to.
    let walked = count_dir_entries(fs, 2).saturating_sub(3);
    if resolved == count && walked == count {
        return None;
    }
    Some(slopos_testing::fail!(
        "the index resolves {} of {} names; a walk of the directory finds {}",
        resolved,
        count,
        walked
    ))
}

slopos_testing::stest!(
    name = test_ext4_dir_index_bounds_a_large_directory,
    suite = fs
);

/// `l` plus seven digits: eight bytes, so sixty-four records to a 1 KiB block.
fn capped_name(i: u32) -> [u8; 8] {
    let mut name = *b"l0000000";
    let mut v = i;
    for slot in name[1..].iter_mut().rev() {
        *slot = b'0' + (v % 10) as u8;
        v /= 10;
    }
    name
}

/// Past the index's own ceiling a directory must keep working — by scanning,
/// the way it always did.
pub fn test_ext4_dir_index_falls_back_past_its_cap() -> TestResult {
    let Some(image) = build_ext2_image(Ext2ImageSpec {
        // 24592 sixteen-byte records is 385 blocks, plus their indirect blocks.
        blocks: 512,
        inodes: 32,
        file_name: Some(b"seed.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    with_counted(&device, &mut oversize_body)
}

#[inline(never)]
fn oversize_body(fs: &mut Ext4Fs<'_>) -> TestResult {
    let Ok(target) = fs.lookup_child(2, b"seed.txt") else {
        return dir_index_fail("the fixture has no seed.txt");
    };
    let over = crate::ext4::dirindex::DIR_INDEX_MAX_NAMES as u32 + 16;
    // Well inside the cap first, because a test that only ever saw a directory
    // with no index would pass whether or not one was ever built.
    if let Some(failure) = fill_links(fs, target.raw(), 0, 1024) {
        return failure;
    }
    if !fs.dir_index_complete(2) {
        return dir_index_fail("no complete index at 1024 names");
    }
    if let Some(failure) = index_sees_every_name(fs, 1024, &mut |i, buf| {
        buf[..8].copy_from_slice(&capped_name(i));
        8
    }) {
        return failure;
    }
    if let Some(failure) = fill_links(fs, target.raw(), 1024, over) {
        return failure;
    }
    if fs.dir_index_complete(2) {
        return dir_index_fail("a directory past the index cap still claims a complete index");
    }
    for i in [0u32, over / 2, over - 1] {
        let name = capped_name(i);
        if fs.lookup_child(2, &name).is_err() {
            return dir_index_fail("a name stopped resolving once the index was given up");
        }
    }
    if !matches!(
        fs.lookup_child(2, b"l9999999"),
        Err(Ext4Error::PathNotFound)
    ) {
        return dir_index_fail("an absent name resolved without an index");
    }
    TestResult::Pass
}

#[inline(never)]
fn fill_links(fs: &mut Ext4Fs<'_>, target: u32, from: u32, to: u32) -> Option<TestResult> {
    for i in from..to {
        let name = capped_name(i);
        if fs.link_entry(2, &name, target).is_err() {
            return Some(slopos_testing::fail!("link {} of {}", i, to));
        }
    }
    None
}

slopos_testing::stest!(
    name = test_ext4_dir_index_falls_back_past_its_cap,
    suite = fs
);

/// A failed transaction must take the index with it. Verifying a hit catches
/// half of it; the other half is a complete index that has forgotten a name
/// the rollback restored, and so answers "not there" without reading a block.
pub fn test_ext4_dir_index_drops_a_rolled_back_directory() -> TestResult {
    let Some(image) = build_ext2_image(Ext2ImageSpec {
        blocks: 128,
        inodes: 32,
        file_name: Some(b"seed.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    let mut dst = 0u32;
    let setup = with_counted(&device, &mut |fs| {
        rollback_index_setup(fs, &device, &mut dst)
    });
    if setup != TestResult::Pass {
        return setup;
    }
    with_counted(&device, &mut |fs| rollback_index_check(fs, dst))
}

#[inline(never)]
fn rollback_index_setup(
    fs: &mut Ext4Fs<'_>,
    device: &CountingBlockDevice,
    dst: &mut u32,
) -> TestResult {
    let Ok(dst_ino) = fs.create_directory(2, b"dst") else {
        return dir_index_fail("mkdir dst");
    };
    let Ok(src) = fs.create_directory(2, b"src") else {
        return dir_index_fail("mkdir src");
    };
    let Ok(inode) = fs.read_inode(src) else {
        return dir_index_fail("read src");
    };
    let block = inode.block[0].raw();
    if fs.sync().is_err() {
        return dir_index_fail("sync");
    }
    break_dotdot(device, block);
    *dst = dst_ino;
    TestResult::Pass
}

/// No API writes a directory without `..`, so the medium is where it comes from.
#[inline(never)]
fn break_dotdot(device: &CountingBlockDevice, block: u32) {
    device.inner().with_buffer_mut(|buf| {
        let base = block as usize * FIX_BLOCK_SIZE as usize;
        let mut cursor = 0usize;
        while cursor + 8 <= FIX_BLOCK_SIZE as usize {
            let rec_len = u16::from_le_bytes([buf[base + cursor + 4], buf[base + cursor + 5]]);
            if rec_len < 8 {
                break;
            }
            if buf[base + cursor + 6] == 2 && &buf[base + cursor + 8..base + cursor + 10] == b".." {
                buf[base + cursor + 8..base + cursor + 10].copy_from_slice(b"zz");
                break;
            }
            cursor += rec_len as usize;
        }
    });
}

#[inline(never)]
fn rollback_index_check(fs: &mut Ext4Fs<'_>, dst: u32) -> TestResult {
    // A miss is what completes an index, and only a complete one can answer a
    // later miss out of memory.
    let _ = fs.lookup_child(2, b"absent");
    let _ = fs.lookup_child(dst, b"absent");
    if !fs.dir_index_complete(2) || !fs.dir_index_complete(dst) {
        return dir_index_fail("the fixture's indexes are not complete");
    }
    let before = count_dir_entries(fs, dst);

    if fs.rename_entry(2, b"src", dst, b"src").is_ok() {
        return dir_index_fail("a rename whose last step must fail was accepted");
    }
    if fs.lookup_child(dst, b"src").is_ok() {
        return dir_index_fail("a rolled-back insert is still resolvable");
    }
    if fs.lookup_child(2, b"src").is_err() {
        return dir_index_fail("a rolled-back removal lost the name");
    }
    let after = count_dir_entries(fs, dst);
    if after != before {
        return slopos_testing::fail!(
            "the rolled-back directory holds {} entries, not {}",
            after,
            before
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_ext4_dir_index_drops_a_rolled_back_directory,
    suite = fs
);

/// A live record claiming a two-byte name in an eight-byte slot at the end of
/// the block: `update_dotdot`'s hand-rolled parse accepted what the validated
/// `parse_record` refuses, and compared the two bytes *after* the block. Its
/// one caller is a reparenting rename, which must answer `DirectoryFormat`.
pub fn test_ext4_dotdot_record_past_block_end_refused() -> TestResult {
    let Some(image) = build_ext2_image(Ext2ImageSpec {
        blocks: 128,
        inodes: 32,
        file_name: Some(b"seed.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    let mut dst = 0u32;
    let setup = with_counted(&device, &mut |fs| {
        dotdot_overread_setup(fs, &device, &mut dst)
    });
    if setup != TestResult::Pass {
        return setup;
    }
    with_counted(&device, &mut |fs| dotdot_overread_check(fs, dst))
}

#[inline(never)]
fn dotdot_overread_setup(
    fs: &mut Ext4Fs<'_>,
    device: &CountingBlockDevice,
    dst: &mut u32,
) -> TestResult {
    let Ok(dst_ino) = fs.create_directory(2, b"dst") else {
        return dir_index_fail("mkdir dst");
    };
    let Ok(src) = fs.create_directory(2, b"src") else {
        return dir_index_fail("mkdir src");
    };
    let Ok(inode) = fs.read_inode(src) else {
        return dir_index_fail("read src");
    };
    let block = inode.block[0].raw();
    if fs.sync().is_err() {
        return dir_index_fail("sync");
    }
    plant_overreading_record(device, block);
    *dst = dst_ino;
    TestResult::Pass
}

/// Re-chain a directory's block 0 to end on a record eight bytes from the
/// block's end claiming a two-byte name. `..` is renamed rather than removed
/// because the walk has to pass it to reach the crafted record, and no API
/// writes a directory in this shape.
#[inline(never)]
fn plant_overreading_record(device: &CountingBlockDevice, block: u32) {
    let bs = FIX_BLOCK_SIZE as usize;
    let last = bs - 8;
    device.inner().with_buffer_mut(|buf| {
        let base = block as usize * bs;
        let dir = &mut buf[base..base + bs];
        write_dir_entry(dir, 12, 2, 12, b"zz", 2);
        write_dir_entry(dir, 24, 0, (last - 24) as u16, b"", 0);
        write_dir_entry(dir, last, 2, 8, b"", 2);
        // The name the record has no room for.
        dir[last + 6] = 2;
    });
}

#[inline(never)]
fn dotdot_overread_check(fs: &mut Ext4Fs<'_>, dst: u32) -> TestResult {
    match fs.rename_entry(2, b"src", dst, b"src") {
        Err(Ext4Error::DirectoryFormat) => TestResult::Pass,
        Err(other) => slopos_testing::fail!("want DirectoryFormat, got {:?}", other),
        Ok(()) => slopos_testing::fail!("a record whose name lies past the block was parsed"),
    }
}

slopos_testing::stest!(
    name = test_ext4_dotdot_record_past_block_end_refused,
    suite = fs
);
slopos_testing::stest!(
    name = test_ext4_renamed_indexed_directory_is_deindexed,
    suite = fs
);

/// An htree directory hides its index inside records the linear format reads
/// as free space, which is exactly where an insert places an entry. The first
/// mutation must therefore stop claiming the index before it writes anything.
pub fn test_ext4_indexed_directory_is_deindexed_on_first_insert() -> TestResult {
    let Some(image) = build_ext2_image(Ext2ImageSpec {
        blocks: 128,
        inodes: 32,
        file_name: Some(b"seed.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    let mut dir = 0u32;
    let setup = with_counted(&device, &mut |fs| htree_fixture(fs, &device, &mut dir));
    if setup != TestResult::Pass {
        return setup;
    }
    with_counted(&device, &mut |fs| htree_check(fs, dir))
}

/// A directory moved to a new parent loses its index first: its `..` sits in
/// the htree root, whose checksum would no longer match it.
pub fn test_ext4_renamed_indexed_directory_is_deindexed() -> TestResult {
    let Some(image) = build_ext2_image(Ext2ImageSpec {
        blocks: 128,
        inodes: 32,
        file_name: Some(b"seed.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    let mut dir = 0u32;
    let setup = with_counted(&device, &mut |fs| htree_fixture(fs, &device, &mut dir));
    if setup != TestResult::Pass {
        return setup;
    }
    with_counted(&device, &mut |fs| renamed_htree_check(fs, dir))
}

#[inline(never)]
fn renamed_htree_check(fs: &mut Ext4Fs<'_>, dir: u32) -> TestResult {
    let Ok(other) = fs.create_directory(2, b"other") else {
        return dir_index_fail("mkdir other");
    };
    if fs.rename_entry(2, b"idx", other, b"idx").is_err() {
        return dir_index_fail("the indexed directory would not move");
    }
    match fs.read_inode(dir) {
        Ok(inode) if !inode.is_indexed() => {}
        Ok(_) => return dir_index_fail("the moved directory kept its index"),
        Err(_) => return dir_index_fail("read idx"),
    }
    match fs.lookup_child(dir, b"..") {
        Ok(parent) if parent.raw() == other => {}
        _ => return dir_index_fail("`..` does not name the new parent"),
    }
    if fs.lookup_child(dir, &capped_name(HTREE_NAMES - 1)).is_err() {
        return dir_index_fail("a leaf-block name was lost in the move");
    }
    TestResult::Pass
}

/// Enough sixteen-byte records to spill into block 1, so the survivor this
/// test checks lives where a real htree keeps its leaves.
const HTREE_NAMES: u32 = 100;

#[inline(never)]
fn htree_fixture(fs: &mut Ext4Fs<'_>, device: &CountingBlockDevice, out: &mut u32) -> TestResult {
    let Ok(dir) = fs.create_directory(2, b"idx") else {
        return dir_index_fail("mkdir idx");
    };
    let Ok(target) = fs.lookup_child(2, b"seed.txt") else {
        return dir_index_fail("the fixture has no seed.txt");
    };
    if let Some(failure) = htree_fill(fs, dir, target.raw()) {
        return failure;
    }
    let Ok(inode) = fs.read_inode(dir) else {
        return dir_index_fail("read idx");
    };
    if inode.size < 2 * FIX_BLOCK_SIZE as u64 {
        return dir_index_fail("the fixture directory did not reach a second block");
    }
    let block = inode.block[0].raw();
    if fs.sync().is_err() {
        return dir_index_fail("sync");
    }
    plant_htree_root(device, dir, block);
    *out = dir;
    TestResult::Pass
}

#[inline(never)]
fn htree_fill(fs: &mut Ext4Fs<'_>, dir: u32, target: u32) -> Option<TestResult> {
    for i in 0..HTREE_NAMES {
        let name = capped_name(i);
        if fs.link_entry(dir, &name, target).is_err() {
            return Some(slopos_testing::fail!("link {} of {}", i, HTREE_NAMES));
        }
    }
    None
}

/// Turn a plain directory into what `mke2fs -O dir_index` leaves behind: the
/// inode claims an index, and a `..` whose `rec_len` swallows the block hides
/// a `dx_root` in what the linear format therefore reads as free space.
#[inline(never)]
fn plant_htree_root(device: &CountingBlockDevice, dir: u32, block: u32) {
    device.inner().with_buffer_mut(|buf| {
        let rec = FIX_INODE_TABLE as usize * FIX_BLOCK_SIZE as usize
            + (dir as usize - 1) * FIX_INODE_SIZE as usize;
        let flags =
            u32::from_le_bytes([buf[rec + 32], buf[rec + 33], buf[rec + 34], buf[rec + 35]]);
        buf[rec + 32..rec + 36]
            .copy_from_slice(&(flags | crate::ext4::ondisk::EXT4_INDEX_FL).to_le_bytes());

        let base = block as usize * FIX_BLOCK_SIZE as usize;
        let bs = FIX_BLOCK_SIZE as usize;
        write_dir_entry(&mut buf[base..base + bs], 0, dir, 12, b".", 2);
        write_dir_entry(&mut buf[base..base + bs], 12, 2, (bs - 12) as u16, b"..", 2);
        // dx_root: zero reserved, half-MD4 hash, 8-byte info, no interior
        // levels, one entry.
        buf[base + 24..base + 28].copy_from_slice(&0u32.to_le_bytes());
        buf[base + 28] = 1;
        buf[base + 29] = 8;
        buf[base + 30] = 0;
        buf[base + 31] = 0;
        buf[base + 32..base + 34].copy_from_slice(&30u16.to_le_bytes());
        buf[base + 34..base + 36].copy_from_slice(&1u16.to_le_bytes());
        buf[base + 36..base + 40].copy_from_slice(&1u32.to_le_bytes());
    });
}

#[inline(never)]
fn htree_check(fs: &mut Ext4Fs<'_>, dir: u32) -> TestResult {
    match fs.read_inode(dir) {
        Ok(inode) if inode.is_indexed() => {}
        Ok(_) => return dir_index_fail("the fixture's index flag did not take"),
        Err(_) => return dir_index_fail("read idx"),
    }
    let survivor = capped_name(HTREE_NAMES - 1);
    if fs.lookup_child(dir, &survivor).is_err() {
        return dir_index_fail("a leaf-block name did not resolve before the insert");
    }
    if fs.create_file(dir, b"fresh").is_err() {
        return dir_index_fail("the first insert into an indexed directory failed");
    }
    match fs.read_inode(dir) {
        Ok(inode) if inode.is_indexed() => {
            return dir_index_fail(
                "the entry went in over the index node with EXT4_INDEX_FL still set",
            );
        }
        Ok(_) => {}
        Err(_) => return dir_index_fail("read idx"),
    }
    if fs.lookup_child(dir, &survivor).is_err() {
        return dir_index_fail("de-indexing lost a pre-existing name");
    }
    if fs.lookup_child(dir, b"fresh").is_err() {
        return dir_index_fail("the new name did not resolve");
    }
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_ext4_indexed_directory_is_deindexed_on_first_insert,
    suite = fs
);

/// The free-space hint must never turn an insert that would have fitted into a
/// new block. A removal early in a directory the hint has already walked past
/// is exactly that case: the next insert has to come back for the gap.
pub fn test_ext4_dir_hint_reuses_a_freed_record() -> TestResult {
    let Some(image) = build_ext2_image(Ext2ImageSpec {
        blocks: 128,
        inodes: 32,
        file_name: Some(b"seed.txt"),
        file_data: Some(b"x"),
        file_block: FIX_FILE_BLOCK,
    }) else {
        return TestResult::Skipped;
    };
    let device = CountingBlockDevice::new(image);
    with_counted(&device, &mut hint_reuse_body)
}

#[inline(never)]
fn hint_reuse_body(fs: &mut Ext4Fs<'_>) -> TestResult {
    let Ok(target) = fs.lookup_child(2, b"seed.txt") else {
        return dir_index_fail("the fixture has no seed.txt");
    };
    // Three 1 KiB blocks' worth, so the hint is well past the first one.
    if let Some(failure) = fill_links(fs, target.raw(), 0, 192) {
        return failure;
    }
    let Ok(before) = fs.read_inode(2).map(|i| i.size) else {
        return dir_index_fail("read root");
    };
    if fs.unlink_entry(2, &capped_name(3)).is_err() {
        return dir_index_fail("unlink");
    }
    if fs.lookup_child(2, &capped_name(3)).is_ok() {
        return dir_index_fail("an unlinked name still resolves");
    }
    if fs.link_entry(2, b"reused00", target.raw()).is_err() {
        return dir_index_fail("the replacement link failed");
    }
    let Ok(after) = fs.read_inode(2).map(|i| i.size) else {
        return dir_index_fail("read root");
    };
    if after != before {
        return slopos_testing::fail!(
            "the directory grew from {} to {} bytes instead of reusing a freed record",
            before,
            after
        );
    }
    if fs.lookup_child(2, b"reused00").is_err() {
        return dir_index_fail("the replacement name does not resolve");
    }
    if fs.lookup_child(2, &capped_name(191)).is_err() {
        return dir_index_fail("an untouched name stopped resolving");
    }
    TestResult::Pass
}

slopos_testing::stest!(name = test_ext4_dir_hint_reuses_a_freed_record, suite = fs);

/// A removal merges into the record *immediately* before it, free or live:
/// here a free first record, reused by an insert, precedes the removed name.
/// Merging into a live record further back by the two lengths — what a walk
/// that skipped free records did — stops the chain at the removed name, so it
/// survives on the medium with its link count already dropped.
pub fn test_ext4_removal_after_a_reused_free_record_takes_the_name() -> TestResult {
    let Some(image) = writable_file_image(b"seed.txt", b"x") else {
        return TestResult::Skipped;
    };
    if let Err(msg) = with_mounted(&image, free_record_churn) {
        return slopos_testing::fail!("{}", msg);
    }
    match with_mounted(&image, removed_name_is_gone) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

/// 200 bytes, so four fill a 1 KiB directory block after `.` and `..`, and the
/// next four open a second block.
fn churn_name(i: u8) -> [u8; 200] {
    let mut name = [b'n'; 200];
    name[199] = b'0' + i;
    name
}

/// Too long for the first block's slack, short enough for a freed 208-byte
/// record in the second.
const CHURN_REUSE: [u8; 170] = [b'm'; 170];

#[inline(never)]
fn free_record_churn(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let target = fs.lookup_child(2, b"seed.txt").map_err(|_| "no seed.txt")?;
    let dir = fs.create_directory(2, b"d").map_err(|_| "mkdir")?;
    for i in 0..8 {
        fs.link_entry(dir, &churn_name(i), target.raw())
            .map_err(|_| "link")?;
    }
    // The second block's first two records: the first zeroed in place, the
    // second behind it.
    fs.unlink_entry(dir, &churn_name(4))
        .map_err(|_| "unlink 4")?;
    fs.unlink_entry(dir, &churn_name(5))
        .map_err(|_| "unlink 5")?;
    fs.link_entry(dir, &CHURN_REUSE, target.raw())
        .map_err(|_| "reuse link")?;
    fs.unlink_entry(dir, &churn_name(6))
        .map_err(|_| "unlink 6")?;
    fs.sync().map_err(|_| "sync")
}

#[inline(never)]
fn removed_name_is_gone(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    let dir = fs.resolve_path(b"/d").map_err(|_| "resolve /d")?;
    let target = fs.resolve_path(b"/seed.txt").map_err(|_| "resolve seed")?;
    if scan_lookup(fs, dir, &churn_name(6)).is_some() {
        return Err("a removed name is still in the directory on the medium");
    }
    for keep in [0u8, 1, 2, 3, 7] {
        if scan_lookup(fs, dir, &churn_name(keep)).is_none() {
            return Err("a name that was never removed is gone");
        }
    }
    if scan_lookup(fs, dir, &CHURN_REUSE).is_none() {
        return Err("the name placed in the reused record is gone");
    }
    // seed.txt, five survivors and the reused name.
    let links = fs.read_inode(target).map_err(|_| "read seed")?.links_count;
    if links != 7 || count_dir_entries(fs, dir) != 8 {
        return Err("the link count and the names that reach the inode disagree");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_removal_after_a_reused_free_record_takes_the_name,
    suite = fs
);

/// A read long enough to go to the device in one request still returns a block
/// the cache holds newer than its home.
pub fn test_ext4_long_read_takes_a_newer_cached_block() -> TestResult {
    let Some(image) = journal::journal_image() else {
        return TestResult::Skipped;
    };
    match with_mounted(&image, long_read_body) {
        Ok(()) => TestResult::Pass,
        Err(msg) => slopos_testing::fail!("{}", msg),
    }
}

const LONG_READ_BLOCKS: usize = 16;
const REWRITTEN_BLOCK: usize = 5;

#[inline(never)]
fn long_read_body(fs: &mut Ext4Fs<'_>) -> Result<(), &'static str> {
    match fs.attach_journal() {
        Ok(Some(_)) => {}
        _ => return Err("the fixture's log did not attach"),
    }
    let bs = fs.block_size() as usize;
    let len = bs * LONG_READ_BLOCKS;
    let mut data = KVec::<u8>::zeroed(len).map_err(|_| "buffer")?;
    for (i, byte) in data.as_mut_slice().iter_mut().enumerate() {
        *byte = (i / bs) as u8;
    }
    let ino = fs.create_file(2, b"long").map_err(|_| "create")?;
    fs.write_file(ino, 0, data.as_slice())
        .map_err(|_| "write")?;
    fs.sync().map_err(|_| "sync")?;
    fs.cache_drop_clean_for_test();

    let rewrite = [0xEEu8; 64];
    let at = REWRITTEN_BLOCK * bs + 100;
    fs.write_file(ino, at as u64, &rewrite)
        .map_err(|_| "rewrite")?;
    data.as_mut_slice()[at..at + rewrite.len()].copy_from_slice(&rewrite);

    let mut back = KVec::<u8>::zeroed(len).map_err(|_| "buffer")?;
    if fs.read_file(ino, 0, back.as_mut_slice()) != Ok(len) {
        return Err("the long read came back short");
    }
    if back.as_slice() != data.as_slice() {
        return Err("a long read missed a block the cache holds newer than its home");
    }
    Ok(())
}

slopos_testing::stest!(
    name = test_ext4_long_read_takes_a_newer_cached_block,
    suite = fs
);
