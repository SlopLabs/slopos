//! File-backed `mmap` page sets: demand-paged population, both directions of
//! the coherence rule, writeback, and the two caps.
//!
//! The fixture is a private ext4 mount over a `MemoryBlockDevice`, not the
//! production singleton, which is already mounted on the root and refuses a
//! second init. A device this module owns is also the only way to ask whether
//! a writeback left the filesystem: a fresh `BlockCache` over the same image
//! answers "is it on the device", which a re-read through the mount's own
//! cache cannot.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use slopos_mm::filemap_hook::{FilePageError, HowFaulted};
use slopos_mm::vma_region::FileMapRef;
use slopos_ostd::mm::uframe::UFrame;
use slopos_ostd::process::AccountId;
use slopos_ostd::sync::{LOCK_LEVEL_RESOURCE, Mutex};
use slopos_ostd::{KBox, KVec, lock_class};
use slopos_testing::TestResult;

use super::ScratchProcess;
use crate::blockdev::MemoryBlockDevice;
use crate::ext4::cache::{BlockCache, CACHE_ENTRIES_MIN};
use crate::ext4::geometry::Ext4Geometry;
use crate::ext4::ondisk::Superblock;
use crate::ext4::{Ext4Error, Ext4Fs};
use crate::filemap::{self, FileMapError, MAX_INODES_PER_ACCOUNT, MAX_MAPPED_INODES};
use crate::vfs::{FileStat, FileSystem, FileType, InodeId, VfsError, VfsResult};

/// 1 KiB blocks, so this is 512 KiB.
const IMAGE_BLOCKS: u32 = 512;

/// **Exactly what the fixture's inode table holds**: four 1 KiB blocks of
/// 128-byte records. A larger `s_inodes_count` leaves the bitmap willing to
/// allocate inode 33, whose record lands in the root directory block and
/// destroys the directory.
const IMAGE_INODES: u32 = 32;

const PAGE: usize = 4096;

/// Inode numbers no fixture file can have. A reservation reads nothing, so
/// filling all 128 slots costs none of the image's 22 allocatable inodes.
const SYNTHETIC_INODE: InodeId = 4096;

struct TestMount {
    device: MemoryBlockDevice,
    cache: KBox<BlockCache>,
    /// Boxed so a per-call copy is the only 1 KiB superblock on any frame.
    superblock: KBox<Superblock>,
    superblock_dirty: bool,
    geom: Ext4Geometry,
}

static TEST_MOUNT: Mutex<Option<TestMount>> =
    Mutex::new(None, lock_class!("FILEMAP_TEST_MOUNT", LOCK_LEVEL_RESOURCE));

struct TestFs;

static TEST_FS: TestFs = TestFs;

fn test_fs() -> &'static dyn FileSystem {
    &TEST_FS
}

/// One operation over the fixture mount, publishing the superblock the way the
/// production mount does — a create allocates, and the next call must see it.
#[inline(never)]
fn with_ext4<R>(f: impl FnOnce(&mut Ext4Fs) -> Result<R, Ext4Error>) -> VfsResult<R> {
    let mut guard = TEST_MOUNT.lock().map_err(|_| VfsError::Interrupted)?;
    let mount = guard.as_mut().ok_or(VfsError::IoError)?;
    let dirty = mount.superblock_dirty;
    let mut fs = Ext4Fs::new(
        &mount.device,
        &mut mount.cache,
        *mount.superblock,
        mount.geom,
    );
    fs.set_superblock_dirty(dirty);
    let result = f(&mut fs).map_err(report_ext4_error);
    *mount.superblock = fs.superblock();
    mount.superblock_dirty = fs.superblock_dirty();
    result
}

/// The fixture collapses every ext4 error into one `VfsError`, so the real
/// variant is logged here: a failing fixture step names its cause.
#[cold]
#[inline(never)]
fn report_ext4_error(e: Ext4Error) -> VfsError {
    slopos_ostd::klog_info!("FILEMAP_FIXTURE: ext4 refused the operation: {:?}", e);
    VfsError::IoError
}

impl FileSystem for TestFs {
    fn name(&self) -> &'static str {
        "ext4-filemap-fixture"
    }

    fn root_inode(&self) -> InodeId {
        2
    }

    fn lookup(&self, parent: InodeId, name: &[u8]) -> VfsResult<InodeId> {
        with_ext4(|fs| {
            let mut found: Option<u32> = None;
            fs.for_each_dir_entry(parent as u32, |entry| {
                if entry.name == name {
                    found = Some(entry.inode.raw());
                    false
                } else {
                    true
                }
            })?;
            found.map(|i| i as InodeId).ok_or(Ext4Error::PathNotFound)
        })
    }

    fn stat(&self, inode: InodeId) -> VfsResult<FileStat> {
        with_ext4(|fs| {
            let record = fs.read_inode(inode as u32)?;
            if record.is_directory() {
                return Ok(FileStat::new_directory(inode));
            }
            let mut stat = FileStat::new_file(inode, record.size as u64);
            // The seal has to reach the page set: it is what refuses a
            // writable set.
            stat.sealed = record.is_sealed();
            Ok(stat)
        })
    }

    fn read(&self, inode: InodeId, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        with_ext4(|fs| fs.read_file(inode as u32, offset, buf))
    }

    fn read_pages(&self, inode: InodeId, offset: u64, pages: &mut [&mut [u8]]) -> VfsResult<usize> {
        with_ext4(|fs| fs.read_file_pages(inode as u32, offset, pages))
    }

    fn write(&self, inode: InodeId, offset: u64, buf: &[u8]) -> VfsResult<usize> {
        with_ext4(|fs| fs.write_file(inode as u32, offset, buf))
    }

    fn create_owned(
        &self,
        parent: InodeId,
        name: &[u8],
        file_type: FileType,
        owner: crate::vfs::Owner,
        mode: u16,
    ) -> VfsResult<InodeId> {
        with_ext4(|fs| match file_type {
            FileType::Regular => fs
                .create_owned(
                    parent as u32,
                    name,
                    crate::ext4::NewInode::File,
                    owner,
                    mode,
                )
                .map(|i| i as InodeId),
            _ => Err(Ext4Error::InvalidInode),
        })
    }

    fn unlink(&self, parent: InodeId, name: &[u8]) -> VfsResult<()> {
        with_ext4(|fs| fs.unlink_entry(parent as u32, name))
    }

    fn readdir(
        &self,
        inode: InodeId,
        offset: usize,
        callback: &mut dyn FnMut(&[u8], InodeId, FileType) -> bool,
    ) -> VfsResult<usize> {
        let mut count = 0usize;
        with_ext4(|fs| {
            fs.for_each_dir_entry_from(inode as u32, offset as u64, |_, entry| {
                count += 1;
                callback(entry.name, entry.inode.raw() as InodeId, FileType::Regular)
            })
        })?;
        Ok(count)
    }

    fn truncate(&self, inode: InodeId, size: u64) -> VfsResult<()> {
        with_ext4(|fs| fs.truncate_file(inode as u32, size))
    }

    fn set_sealed(&self, inode: InodeId) -> VfsResult<()> {
        with_ext4(|fs| fs.set_sealed(inode as u32))
    }

    fn sync(&self) -> VfsResult<()> {
        with_ext4(|fs| fs.sync())
    }
}

/// Build the image and publish the fixture mount, once.
#[inline(never)]
fn ensure_mount() -> bool {
    if TEST_MOUNT.lock().is_ok_and(|g| g.is_some()) {
        return true;
    }
    let Some(device) = super::build_minimal_ext2_image(IMAGE_BLOCKS, IMAGE_INODES) else {
        return false;
    };
    install_mount(device)
}

#[inline(never)]
fn install_mount(device: MemoryBlockDevice) -> bool {
    let Ok((superblock, geom)) = Ext4Fs::mount_params(&device) else {
        return false;
    };
    let Ok(boxed) = KBox::try_new(superblock) else {
        return false;
    };
    let Ok(cache) = BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN) else {
        return false;
    };
    let Ok(mut guard) = TEST_MOUNT.lock() else {
        return false;
    };
    *guard = Some(TestMount {
        device,
        cache,
        superblock: boxed,
        superblock_dirty: false,
        geom,
    });
    true
}

/// `len` bytes of a per-file pattern, so a page taken from the wrong offset or
/// the wrong file is visible in the assertion.
#[inline(never)]
fn pattern(len: usize, seed: u8) -> Option<KVec<u8>> {
    let mut buf = KVec::<u8>::zeroed(len).ok()?;
    for (i, b) in buf.as_mut_slice().iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(31).wrapping_add(seed);
    }
    Some(buf)
}

/// Create `name` under the fixture root and fill it with `len` pattern bytes.
#[inline(never)]
fn seed_file(name: &[u8], len: usize, seed: u8) -> Result<InodeId, &'static str> {
    let fs = test_fs();
    drop_file(name);
    let inode = fs
        .create(2, name, FileType::Regular)
        .map_err(|_| "create refused")?;
    let data = pattern(len, seed).ok_or("pattern alloc failed")?;
    let mut done = 0usize;
    while done < len {
        match fs.write(inode, done as u64, &data.as_slice()[done..]) {
            Ok(0) => return Err("write took no bytes"),
            Err(_) => return Err("write refused"),
            Ok(n) => done += n,
        }
    }
    Ok(inode)
}

/// Give the fixture's inode and blocks back: the image holds exactly 22
/// allocatable inodes, so a leftover file makes a later test's seeding fail.
/// The set is unkeyed first, as the VFS's unlink does: the inode number is
/// about to be reused by the next test's file.
fn drop_file(name: &[u8]) {
    if let Ok(inode) = test_fs().lookup(2, name) {
        filemap::forget_inode(test_fs(), inode);
    }
    let _ = test_fs().unlink(2, name);
}

/// Reserve `[page, page + 1)` and fault it in, leaving the reservation's one
/// reference outstanding — what a one-page mapping holds once mapped.
#[inline(never)]
fn map_page(
    inode: InodeId,
    page: u64,
    writable: bool,
    account: AccountId,
) -> Result<FileMapRef, FileMapError> {
    let map = filemap::reserve_range(test_fs(), inode, page, 1, writable, account)?;
    let faulted = filemap::fault_page_in_set(map, page, false);
    // The fault's own reference; the reservation's is the mapping's.
    filemap::release(map, 1);
    faulted.map(|_| map)
}

/// Store into a mapped page as its mapping would: the set's frame alone
/// changes, and only its writeback carries it to the filesystem.
#[inline(never)]
fn store(map: FileMapRef, page: u64, within: usize, bytes: &[u8]) -> bool {
    let mut frame = [const { None }; 1];
    filemap::resident_in_set(map, page, &mut frame);
    let [frame] = frame;
    frame.is_some_and(|frame: UFrame| frame.write_bytes(within, bytes).is_ok())
}

/// Read straight from the filesystem, bypassing the page set.
#[inline(never)]
fn fs_read(inode: InodeId, offset: u64, len: usize) -> Option<KVec<u8>> {
    let mut buf = KVec::<u8>::zeroed(len).ok()?;
    let mut done = 0usize;
    while done < len {
        match test_fs().read(inode, offset + done as u64, &mut buf.as_mut_slice()[done..]) {
            Ok(0) | Err(_) => return None,
            Ok(n) => done += n,
        }
    }
    Some(buf)
}

/// Read through the `read(2)` path's own chunk step, which is what consults
/// the page set.
#[inline(never)]
fn read_path(inode: InodeId, offset: u64, len: usize) -> Option<KVec<u8>> {
    let mut buf = KVec::<u8>::zeroed(len).ok()?;
    let mut done = 0usize;
    while done < len {
        match crate::vfs_file_ops::read_chunk(
            test_fs(),
            inode,
            offset + done as u64,
            &mut buf.as_mut_slice()[done..],
        ) {
            Ok(0) | Err(_) => return None,
            Ok(n) => done += n,
        }
    }
    Some(buf)
}

/// Read the image through a *fresh* block cache: whatever this sees is on the
/// device, not merely in the mount's cache.
#[inline(never)]
fn device_read(inode: InodeId, offset: u64, len: usize) -> Option<KVec<u8>> {
    let mut buf = KVec::<u8>::zeroed(len).ok()?;
    let guard = TEST_MOUNT.lock().ok()?;
    let mount = guard.as_ref()?;
    read_fresh(
        &mount.device,
        &mount.superblock,
        mount.geom,
        inode,
        offset,
        buf.as_mut_slice(),
    )
    .then_some(buf)
}

/// Its own frame: an `Ext4Fs` handle carries a 1 KiB superblock copy, and the
/// caller's frame already holds the mount guard and the staging buffer.
#[inline(never)]
fn read_fresh(
    device: &MemoryBlockDevice,
    superblock: &Superblock,
    geom: Ext4Geometry,
    inode: InodeId,
    offset: u64,
    buf: &mut [u8],
) -> bool {
    let Ok(mut cache) = BlockCache::new_boxed(geom.block_size(), CACHE_ENTRIES_MIN) else {
        return false;
    };
    let mut fs = Ext4Fs::new(device, &mut cache, *superblock, geom);
    let mut done = 0usize;
    while done < buf.len() {
        match fs.read_file(inode as u32, offset + done as u64, &mut buf[done..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => done += n,
        }
    }
    true
}

/// A faulted page holds the file's bytes.
pub fn test_filemap_fault_serves_the_files_bytes() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"faulted", 2 * PAGE, 7) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let Some(expected) = pattern(2 * PAGE, 7) else {
        return slopos_testing::fail!("pattern alloc failed");
    };

    let map = match filemap::reserve_range(test_fs(), inode, 0, 2, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("reserve_range refused: {:?}", e),
    };
    let first = filemap::fault_page_in_set(map, 0, false);
    let second = filemap::fault_page_in_set(map, 1, false);
    let served = read_path(inode, 0, 2 * PAGE);
    filemap::release(map, 4);
    filemap::drain_pending();
    drop_file(b"faulted");

    if let Err(e) = first {
        return slopos_testing::fail!("faulting page 0 failed: {:?}", e);
    }
    if let Err(e) = second {
        return slopos_testing::fail!("faulting page 1 failed: {:?}", e);
    }
    match served {
        Some(got) if got.as_slice() == expected.as_slice() => TestResult::Pass,
        Some(_) => slopos_testing::fail!("the faulted pages do not hold the file's bytes"),
        None => slopos_testing::fail!("reading through the page set failed"),
    }
}

/// Pages of the file the read-around test faults into: past one window.
const AROUND_PAGES: usize = 40;

/// A fault on an executable mapping reads the aligned window around its page,
/// the pages before it too, and every one holds its own bytes.
pub fn test_filemap_exec_fault_reads_the_window_around_it() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"text", AROUND_PAGES * PAGE, 5) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let verdict = read_around_body(inode);
    filemap::drain_pending();
    drop_file(b"text");
    verdict
}

#[inline(never)]
fn read_around_body(inode: InodeId) -> TestResult {
    let pages = AROUND_PAGES;
    let Some(expected) = pattern(pages * PAGE, 5) else {
        return slopos_testing::fail!("pattern alloc failed");
    };
    let map =
        match filemap::reserve_range(test_fs(), inode, 0, pages as u32, false, AccountId::NONE) {
            Ok(m) => m,
            Err(e) => return slopos_testing::fail!("reserve_range refused: {:?}", e),
        };
    let faulted = filemap::fault_page_in_set(map, 5, true);
    let mut held: [Option<UFrame>; AROUND_PAGES] = [const { None }; AROUND_PAGES];
    filemap::resident_in_set(map, 0, &mut held);
    let served = read_path(inode, 0, pages * PAGE);
    filemap::release(map, pages as u32 + 1);
    if let Err(e) = faulted {
        return slopos_testing::fail!("the fault failed: {:?}", e);
    }
    if let Some(page) = (0..32).find(|&p| held[p].is_none()) {
        return slopos_testing::fail!("page {} of the fault's window was not read", page);
    }
    if let Some(page) = (32..pages).find(|&p| !held[p].is_none()) {
        return slopos_testing::fail!("page {} past the fault's window was read", page);
    }
    match served {
        Some(got) if got.as_slice() == expected.as_slice() => TestResult::Pass,
        Some(_) => slopos_testing::fail!("the pages read around the fault hold other bytes"),
        None => slopos_testing::fail!("reading through the page set failed"),
    }
}

/// The page a file's last byte lands in is read short and zero-filled.
/// Refusing this is what stopped any file of non-page-aligned size mapping.
pub fn test_filemap_fault_zero_fills_past_the_end() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    const LEN: usize = 100;
    let inode = match seed_file(b"tailzero", LEN, 19) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let Some(expected) = pattern(LEN, 19) else {
        return slopos_testing::fail!("pattern alloc failed");
    };
    let map = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("faulting the only page failed: {:?}", e),
    };

    let mut whole = match KVec::<u8>::zeroed(PAGE) {
        Ok(v) => v,
        Err(_) => return slopos_testing::fail!("staging alloc failed"),
    };
    // Straight from the set: `read(2)` clips to the file's length, and the
    // zero-fill past it is exactly what this test is about.
    let served = filemap::read_through(test_fs(), inode, 0, whole.as_mut_slice());
    filemap::release(map, 1);
    filemap::drain_pending();
    drop_file(b"tailzero");

    if served != Some(PAGE) {
        return slopos_testing::fail!("the set served {:?} of a whole page", served);
    }
    if &whole.as_slice()[..LEN] != expected.as_slice() {
        return slopos_testing::fail!("the head of the page is not the file's bytes");
    }
    if whole.as_slice()[LEN..].iter().any(|b| *b != 0) {
        return slopos_testing::fail!("the tail past the end of the file is not zero");
    }
    TestResult::Pass
}

/// A page starting past the end of the file has nothing to read, and only that
/// page is refused — the extent reaching past it is the caller's business.
pub fn test_filemap_fault_wholly_past_the_end_is_refused() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"shortfile", 64, 3) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let reserved = filemap::reserve_range(test_fs(), inode, 0, 2, true, AccountId::NONE);
    let map = match reserved {
        Ok(m) => m,
        Err(e) => {
            drop_file(b"shortfile");
            return slopos_testing::fail!("an extent reaching past the end was refused: {:?}", e);
        }
    };
    let inside = filemap::fault_page_in_set(map, 0, false);
    let outside = filemap::fault_page_in_set(map, 1, false);
    filemap::release(map, if inside.is_ok() { 3 } else { 2 });
    filemap::drain_pending();
    drop_file(b"shortfile");

    if let Err(e) = inside {
        return slopos_testing::fail!("the page holding the file's bytes was refused: {:?}", e);
    }
    match outside {
        Err(FileMapError::PastEof) => {
            if FileMapError::PastEof.to_errno() != slopos_abi::Errno::EINVAL {
                return slopos_testing::fail!("a page past the end does not report EINVAL");
            }
            TestResult::Pass
        }
        Err(e) => slopos_testing::fail!("wrong refusal for a page past the end: {:?}", e),
        Ok(_) => slopos_testing::fail!("a page wholly past the end was populated"),
    }
}

/// A reservation pins nothing; frames and their charge arrive one fault at a
/// time.
pub fn test_filemap_reserve_range_populates_nothing() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    filemap::drain_pending();
    let Some(process) = ScratchProcess::new() else {
        return TestResult::Skipped;
    };
    let account = process.table().account();
    let inode = match seed_file(b"reserved", 3 * PAGE, 29) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let before = filemap::populated_page_count();

    let map = match filemap::reserve_range(test_fs(), inode, 0, 3, true, account) {
        Ok(m) => m,
        Err(e) => {
            drop_file(b"reserved");
            return slopos_testing::fail!("reserve_range refused: {:?}", e);
        }
    };
    let reserved_pages = filemap::populated_page_count();
    let reserved_charge = pinned_pages(account);
    let covered = filemap::covers_offset(test_fs(), inode, 0);

    let faulted = filemap::fault_page_in_set(map, 2, false);
    let after_pages = filemap::populated_page_count();
    let after_charge = pinned_pages(account);
    filemap::release(map, if faulted.is_ok() { 4 } else { 3 });
    filemap::drain_pending();
    let drained_charge = pinned_pages(account);
    drop_file(b"reserved");

    if reserved_pages != before {
        return slopos_testing::fail!(
            "reserve_range populated {} page(s)",
            reserved_pages - before
        );
    }
    if reserved_charge != 0 {
        return slopos_testing::fail!("reserve_range charged {} page(s)", reserved_charge);
    }
    if covered {
        return slopos_testing::fail!("an unpopulated extent claimed to cover its offsets");
    }
    if let Err(e) = faulted {
        return slopos_testing::fail!("faulting inside the reservation failed: {:?}", e);
    }
    if after_pages != before + 1 || after_charge != 1 {
        return slopos_testing::fail!(
            "one fault left {} populated page(s) and a charge of {}",
            after_pages - before,
            after_charge
        );
    }
    if drained_charge != 0 {
        return slopos_testing::fail!("the charge outlived the page set");
    }
    TestResult::Pass
}

/// Writeback writes the pages the set holds and no others: writing an
/// unfaulted one would put a hole over the file's own bytes.
pub fn test_filemap_writeback_skips_unpopulated_pages() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"halfmap", 2 * PAGE, 37) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let Some(expected) = pattern(2 * PAGE, 37) else {
        return slopos_testing::fail!("pattern alloc failed");
    };
    let map = match filemap::reserve_range(test_fs(), inode, 0, 2, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("reserve_range refused: {:?}", e),
    };
    // The *second* page only; the first stays a hole in the set.
    if let Err(e) = filemap::fault_page_in_set(map, 1, false) {
        return slopos_testing::fail!("faulting the second page failed: {:?}", e);
    }
    filemap::release(map, 1);

    const NEW: &[u8] = b"only-the-faulted-page";
    let _ = store(map, 1, 0, NEW);
    let flushed = filemap::flush(map);
    let synced = test_fs().sync();
    let head = device_read(inode, 0, 64);
    let tail = device_read(inode, PAGE as u64, NEW.len());
    filemap::release(map, 2);
    filemap::drain_pending();
    drop_file(b"halfmap");

    if let Err(e) = flushed {
        return slopos_testing::fail!("flush failed: {:?}", e);
    }
    if synced.is_err() {
        return slopos_testing::fail!("the fixture sync failed");
    }
    match head {
        Some(got) if got.as_slice() == &expected.as_slice()[..64] => {}
        Some(_) => {
            return slopos_testing::fail!("the writeback overwrote a page nobody faulted");
        }
        None => return slopos_testing::fail!("reading the image through a fresh cache failed"),
    }
    match tail {
        Some(got) if got.as_slice() == NEW => TestResult::Pass,
        Some(_) => slopos_testing::fail!("the faulted page's bytes never reached the image"),
        None => slopos_testing::fail!("reading the image through a fresh cache failed"),
    }
}

/// A `write(2)` into a mapped range lands in the page set and in the
/// filesystem: a read sees it, and nothing is owed for it.
pub fn test_filemap_write_through_is_read_back() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"writethru", PAGE, 11) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let map = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };

    const NEW: &[u8] = b"page-set-authority";
    let wrote = filemap::write_file(test_fs(), inode, 64, NEW);
    let through = read_path(inode, 64, NEW.len());
    let on_disk = fs_read(inode, 64, NEW.len());
    filemap::release(map, 1);
    filemap::drain_pending();
    drop_file(b"writethru");

    if wrote != Ok(NEW.len()) {
        return slopos_testing::fail!("the write path took {:?} bytes", wrote);
    }
    match through {
        Some(got) if got.as_slice() == NEW => {}
        _ => return slopos_testing::fail!("the read path did not see the stored bytes"),
    }
    match on_disk {
        Some(got) if got.as_slice() == NEW => TestResult::Pass,
        Some(_) => slopos_testing::fail!("the write stopped at the page set"),
        None => slopos_testing::fail!("reading the filesystem failed"),
    }
}

/// A mapped file's length is the filesystem's, not the page set's: the set
/// holds whole pages, so its last one has a zero-filled tail past EOF that
/// `read(2)` must never serve.
pub fn test_filemap_read_stops_at_eof() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    const LEN: usize = 40;
    let inode = match seed_file(b"shorteof", LEN, 13) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let map = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };

    let mut buf = match KVec::<u8>::zeroed(PAGE) {
        Ok(v) => v,
        Err(_) => return slopos_testing::fail!("staging alloc failed"),
    };
    let first = crate::vfs_file_ops::read_chunk(test_fs(), inode, 0, buf.as_mut_slice());
    let past = crate::vfs_file_ops::read_chunk(test_fs(), inode, LEN as u64, buf.as_mut_slice());
    filemap::release(map, 1);
    filemap::drain_pending();
    drop_file(b"shorteof");

    if first != Ok(LEN) {
        return slopos_testing::fail!(
            "a whole-page read of a {}-byte mapped file answered {:?}",
            LEN,
            first
        );
    }
    if past != Ok(0) {
        return slopos_testing::fail!("a read at EOF answered {:?} instead of 0", past);
    }
    TestResult::Pass
}

/// A removed name takes its page set out of lookup, so a reallocated inode
/// number cannot resolve to the previous file's pages. ext4 inode numbers
/// carry no generation, so the number is the only key there is.
pub fn test_filemap_forget_unkeys_the_inode() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"forgotten", PAGE, 17) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let map = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };
    const STORED: &[u8] = b"stored-before-the-unlink";
    let _ = store(map, 0, 0, STORED);
    // The last reference, so the set is queued rather than freed.
    filemap::release(map, 1);

    let sets_queued = filemap::mapped_inode_count();
    let _ = filemap::flush_inode(test_fs(), inode);
    filemap::forget_inode(test_fs(), inode);
    let covered = filemap::covers_offset(test_fs(), inode, 0);
    let faulted = filemap::fault_page_in_set(map, 0, false);
    let queued_after = filemap::pending_count();
    let sets_after = filemap::mapped_inode_count();
    let persisted = fs_read(inode, 0, STORED.len());
    drop_file(b"forgotten");

    if covered {
        return slopos_testing::fail!("a forgotten inode still resolves to its page set");
    }
    if faulted.is_ok() {
        return slopos_testing::fail!("a stale handle still populated a page");
    }
    if sets_after >= sets_queued {
        return slopos_testing::fail!(
            "forget did not release the unreferenced set ({} sets before, {} after)",
            sets_queued,
            sets_after
        );
    }
    if queued_after != 0 {
        return slopos_testing::fail!("a forgotten set was left owing writeback");
    }
    match persisted {
        Some(got) if got.as_slice() == STORED => TestResult::Pass,
        Some(_) => slopos_testing::fail!("the pre-unlink flush lost the stored bytes"),
        None => slopos_testing::fail!("reading the filesystem failed"),
    }
}

/// `flush` puts the pages back, and a sync makes the image itself carry them.
pub fn test_filemap_flush_reaches_the_device() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"flushed", PAGE, 23) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let map = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };

    const NEW: &[u8] = b"durable-through-the-page-set";
    let _ = store(map, 0, 128, NEW);
    let flushed = filemap::flush(map);
    let synced = test_fs().sync();
    let from_device = device_read(inode, 128, NEW.len());
    filemap::release(map, 1);
    filemap::drain_pending();
    drop_file(b"flushed");

    if let Err(e) = flushed {
        return slopos_testing::fail!("flush failed: {:?}", e);
    }
    if synced.is_err() {
        return slopos_testing::fail!("the fixture sync failed");
    }
    match from_device {
        Some(got) if got.as_slice() == NEW => TestResult::Pass,
        Some(_) => slopos_testing::fail!("the flushed bytes never reached the image"),
        None => slopos_testing::fail!("reading the image through a fresh cache failed"),
    }
}

/// The last release queues rather than writing back — it runs under a preempt
/// guard — and `drain_pending` is what completes it.
pub fn test_filemap_release_queues_the_writeback() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"queued", PAGE, 31) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let map = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };

    const NEW: &[u8] = b"queued-writeback";
    let _ = store(map, 0, 0, NEW);
    filemap::release(map, 1);

    let queued = filemap::pending_count();
    let sets_queued = filemap::mapped_inode_count();
    let before = fs_read(inode, 0, NEW.len());
    filemap::drain_pending();
    let sets_drained = filemap::mapped_inode_count();
    let after = fs_read(inode, 0, NEW.len());
    drop_file(b"queued");

    if queued == 0 {
        return slopos_testing::fail!("the last release wrote back inline instead of queueing");
    }
    match before {
        Some(got) if got.as_slice() == NEW => {
            return slopos_testing::fail!("the release performed the writeback itself");
        }
        None => return slopos_testing::fail!("reading the filesystem failed"),
        Some(_) => {}
    }
    match after {
        Some(got) if got.as_slice() == NEW => {}
        _ => return slopos_testing::fail!("drain_pending did not write the pages back"),
    }
    if filemap::pending_count() != 0 {
        return slopos_testing::fail!("drain_pending left work queued");
    }
    if sets_drained >= sets_queued {
        return slopos_testing::fail!(
            "drain_pending kept the page set ({} sets before, {} after)",
            sets_queued,
            sets_drained
        );
    }
    TestResult::Pass
}

/// The derived page ceiling refuses the fault that would cross it, as
/// `ENOMEM` — reached by lowering the ceiling rather than by pinning a quarter
/// of the machine.
pub fn test_filemap_page_ceiling_refuses() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    filemap::drain_pending();
    let inode = match seed_file(b"ceiling", 2 * PAGE, 5) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    // Room for exactly one more page than the registry already holds.
    filemap::reclaim::hold_for_test(true);
    let previous = filemap::set_page_ceiling_for_test(filemap::populated_page_count() + 1);
    let verdict = ceiling_probe(inode);
    filemap::set_page_ceiling_for_test(previous);
    filemap::reclaim::hold_for_test(false);
    filemap::drain_pending();
    drop_file(b"ceiling");
    match verdict {
        Ok(()) => TestResult::Pass,
        Err(why) => slopos_testing::fail!("{}", why),
    }
}

/// Its own frame so the ceiling is restored whatever this decides.
#[inline(never)]
fn ceiling_probe(inode: InodeId) -> Result<(), &'static str> {
    let map = filemap::reserve_range(test_fs(), inode, 0, 2, true, AccountId::NONE)
        .map_err(|_| "reserve_range refused a two-page extent")?;
    let first = filemap::fault_page_in_set(map, 0, false);
    let second = filemap::fault_page_in_set(map, 1, false);
    filemap::release(
        map,
        2 + u32::from(first.is_ok()) + u32::from(second.is_ok()),
    );
    if first.is_err() {
        return Err("the fault below the ceiling was refused");
    }
    match second {
        Err(FileMapError::TooManyPages | FileMapError::Full) => {
            if FileMapError::Full.to_errno() != slopos_abi::Errno::ENOMEM {
                return Err("the page ceiling does not report ENOMEM");
            }
            Ok(())
        }
        Err(_) => Err("wrong refusal at the page ceiling"),
        Ok(_) => Err("a fault past the page ceiling was populated"),
    }
}

/// The registry holds exactly `MAX_MAPPED_INODES` sets, and the one past that
/// is refused as `ENOMEM` without disturbing the sets already held.
pub fn test_filemap_inode_cap_refuses() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    filemap::drain_pending();
    let before = filemap::mapped_inode_count();
    let verdict = inode_cap_probe(before);
    filemap::drain_pending();
    match verdict {
        Ok(()) => {
            // Asked of the fixtures themselves rather than of the global count,
            // which an earlier test's process still tearing down also moves.
            let survivor = (0..=MAX_MAPPED_INODES)
                .map(|i| SYNTHETIC_INODE + i as InodeId)
                .find(|&inode| filemap::covers_offset(test_fs(), inode, 0));
            if let Some(inode) = survivor {
                return slopos_testing::fail!(
                    "the cap fixture for inode {} outlived its release",
                    inode
                );
            }
            TestResult::Pass
        }
        Err(why) => slopos_testing::fail!("{}", why),
    }
}

/// Its own frame: the handle list lives here.
#[inline(never)]
fn inode_cap_probe(before: usize) -> Result<(), &'static str> {
    let mut held: KVec<FileMapRef> = KVec::new();
    let mut refusal = None;
    for i in 0..=MAX_MAPPED_INODES {
        let inode = SYNTHETIC_INODE + i as InodeId;
        // Read-only, so the reservation asks the filesystem nothing at all and
        // an inode number no file has is a legal key.
        match filemap::reserve_range(test_fs(), inode, 0, 1, false, AccountId::NONE) {
            Ok(map) => {
                if held.push(map).is_err() {
                    release_all(&held);
                    filemap::release(map, 1);
                    return Err("handle list alloc failed");
                }
            }
            Err(e) => {
                refusal = Some(e);
                break;
            }
        }
    }
    let taken = held.len();
    let live = filemap::mapped_inode_count();
    release_all(&held);

    match refusal {
        None => Err("the registry accepted one set per slot and then another"),
        Some(FileMapError::TooManyInodes) => {
            if FileMapError::TooManyInodes.to_errno() != slopos_abi::Errno::ENOMEM {
                return Err("the inode cap does not report ENOMEM");
            }
            if taken != MAX_MAPPED_INODES - before {
                return Err("the registry refused before every slot was taken");
            }
            if live != MAX_MAPPED_INODES {
                return Err("the registry lost a set while it was being filled");
            }
            Ok(())
        }
        Some(_) => Err("wrong refusal past the inode cap"),
    }
}

fn release_all(held: &KVec<FileMapRef>) {
    for map in held.iter() {
        filemap::release(*map, 1);
    }
}

/// A principal holds only its share of the registry's slots, and a second one
/// still gets what it has not taken. Without this one process cornered them.
pub fn test_filemap_inode_share_bounds_one_principal() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    filemap::drain_pending();
    let Some(first) = ScratchProcess::new() else {
        return TestResult::Skipped;
    };
    let Some(second) = ScratchProcess::new() else {
        return TestResult::Skipped;
    };
    let verdict = inode_share_probe(first.table().account(), second.table().account());
    filemap::drain_pending();
    match verdict {
        Ok(()) => TestResult::Pass,
        Err(why) => slopos_testing::fail!("{}", why),
    }
}

/// Its own frame: the handle list lives here.
#[inline(never)]
fn inode_share_probe(one: AccountId, two: AccountId) -> Result<(), &'static str> {
    let mut held: KVec<FileMapRef> = KVec::new();
    let mut verdict = Ok(());
    for i in 0..MAX_INODES_PER_ACCOUNT {
        let inode = SYNTHETIC_INODE + i as InodeId;
        match filemap::reserve_range(test_fs(), inode, 0, 1, false, one) {
            Ok(map) => {
                if held.push(map).is_err() {
                    filemap::release(map, 1);
                    verdict = Err("handle list alloc failed");
                    break;
                }
            }
            Err(_) => {
                verdict = Err("a principal was refused inside its own share");
                break;
            }
        }
    }

    // One past its own share, on a slot the registry still has free.
    if verdict.is_ok() {
        let inode = SYNTHETIC_INODE + MAX_INODES_PER_ACCOUNT as InodeId;
        match filemap::reserve_range(test_fs(), inode, 0, 1, false, one) {
            Err(FileMapError::TooManyInodes) => {}
            Err(_) => verdict = Err("wrong refusal past a principal's slot share"),
            Ok(map) => {
                filemap::release(map, 1);
                verdict = Err("a principal took more than its share of the slots");
            }
        }
    }

    // The other principal's own share, which the registry still has slots for.
    if verdict.is_ok() {
        let inode = SYNTHETIC_INODE + MAX_INODES_PER_ACCOUNT as InodeId + 1;
        match filemap::reserve_range(test_fs(), inode, 0, 1, false, two) {
            Ok(map) => filemap::release(map, 1),
            Err(_) => verdict = Err("a second principal was denied a slot the registry still had"),
        }
    }

    release_all(&held);
    verdict
}

/// The frames a principal pins are charged to it and bounded by its account's
/// pinned-page ceiling, which boot derives from usable memory.
pub fn test_filemap_page_share_bounds_one_principal() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    filemap::drain_pending();
    if filemap::populated_page_count() != 0 {
        // A live mapping elsewhere in the image moves the share this computes.
        return TestResult::Skipped;
    }
    let Some(process) = ScratchProcess::new() else {
        return TestResult::Skipped;
    };
    let account = process.table().account();
    let inode = match seed_file(b"pageshare", 3 * PAGE, 53) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let previous =
        slopos_ostd::process::quota::stats(account, slopos_abi::quota::ResourceKind::PinnedBytes)
            .map_or(slopos_ostd::process::quota::NO_LIMIT, |s| s.limit);
    slopos_ostd::process::quota::set_limit(
        account,
        slopos_abi::quota::ResourceKind::PinnedBytes,
        2,
    );
    let verdict = page_share_probe(inode, account);
    slopos_ostd::process::quota::set_limit(
        account,
        slopos_abi::quota::ResourceKind::PinnedBytes,
        previous,
    );
    filemap::drain_pending();
    let leaked = pinned_pages(account);
    drop_file(b"pageshare");
    match verdict {
        Ok(()) if leaked != 0 => slopos_testing::fail!("the charge outlived the page set"),
        Ok(()) => TestResult::Pass,
        Err(why) => slopos_testing::fail!("{}", why),
    }
}

/// Its own frame so the ceiling is restored whatever this decides.
#[inline(never)]
fn page_share_probe(inode: InodeId, account: AccountId) -> Result<(), &'static str> {
    let map = filemap::reserve_range(test_fs(), inode, 0, 3, true, account)
        .map_err(|_| "reserve_range refused a three-page extent")?;
    let mut refs = 3u32;
    let mut outcome = Ok(());
    for page in 0..3u64 {
        let faulted = filemap::fault_page_in_set(map, page, false);
        if faulted.is_ok() {
            refs += 1;
        }
        match (page, faulted) {
            (0 | 1, Err(_)) => {
                outcome = Err("a principal was refused inside its own page share");
                break;
            }
            (2, Ok(_)) => {
                outcome = Err("a principal pinned more than its share of the ceiling");
                break;
            }
            (2, Err(FileMapError::TooManyPages)) => {}
            (2, Err(_)) => {
                outcome = Err("wrong refusal past a principal's page share");
                break;
            }
            _ => {}
        }
    }
    if outcome.is_ok() && pinned_pages(account) != 2 {
        outcome = Err("the frames were not charged to the mapping principal");
    }
    filemap::release(map, refs);
    outcome
}

/// A set outlives the principal that grew it whenever another process is
/// still mapping it. The holder is charged for it instead, so unreclaimable
/// frames cannot end up charged to a retired account.
pub fn test_filemap_orphaned_set_is_adopted_by_its_holder() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    filemap::drain_pending();
    let Some(grower) = ScratchProcess::new() else {
        return TestResult::Skipped;
    };
    let Some(heir) = ScratchProcess::new() else {
        return TestResult::Skipped;
    };
    let heir_account = heir.table().account();
    let verdict = adopt_probe(grower, heir_account);
    filemap::drain_pending();
    drop_file(b"adopted");
    match verdict {
        Ok(()) => {
            if pinned_pages(heir_account) != 0 {
                return slopos_testing::fail!("the adopted charge outlived the page set");
            }
            TestResult::Pass
        }
        Err(why) => slopos_testing::fail!("{}", why),
    }
}

#[inline(never)]
fn adopt_probe(grower: ScratchProcess, heir: AccountId) -> Result<(), &'static str> {
    let inode = seed_file(b"adopted", PAGE, 7)?;
    let grower_account = grower.table().account();
    let map = map_page(inode, 0, true, grower_account).map_err(|_| "the fixture fault failed")?;
    if pinned_pages(grower_account) == 0 {
        filemap::release(map, 1);
        return Err("the frames were not charged to the principal that faulted the page");
    }
    // The set survives on this handle's reference; its owner does not.
    drop(grower);

    let adopted = filemap::retain(map, 1, true, heir) && pinned_pages(heir) == 1;
    filemap::release(map, 1);
    filemap::release(map, 1);
    if !adopted {
        return Err("the holder did not adopt a set whose owner had exited");
    }
    Ok(())
}

fn pinned_pages(account: AccountId) -> u32 {
    slopos_ostd::process::quota::stats(account, slopos_abi::quota::ResourceKind::PinnedBytes)
        .map(|stats| stats.used)
        .unwrap_or(0)
}

/// A `write(2)` crossing the trailing edge of a mapped range must not come
/// back short: the loop in `FileOps::write` continues past the boundary.
pub fn test_filemap_write_past_the_mapped_edge_is_whole() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"crossedge", 2 * PAGE, 41) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    // Page 0 only, so the second half of the write lands past the coverage.
    let map = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };
    let Some(vnode) = crate::vfs_file_ops::vnode_handle_for_tests(test_fs(), inode) else {
        return slopos_testing::fail!("could not open a vnode over the fixture");
    };

    let payload = match pattern(PAGE, 91) {
        Some(p) => p,
        None => return slopos_testing::fail!("payload alloc failed"),
    };
    let wrote = {
        let source = slopos_abi::io::KernelIoBufRef::new(payload.as_slice());
        slopos_abi::file_ops::FileOps::write(
            &crate::vfs_file_ops::VFS_FILE_OPS,
            vnode,
            &source,
            PAGE as u64 / 2,
            0,
        )
    };
    let readback = read_path(inode, PAGE as u64 / 2, PAGE);
    crate::vfs_file_ops::drop_vnode_for_tests(vnode);
    filemap::release(map, 1);
    filemap::drain_pending();
    drop_file(b"crossedge");

    if wrote != PAGE as isize {
        return slopos_testing::fail!(
            "a {}-byte write across the mapped edge returned {}",
            PAGE,
            wrote
        );
    }
    match readback {
        Some(got) if got.as_slice() == payload.as_slice() => TestResult::Pass,
        Some(_) => slopos_testing::fail!("the bytes across the edge did not all land"),
        None => slopos_testing::fail!("reading the written range failed"),
    }
}

/// A chunk that *starts below* a mapped range must not run into it: the bytes
/// inside the coverage have to reach the page set, or no mapper can see them.
pub fn test_filemap_write_from_below_reaches_the_set() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"frombelow", 2 * PAGE, 43) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    // The *second* page only: the write below it must stop at the boundary.
    let map = match map_page(inode, 1, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };
    let Some(vnode) = crate::vfs_file_ops::vnode_handle_for_tests(test_fs(), inode) else {
        return slopos_testing::fail!("could not open a vnode over the fixture");
    };

    const SPAN: usize = 200;
    const BELOW: usize = 96;
    let offset = PAGE as u64 - BELOW as u64;
    let payload = match pattern(SPAN, 77) {
        Some(p) => p,
        None => return slopos_testing::fail!("payload alloc failed"),
    };
    let wrote = {
        let source = slopos_abi::io::KernelIoBufRef::new(payload.as_slice());
        slopos_abi::file_ops::FileOps::write(
            &crate::vfs_file_ops::VFS_FILE_OPS,
            vnode,
            &source,
            offset,
            0,
        )
    };
    // Straight from the set, so this fails if the bytes went to the filesystem.
    let mut seen = match KVec::<u8>::zeroed(SPAN - BELOW) {
        Ok(v) => v,
        Err(_) => return slopos_testing::fail!("staging alloc failed"),
    };
    let served = filemap::read_through(test_fs(), inode, PAGE as u64, seen.as_mut_slice());
    crate::vfs_file_ops::drop_vnode_for_tests(vnode);
    filemap::release(map, 1);
    filemap::drain_pending();
    drop_file(b"frombelow");

    if wrote != SPAN as isize {
        return slopos_testing::fail!("a {}-byte write returned {}", SPAN, wrote);
    }
    if served != Some(SPAN - BELOW) {
        return slopos_testing::fail!("the page set served {:?} of the covered tail", served);
    }
    if seen.as_slice() != &payload.as_slice()[BELOW..] {
        return slopos_testing::fail!("the covered part of the write bypassed the page set");
    }
    TestResult::Pass
}

/// `msync(MS_ASYNC)` on a mapping of a removed file must not queue: nothing
/// would pick the entry up, and the flusher's park predicate reads that count.
pub fn test_filemap_queue_flush_on_a_forgotten_set_is_refused() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"asyncgone", PAGE, 47) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let map = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };
    // The mapping stays, so the set survives being forgotten.
    filemap::forget_inode(test_fs(), inode);
    let queued = filemap::queue_flush(map);
    let pending = filemap::pending_count();
    // `flush` on the same handle is not an argument error either.
    let flushed = filemap::flush(map);
    filemap::release(map, 1);
    let after_release = filemap::pending_count();
    filemap::drain_pending();
    drop_file(b"asyncgone");

    if !queued {
        return slopos_testing::fail!("queue_flush reported a stale handle for a live set");
    }
    if pending != 0 {
        return slopos_testing::fail!(
            "a forgotten set took a queue entry nothing can complete ({} pending)",
            pending
        );
    }
    if flushed.is_err() {
        return slopos_testing::fail!("msync of a removed file's mapping failed: {:?}", flushed);
    }
    if after_release != 0 {
        return slopos_testing::fail!("releasing a forgotten set queued work ({})", after_release);
    }
    TestResult::Pass
}

/// A read-only shared mapping must not arm the writeback: rewriting every page
/// of an unmodified file stamps its timestamps and un-attests its blocks.
pub fn test_filemap_readonly_mapping_does_not_arm_writeback() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"readonlym", PAGE, 59) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let map = match map_page(inode, 0, false, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };
    // One page-sized reference, as a read-only mapping takes.
    if !filemap::retain(map, 1, false, AccountId::NONE) {
        return slopos_testing::fail!("retain reported a stale handle");
    }
    filemap::release(map, 1);
    // Move the file *behind* the set, so a writeback is visible as a revert.
    const LATER: &[u8] = b"written-after-the-mapping";
    if test_fs().write(inode, 0, LATER).is_err() {
        return slopos_testing::fail!("writing behind the page set failed");
    }
    filemap::release(map, 1);
    filemap::drain_pending();
    let survivor = fs_read(inode, 0, LATER.len());
    drop_file(b"readonlym");

    match survivor {
        Some(got) if got.as_slice() == LATER => TestResult::Pass,
        Some(_) => {
            slopos_testing::fail!("a read-only mapping's release rewrote the file")
        }
        None => slopos_testing::fail!("reading the filesystem failed"),
    }
}

/// The registry self-heals: a set queued by a caller with nobody to drain it
/// must not hold its slot against the next mapping, or a boot whose root runs
/// no ext4 flusher answers `ENOMEM` to file `mmap` forever.
pub fn test_filemap_reserve_drains_a_queued_release() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let first = match seed_file(b"selfheal1", PAGE, 61) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let map = match map_page(first, 0, true, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("mapping the page failed: {:?}", e),
    };
    // Exactly what a process exit leaves behind: queued, with no flusher.
    filemap::release(map, 1);
    if filemap::pending_count() == 0 {
        return slopos_testing::fail!("the release did not queue");
    }

    let second = match seed_file(b"selfheal2", PAGE, 63) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the second file: {}", why),
    };
    let reserved = filemap::reserve_range(test_fs(), second, 0, 1, true, AccountId::NONE);
    let pending_after = filemap::pending_count();
    if let Ok(map2) = reserved {
        filemap::release(map2, 1);
    }
    filemap::drain_pending();
    drop_file(b"selfheal1");
    drop_file(b"selfheal2");

    if reserved.is_err() {
        return slopos_testing::fail!("the second reservation failed: {:?}", reserved.err());
    }
    if pending_after != 0 {
        return slopos_testing::fail!(
            "reserve_range left {} queued release(s) behind it",
            pending_after
        );
    }
    TestResult::Pass
}

/// A sealed inode refuses a writable page set. `mmap(2)`'s descriptor gate is
/// the primary check; the set enforces it itself because it is what every
/// other reader's `read(2)` is routed through.
pub fn test_filemap_sealed_inode_refuses_a_writable_set() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"sealedmap", PAGE, 67) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    if test_fs().set_sealed(inode).is_err() {
        return slopos_testing::fail!("sealing the fixture failed");
    }

    let writable = filemap::reserve_range(test_fs(), inode, 0, 1, true, AccountId::NONE);
    let readable = filemap::reserve_range(test_fs(), inode, 0, 1, false, AccountId::NONE);
    if let Ok(map) = readable {
        filemap::release(map, 1);
    }
    if let Ok(map) = writable {
        filemap::release(map, 1);
    }
    filemap::drain_pending();
    drop_file(b"sealedmap");

    match writable {
        Err(FileMapError::WriteRefused) => {
            if FileMapError::WriteRefused.to_errno() != slopos_abi::Errno::EACCES {
                return slopos_testing::fail!("a refused writable mapping is not EACCES");
            }
        }
        Err(e) => return slopos_testing::fail!("wrong refusal for a sealed inode: {:?}", e),
        Ok(_) => return slopos_testing::fail!("a sealed inode accepted a writable page set"),
    }
    if readable.is_err() {
        return slopos_testing::fail!("a sealed inode refused a read-only page set");
    }
    TestResult::Pass
}

/// A seal is final for what a file's readers see: refused while a writable
/// shared mapping could store past it, and a `write(2)` through a descriptor
/// opened before it lands nowhere.
pub fn test_filemap_a_seal_holds_against_the_page_set() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"sealset", PAGE, 71) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let seal = || filemap::seal_unmapped(test_fs(), inode, || test_fs().set_sealed(inode));
    const STORED: &[u8] = b"before-the-seal!";
    let mapped_seal = match map_page(inode, 0, true, AccountId::NONE) {
        Ok(map) => {
            let sealed = seal();
            // Owed by a mapping already gone when the seal comes.
            let _ = store(map, 0, 0, STORED);
            filemap::release(map, 1);
            sealed
        }
        Err(e) => return slopos_testing::fail!("mapping the page writable failed: {:?}", e),
    };
    let sealed = seal();
    let reader = map_page(inode, 0, false, AccountId::NONE);
    let wrote = filemap::write_file(test_fs(), inode, 0, b"past-the-seal");
    let seen = read_path(inode, 0, STORED.len());
    let on_disk = fs_read(inode, 0, STORED.len());
    if let Ok(map) = reader {
        filemap::release(map, 1);
    }
    filemap::drain_pending();
    drop_file(b"sealset");

    if mapped_seal != Err(VfsError::Busy) {
        return slopos_testing::fail!("a writably mapped file sealed: {:?}", mapped_seal);
    }
    if let Err(e) = reader {
        return slopos_testing::fail!("mapping the page read-only failed: {:?}", e);
    }
    if sealed.is_err() {
        return slopos_testing::fail!("a file mapped read-only refused its seal: {:?}", sealed);
    }
    // The fixture answers every ext4 refusal with the one error.
    if wrote.is_ok() {
        return slopos_testing::fail!("a write into a sealed file's page set was taken");
    }
    match (seen, on_disk) {
        (Some(seen), Some(on_disk))
            if seen.as_slice() == STORED && on_disk.as_slice() == STORED =>
        {
            TestResult::Pass
        }
        _ => slopos_testing::fail!("a sealed file lost what was stored before its seal"),
    }
}

slopos_testing::stest!(name = test_filemap_fault_serves_the_files_bytes, suite = fs);
slopos_testing::stest!(
    name = test_filemap_exec_fault_reads_the_window_around_it,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_a_seal_holds_against_the_page_set,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_fault_zero_fills_past_the_end,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_fault_wholly_past_the_end_is_refused,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_reserve_range_populates_nothing,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_writeback_skips_unpopulated_pages,
    suite = fs
);
slopos_testing::stest!(name = test_filemap_write_through_is_read_back, suite = fs);
slopos_testing::stest!(name = test_filemap_flush_reaches_the_device, suite = fs);
slopos_testing::stest!(name = test_filemap_release_queues_the_writeback, suite = fs);
slopos_testing::stest!(name = test_filemap_page_ceiling_refuses, suite = fs);
slopos_testing::stest!(name = test_filemap_inode_cap_refuses, suite = fs);
slopos_testing::stest!(name = test_filemap_read_stops_at_eof, suite = fs);
slopos_testing::stest!(name = test_filemap_forget_unkeys_the_inode, suite = fs);
slopos_testing::stest!(
    name = test_filemap_write_past_the_mapped_edge_is_whole,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_write_from_below_reaches_the_set,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_queue_flush_on_a_forgotten_set_is_refused,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_readonly_mapping_does_not_arm_writeback,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_reserve_drains_a_queued_release,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_sealed_inode_refuses_a_writable_set,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_inode_share_bounds_one_principal,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_page_share_bounds_one_principal,
    suite = fs
);
slopos_testing::stest!(
    name = test_filemap_orphaned_set_is_adopted_by_its_holder,
    suite = fs
);

/// The last mapping going keeps the pages as a cache of the file: the next
/// mapping of the inode starts with them, and a `write(2)` to a cached page
/// retires the cache rather than being lost under it.
pub fn test_filemap_idle_set_serves_the_next_mapping() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"cached", 3 * PAGE, 41) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let verdict = idle_set_body(inode);
    filemap::drain_pending();
    drop_file(b"cached");
    verdict
}

#[inline(never)]
fn idle_set_body(inode: InodeId) -> TestResult {
    let map = match filemap::reserve_range(test_fs(), inode, 0, 3, false, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("reserve_range refused: {:?}", e),
    };
    // One fault reads the rest of the extent ahead.
    let faulted = filemap::fault_page_in_set(map, 0, false);
    let idle_before = filemap::idle_page_count();
    filemap::release(map, 4);
    filemap::drain_pending();
    if let Err(e) = faulted {
        return slopos_testing::fail!("faulting page 0 failed: {:?}", e);
    }
    if filemap::idle_page_count() < idle_before + 3 {
        return slopos_testing::fail!("the unmapped set kept no pages");
    }

    let before = filemap::populated_page_count();
    let again = match filemap::reserve_range(test_fs(), inode, 0, 3, false, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("the second reservation refused: {:?}", e),
    };
    let revived = filemap::populated_page_count().saturating_sub(before);
    filemap::release(again, 3);
    filemap::drain_pending();
    if revived < 3 {
        return slopos_testing::fail!("the next mapping started without the cached pages");
    }

    const NEW: &[u8] = b"written-under-the-cache";
    if filemap::write_file(test_fs(), inode, 0, NEW) != Ok(NEW.len()) {
        return slopos_testing::fail!("the write was refused");
    }
    match (read_path(inode, 0, NEW.len()), fs_read(inode, 0, NEW.len())) {
        (Some(read), Some(stored)) if read.as_slice() == NEW && stored.as_slice() == NEW => {
            TestResult::Pass
        }
        _ => slopos_testing::fail!("a write under an idle cache is not what reads return"),
    }
}

slopos_testing::stest!(
    name = test_filemap_idle_set_serves_the_next_mapping,
    suite = fs
);

/// A fault whose mapping was unmapped while it was in flight still finds the
/// set, now parked. The reference it takes must unpark it: eviction frees an
/// idle set's frames, and the fault is about to map one.
pub fn test_filemap_fault_on_a_parked_set_holds_its_frames() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"parked", 2 * PAGE, 43) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let verdict = parked_fault_body(inode);
    filemap::drain_pending();
    drop_file(b"parked");
    verdict
}

#[inline(never)]
fn parked_fault_body(inode: InodeId) -> TestResult {
    let map = match filemap::reserve_range(test_fs(), inode, 0, 2, false, AccountId::NONE) {
        Ok(m) => m,
        Err(e) => return slopos_testing::fail!("reserve_range refused: {:?}", e),
    };
    let first = filemap::fault_page_in_set(map, 0, false);
    // The mapping goes: its two references and the fault's.
    filemap::release(map, 3);
    filemap::drain_pending();
    if let Err(e) = first {
        return slopos_testing::fail!("faulting page 0 failed: {:?}", e);
    }

    // The in-flight fault reaches the parked set.
    let late = match filemap::fault_page_in_set(map, 0, false) {
        Ok(frame) => frame.paddr(),
        Err(e) => return slopos_testing::fail!("the late fault was refused: {:?}", e),
    };
    filemap::drop_idle_sets();
    let mut held: [Option<UFrame>; 1] = [None];
    filemap::resident_in_set(map, 0, &mut held);
    filemap::release(map, 1);
    filemap::drain_pending();
    let kept = held[0].as_ref().map(UFrame::paddr);
    if kept != Some(late) {
        return slopos_testing::fail!(
            "eviction took the page a fault held: set has {:?}, fault mapped {:#x}",
            kept,
            late.as_u64()
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_filemap_fault_on_a_parked_set_holds_its_frames,
    suite = fs
);

/// [`TestFs`] with a `stat` that promises [`SHORT_FS_PAGES`] pages whatever
/// the file holds, so a fill's read comes back short of what it asked for —
/// what a truncate racing the fault looks like from the page set.
struct ShortFs;

static SHORT_FS: ShortFs = ShortFs;

const SHORT_FS_PAGES: usize = 3;

/// The page [`ShortFs`] cannot read, as a bad sector under it.
static SHORT_FS_BAD_PAGE: AtomicU64 = AtomicU64::new(u64::MAX);

/// While set, [`ShortFs`] has no memory to read with.
static SHORT_FS_STARVED: AtomicBool = AtomicBool::new(false);

impl FileSystem for ShortFs {
    fn name(&self) -> &'static str {
        "ext4-filemap-short"
    }

    fn root_inode(&self) -> InodeId {
        TEST_FS.root_inode()
    }

    fn lookup(&self, parent: InodeId, name: &[u8]) -> VfsResult<InodeId> {
        TEST_FS.lookup(parent, name)
    }

    fn stat(&self, inode: InodeId) -> VfsResult<FileStat> {
        TEST_FS.stat(inode)?;
        Ok(FileStat::new_file(inode, (SHORT_FS_PAGES * PAGE) as u64))
    }

    fn read(&self, inode: InodeId, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        TEST_FS.read(inode, offset, buf)
    }

    fn read_pages(&self, inode: InodeId, offset: u64, pages: &mut [&mut [u8]]) -> VfsResult<usize> {
        if SHORT_FS_STARVED.load(Ordering::Relaxed) {
            return Err(VfsError::NoMemory);
        }
        let first = offset / PAGE as u64;
        if (first..first + pages.len() as u64).contains(&SHORT_FS_BAD_PAGE.load(Ordering::Relaxed))
        {
            return Err(VfsError::IoError);
        }
        TEST_FS.read_pages(inode, offset, pages)
    }

    fn write(&self, inode: InodeId, offset: u64, buf: &[u8]) -> VfsResult<usize> {
        if SHORT_FS_STARVED.load(Ordering::Relaxed) {
            return Err(VfsError::NoMemory);
        }
        TEST_FS.write(inode, offset, buf)
    }

    fn create_owned(
        &self,
        parent: InodeId,
        name: &[u8],
        file_type: FileType,
        owner: crate::vfs::Owner,
        mode: u16,
    ) -> VfsResult<InodeId> {
        TEST_FS.create_owned(parent, name, file_type, owner, mode)
    }

    fn unlink(&self, parent: InodeId, name: &[u8]) -> VfsResult<()> {
        TEST_FS.unlink(parent, name)
    }

    fn readdir(
        &self,
        inode: InodeId,
        offset: usize,
        callback: &mut dyn FnMut(&[u8], InodeId, FileType) -> bool,
    ) -> VfsResult<usize> {
        TEST_FS.readdir(inode, offset, callback)
    }
}

/// A fault reads the pages around it in the same request. One of those being
/// unreadable must not fail a page that reads well.
pub fn test_filemap_fault_survives_an_unreadable_neighbour() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"badpage", PAGE, 29) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let reserved = filemap::reserve_range(
        &SHORT_FS,
        inode,
        0,
        SHORT_FS_PAGES as u32,
        false,
        AccountId::NONE,
    );
    let verdict = match reserved {
        Ok(map) => {
            SHORT_FS_BAD_PAGE.store(1, Ordering::Relaxed);
            let good = filemap::fault_page_in_set(map, 0, false);
            let bad = filemap::fault_page_in_set(map, 1, false);
            SHORT_FS_BAD_PAGE.store(u64::MAX, Ordering::Relaxed);
            let took = u32::from(good.is_ok()) + u32::from(bad.is_ok());
            filemap::release(map, SHORT_FS_PAGES as u32 + took);
            filemap::drain_pending();
            match (good, bad) {
                (Ok(_), Err(FileMapError::Io)) => TestResult::Pass,
                (Err(e), _) => slopos_testing::fail!("the readable page failed: {:?}", e),
                (_, bad) => slopos_testing::fail!("the unreadable page answered {:?}", bad),
            }
        }
        Err(e) => slopos_testing::fail!("reserve_range refused: {:?}", e),
    };
    filemap::forget_inode(&SHORT_FS, inode);
    drop_file(b"badpage");
    verdict
}

slopos_testing::stest!(
    name = test_filemap_fault_survives_an_unreadable_neighbour,
    suite = fs
);

/// A read the filesystem had no memory for is a shortage to the fault, which
/// asks for memory, where a failed device ends the process.
pub fn test_filemap_fault_tells_a_shortage_from_a_failed_read() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    let inode = match seed_file(b"starved", PAGE, 31) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let reserved = filemap::reserve_range(&SHORT_FS, inode, 0, 1, false, AccountId::NONE);
    let verdict = match reserved {
        Ok(map) => {
            let ops = filemap::filemap_ops();
            let how = HowFaulted {
                read_around: false,
                over_share: false,
            };
            SHORT_FS_STARVED.store(true, Ordering::Relaxed);
            let starved = ops.fault_page(map, 0, how).map(|_| ());
            SHORT_FS_STARVED.store(false, Ordering::Relaxed);
            SHORT_FS_BAD_PAGE.store(0, Ordering::Relaxed);
            let failed = ops.fault_page(map, 0, how).map(|_| ());
            SHORT_FS_BAD_PAGE.store(u64::MAX, Ordering::Relaxed);
            let took = u32::from(starved.is_ok()) + u32::from(failed.is_ok());
            filemap::release(map, 1 + took);
            filemap::drain_pending();
            match (starved, failed) {
                (
                    Err(FilePageError::NoMemory),
                    Err(FilePageError::Refused(slopos_abi::Errno::EIO)),
                ) => TestResult::Pass,
                other => slopos_testing::fail!("shortage and failed read answered {:?}", other),
            }
        }
        Err(e) => slopos_testing::fail!("reserve_range refused: {:?}", e),
    };
    filemap::forget_inode(&SHORT_FS, inode);
    drop_file(b"starved");
    verdict
}

slopos_testing::stest!(
    name = test_filemap_fault_tells_a_shortage_from_a_failed_read,
    suite = fs
);

/// A writeback cut short for want of memory loses nothing: the set stays
/// queued with what its mapping stored, and the next drain writes it.
pub fn test_filemap_writeback_cut_short_is_tried_again() -> TestResult {
    const STORED: &[u8] = b"stored-before-the-shortage";
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    filemap::drain_pending();
    let inode = match seed_file(b"cutshort", PAGE, 37) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let outcome = match filemap::reserve_range(&SHORT_FS, inode, 0, 1, true, AccountId::NONE) {
        Ok(map) => {
            let faulted = filemap::fault_page_in_set(map, 0, false).is_ok();
            let stored = store(map, 0, 0, STORED);
            SHORT_FS_STARVED.store(true, Ordering::Relaxed);
            filemap::release(map, 1 + u32::from(faulted));
            let starved = filemap::drain_pending();
            SHORT_FS_STARVED.store(false, Ordering::Relaxed);
            Ok((stored, starved, filemap::drain_pending()))
        }
        Err(e) => Err(e),
    };
    let on_disk = fs_read(inode, 0, STORED.len());
    filemap::forget_inode(&SHORT_FS, inode);
    drop_file(b"cutshort");
    if outcome != Ok((true, false, true)) {
        return slopos_testing::fail!("stored, drained short, drained: {:?}", outcome);
    }
    match on_disk {
        Some(got) if got.as_slice() == STORED => TestResult::Pass,
        _ => slopos_testing::fail!("the shortage lost what the mapping had stored"),
    }
}

slopos_testing::stest!(
    name = test_filemap_writeback_cut_short_is_tried_again,
    suite = fs
);

/// A page a mapping still has when its file is cut is cleared and stays the
/// file's: it is counted and charged as before, and a file that grows again
/// has zeros there. One nobody has leaves the set.
pub fn test_filemap_a_cut_page_reads_zero_and_stays_counted() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    filemap::drain_pending();
    let outcome = cut_probe();
    filemap::drain_pending();
    drop_file(b"cut");
    match outcome {
        Ok(()) => TestResult::Pass,
        Err(why) => slopos_testing::fail!("{}", why),
    }
}

#[inline(never)]
fn cut_probe() -> Result<(), &'static str> {
    let inode = seed_file(b"cut", 3 * PAGE, 9)?;
    let map = filemap::reserve_range(test_fs(), inode, 0, 3, false, AccountId::NONE)
        .map_err(|_| "reserve_range refused")?;
    let outcome = (|| {
        for page in 0..3 {
            let faulted = filemap::fault_page_in_set(map, page, false);
            filemap::release(map, 1);
            faulted.map_err(|_| "a fault failed")?;
        }
        let held = |page| {
            let mut frame = [const { None }; 1];
            filemap::resident_in_set(map, page, &mut frame);
            let [frame] = frame;
            frame
        };
        let before = filemap::clean_page_count();
        let mapped: UFrame = held(1).ok_or("a faulted page is not in its set")?;
        filemap::resize(test_fs(), inode, 100).map_err(|_| "the shrink failed")?;
        if filemap::clean_page_count() + 1 != before {
            return Err("the shrink kept or lost the wrong pages");
        }
        filemap::resize(test_fs(), inode, 3 * PAGE as u64).map_err(|_| "the growth failed")?;
        let mut bytes = [1u8; 64];
        let read = mapped.read_bytes(0, &mut bytes).is_ok();
        if !read || bytes != [0; 64] {
            return Err("a cut page kept its bytes");
        }
        if held(1).is_none() || held(2).is_some() {
            return Err("the set holds the wrong pages after the cut");
        }
        let first = held(0).ok_or("the page the cut kept is gone")?;
        let read = first.read_bytes(100, &mut bytes).is_ok();
        if !read || bytes != [0; 64] {
            return Err("the last page kept bytes past the end");
        }
        Ok(())
    })();
    filemap::release(map, 3);
    outcome
}

slopos_testing::stest!(
    name = test_filemap_a_cut_page_reads_zero_and_stays_counted,
    suite = fs
);

/// A file as large as asked whose every page names itself, read from nowhere.
struct NumberedFs;

static NUMBERED_FS: NumberedFs = NumberedFs;

/// Four times what [`LENT_CEILING`] lets stay.
const NUMBERED_PAGES: usize = 4 * LENT_CEILING;
const LENT_CEILING: usize = 96;

impl FileSystem for NumberedFs {
    fn name(&self) -> &'static str {
        "numbered"
    }

    fn root_inode(&self) -> InodeId {
        2
    }

    fn lookup(&self, _: InodeId, _: &[u8]) -> VfsResult<InodeId> {
        Err(VfsError::NotFound)
    }

    fn stat(&self, inode: InodeId) -> VfsResult<FileStat> {
        Ok(FileStat::new_file(inode, (NUMBERED_PAGES * PAGE) as u64))
    }

    fn read(&self, _: InodeId, _: u64, _: &mut [u8]) -> VfsResult<usize> {
        Err(VfsError::NotSupported)
    }

    fn read_pages(&self, _: InodeId, offset: u64, pages: &mut [&mut [u8]]) -> VfsResult<usize> {
        for (page, out) in (offset / PAGE as u64..).zip(pages.iter_mut()) {
            for word in out.chunks_exact_mut(8) {
                word.copy_from_slice(&(page + 1).to_le_bytes());
            }
        }
        Ok(pages.len() * PAGE)
    }

    fn write(&self, _: InodeId, _: u64, _: &[u8]) -> VfsResult<usize> {
        Err(VfsError::ReadOnly)
    }

    fn create_owned(
        &self,
        _: InodeId,
        _: &[u8],
        _: FileType,
        _: crate::vfs::Owner,
        _: u16,
    ) -> VfsResult<InodeId> {
        Err(VfsError::ReadOnly)
    }

    fn unlink(&self, _: InodeId, _: &[u8]) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    fn readdir(
        &self,
        _: InodeId,
        _: usize,
        _: &mut dyn FnMut(&[u8], InodeId, FileType) -> bool,
    ) -> VfsResult<usize> {
        Ok(0)
    }
}

/// A process reads a mapped file four times what file pages may fill. Every
/// page holds its own bytes, and room is made by taking pages back, not by
/// going over.
pub fn test_filemap_a_mapping_may_be_larger_than_its_share() -> TestResult {
    // The kernel phase runs before boot publishes either.
    slopos_mm::filemap_hook::filemap_register_ops(filemap::filemap_ops());
    filemap::reclaim::start();
    filemap::drain_pending();
    filemap::drop_idle_sets();
    let kept = filemap::clean_page_count();
    let freed = filemap::reclaim::freed_pages();
    let previous = filemap::set_page_ceiling_for_test(kept + LENT_CEILING as u32);
    let outcome = read_numbered_file();
    let over = filemap::clean_page_count().saturating_sub(kept + LENT_CEILING as u32);
    filemap::set_page_ceiling_for_test(previous);
    filemap::drain_pending();
    filemap::forget_inode(&NUMBERED_FS, NUMBERED_INODE);
    let freed = filemap::reclaim::freed_pages() - freed;
    if let Err(why) = outcome {
        return slopos_testing::fail!("{}", why);
    }
    if over != 0 || freed < (NUMBERED_PAGES - LENT_CEILING) as u64 {
        return slopos_testing::fail!("{} pages over the share, {} taken back", over, freed);
    }
    TestResult::Pass
}

const NUMBERED_INODE: InodeId = 7;

/// This phase has no task to put to sleep, so a fault here goes over a full share
/// instead of waiting. Wait for it.
fn wait_for_room() -> Result<(), &'static str> {
    let clock = slopos_kernel_services::clock::uptime_ms;
    let until = clock() + 5_000;
    while filemap::clean_page_count() >= filemap::page_ceiling() {
        if clock() > until {
            return Err("no page was taken back in five seconds");
        }
        core::hint::spin_loop();
    }
    Ok(())
}

#[inline(never)]
fn read_numbered_file() -> Result<(), &'static str> {
    use slopos_abi::syscall::{MAP_PRIVATE, PROT_READ};
    use slopos_mm::page_fault::{FileIo, populate_user_range_for_read};
    use slopos_mm::process_vm;

    let vm = process_vm::create_process_vm_ref().ok_or("no address space")?;
    let process = slopos_ostd::process::ProcessId::resolve(vm.process_id).ok_or("no process")?;
    let packed = process_vm::pack_process_vm_handle(vm.handle);
    let len = (NUMBERED_PAGES * PAGE) as u64;
    let outcome = (|| {
        let map = filemap::reserve_range(
            &NUMBERED_FS,
            NUMBERED_INODE,
            0,
            NUMBERED_PAGES as u32,
            false,
            process.account(),
        )
        .map_err(|_| "reserve_range refused")?;
        let base =
            process_vm::process_vm_mmap_file(process, 0, len, PROT_READ, MAP_PRIVATE, map, 0, true);
        filemap::release(map, NUMBERED_PAGES as u32);
        if base == 0 {
            return Err("the mapping was refused");
        }
        for page in 0..NUMBERED_PAGES as u64 {
            wait_for_room()?;
            let va = base + page * PAGE as u64;
            if !populate_user_range_for_read(packed, va, PAGE as u64, 1, FileIo::Read) {
                return Err("a fault on the mapping failed");
            }
            let pa = slopos_abi::addr::PhysAddr::new(process_vm::process_vm_user_va_to_paddr(
                process, va,
            ));
            // Taken back already is no failure; holding another page's bytes is.
            let mut word = [0u8; 8];
            if !pa.is_null()
                && slopos_mm::hhdm::PhysAddrHhdm::try_to_virt(pa)
                    .is_some_and(|va| slopos_ostd::mm::hhdm_bytes::read_bytes(va, 0, &mut word))
                && u64::from_le_bytes(word) != page + 1
            {
                return Err("a page held another page's bytes");
            }
        }
        Ok(())
    })();
    process_vm::destroy_process_vm(process);
    outcome
}

slopos_testing::stest!(
    name = test_filemap_a_mapping_may_be_larger_than_its_share,
    suite = fs
);

/// Frames the dirtying pass left holding [`STALE_BYTE`]: the pool the fill
/// should draw its unscrubbed frames from.
const DIRTIED_FRAMES: usize = 32;
const STALE_BYTE: u8 = 0xA5;

/// Attempts at getting the fill onto a dirtied frame: a free may land in the
/// TLB quarantine rather than the per-CPU cache, or the task migrate between
/// the free and the fault.
const DIRTY_ATTEMPTS: usize = 16;

/// A fill reads into frames the allocator did not scrub, so everything its
/// read did not write must be zero before the page is mapped: the tail past
/// EOF in the last page, and whole pages a short read never reached. The
/// frames are dirtied and freed first, so the fill takes one that held another
/// owner's bytes.
pub fn test_filemap_fill_zeroes_what_the_read_did_not_write() -> TestResult {
    if !ensure_mount() {
        return slopos_testing::fail!("could not build the fixture image");
    }
    const LEN: usize = PAGE + 100;
    let inode = match seed_file(b"dirtyfill", LEN, 71) {
        Ok(i) => i,
        Err(why) => return slopos_testing::fail!("could not seed the fixture file: {}", why),
    };
    let verdict = dirty_fill_body(inode, LEN);
    filemap::forget_inode(&SHORT_FS, inode);
    drop_file(b"dirtyfill");
    verdict
}

#[inline(never)]
fn dirty_fill_body(inode: InodeId, len: usize) -> TestResult {
    let Some(expected) = pattern(len, 71) else {
        return slopos_testing::fail!("pattern alloc failed");
    };
    let mut seen = match KVec::<u8>::zeroed(SHORT_FS_PAGES * PAGE) {
        Ok(v) => v,
        Err(_) => return slopos_testing::fail!("staging alloc failed"),
    };
    for _ in 0..DIRTY_ATTEMPTS {
        match dirty_fill_attempt(inode, expected.as_slice(), seen.as_mut_slice()) {
            Ok(true) => return TestResult::Pass,
            Ok(false) => {}
            Err(failed) => return failed,
        }
    }
    slopos_testing::fail!(
        "no fill in {} attempts reused a dirtied frame, so none was checked",
        DIRTY_ATTEMPTS
    )
}

/// One fill after a dirtying pass. `Ok(false)`: the pages were right, but none
/// of the zeroed ones sat on a dirtied frame, so nothing was proved.
#[inline(never)]
fn dirty_fill_attempt(
    inode: InodeId,
    expected: &[u8],
    seen: &mut [u8],
) -> Result<bool, TestResult> {
    let len = expected.len();
    let mut dirtied = [slopos_abi::addr::PhysAddr::NULL; DIRTIED_FRAMES];
    if !dirty_and_free(&mut dirtied) {
        return Err(slopos_testing::fail!("could not dirty frames to reuse"));
    }
    let map = filemap::reserve_range(
        &SHORT_FS,
        inode,
        0,
        SHORT_FS_PAGES as u32,
        false,
        AccountId::NONE,
    )
    .map_err(|e| slopos_testing::fail!("reserve_range refused: {:?}", e))?;
    let faulted = filemap::fault_page_in_set(map, 0, false);
    let mut held: [Option<UFrame>; SHORT_FS_PAGES] = [const { None }; SHORT_FS_PAGES];
    filemap::resident_in_set(map, 0, &mut held);
    let served = filemap::read_through(&SHORT_FS, inode, 0, seen);
    filemap::release(map, SHORT_FS_PAGES as u32 + u32::from(faulted.is_ok()));
    filemap::drain_pending();
    filemap::forget_inode(&SHORT_FS, inode);

    if let Err(e) = faulted {
        return Err(slopos_testing::fail!("faulting page 0 failed: {:?}", e));
    }
    if held.iter().any(Option::is_none) {
        return Err(slopos_testing::fail!(
            "the fault did not read the promised pages ahead"
        ));
    }
    if served != Some(SHORT_FS_PAGES * PAGE) {
        return Err(slopos_testing::fail!("the set served {:?} bytes", served));
    }
    if &seen[..len] != expected {
        return Err(slopos_testing::fail!(
            "the filled pages do not hold the file's bytes"
        ));
    }
    if let Some(at) = seen[len..].iter().position(|b| *b != 0) {
        return Err(slopos_testing::fail!(
            "byte {} past what the read wrote is {:#x}, not zero",
            len + at,
            seen[len + at]
        ));
    }
    // Only a stale frame under the zeroed pages makes the checks above mean
    // anything.
    Ok(held[1..]
        .iter()
        .flatten()
        .any(|frame| dirtied.contains(&frame.paddr())))
}

/// Take frames, fill them with [`STALE_BYTE`], and free them, most recent
/// last, so the next allocations on this CPU hand them back.
#[inline(never)]
fn dirty_and_free(out: &mut [slopos_abi::addr::PhysAddr]) -> bool {
    use slopos_mm::hhdm::PhysAddrHhdm;
    let mut ok = true;
    for slot in out.iter_mut() {
        let pa = slopos_mm::page_alloc::alloc_kernel_page();
        if pa.is_null() {
            ok = false;
            break;
        }
        *slot = pa;
        match pa.try_to_virt() {
            Some(virt) => {
                slopos_ostd::mm::hhdm_bytes::fill_bytes(virt, 0, PAGE, STALE_BYTE);
            }
            None => ok = false,
        }
    }
    // Past the TLB quarantine's window, so the frees land on this CPU's page
    // cache, which hands the most recent back first, rather than parking
    // until an epoch nobody here waits for.
    for _ in 0..2 {
        let _ = slopos_mm::mmu::quiesce::force_close_epoch_for_test();
    }
    for pa in out.iter().rev().filter(|pa| !pa.is_null()) {
        slopos_mm::page_alloc::free_page_frame(*pa);
    }
    ok
}

slopos_testing::stest!(
    name = test_filemap_fill_zeroes_what_the_read_did_not_write,
    suite = fs
);
