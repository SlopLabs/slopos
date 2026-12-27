//! The filesystem's per-inode page set, as `mm` sees it.
//!
//! A shared file mapping's pages are owned by `slopos_fs`, and `fs` depends on
//! `mm`, so the dependency is inverted through a `&'static dyn` registered
//! from boot — the shape `fileio_register_tty_ops` already uses.
//!
//! Both operations are counted in *pages*, not mappings: a partial `munmap`
//! splits a VMA and hands back only the carved range, so a per-VMA count could
//! not be decremented correctly.

use slopos_ostd::lock_class;
use slopos_ostd::mm::uframe::UFrame;
use slopos_ostd::process::AccountId;
use slopos_ostd::sync::{LOCK_LEVEL_RESOURCE, SpinLock};

use crate::vma_region::FileMapRef;

/// Why a file-backed page could not be handed to a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilePageError {
    /// The faulting task was killed while it waited.
    Interrupted,
    /// The allocator had no frame: reclaim and the OOM killer can find one.
    NoMemory,
    /// File pages fill their share of memory, and some of them can go:
    /// [`FileMapOps::make_room`].
    Full,
    /// Nothing that comes free would change it: past the end, a failed read, a
    /// share that is full.
    Refused(slopos_abi::Errno),
}

/// What a wait for memory is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Room {
    /// File pages below their share.
    FilePages,
    /// Frames in the allocator.
    Frames,
}

/// How a wait for memory ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Made {
    /// There is some, or was: try again.
    Room,
    /// Not yet, but pages are on their way.
    Waiting,
    /// No page can go.
    Nothing,
    /// The waiting task was killed.
    Killed,
}

/// How a fault wants its page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HowFaulted {
    /// Read the aligned window around the page rather than the pages after it,
    /// for a mapping whose faults come in no order, as text's do.
    pub read_around: bool,
    /// Take the page though file pages fill their share.
    pub over_share: bool,
}

/// A file's page handed to a fault.
#[derive(Debug)]
pub struct FaultedPage {
    pub frame: UFrame,
    /// It was read in, and had gone and come back before: work done twice for
    /// want of memory.
    pub went_round: bool,
}

/// Implemented by the filesystem's page-set registry.
///
/// `retain` and `release` may not block, allocate, or reach a filesystem: both
/// are called under the per-process spinning lock, and the release side also
/// runs from a `Drop` on the task-exit path. What they queue is completed by
/// [`drain`](Self::drain), which *may* block.
pub trait FileMapOps: Sync {
    /// Add `pages` mapping references. `writable` arms the registry's
    /// writeback: a read-only mapping must not cause an unmodified file to be
    /// rewritten. `false` if the handle is stale, so the pages are not pinned.
    ///
    /// `holder` is the principal taking the references, which the registry
    /// charges the set to rather than leaving it charged to an exited owner.
    fn retain(&self, map: FileMapRef, pages: u32, writable: bool, holder: AccountId) -> bool;

    /// Drop `pages` mapping references.
    fn release(&self, map: FileMapRef, pages: u32);

    /// Complete whatever the releases queued. Blocks; the caller must hold no
    /// lock and must be in a context that may sleep.
    fn drain(&self);

    /// Populate one page of the set — `page_index` absolute within the file —
    /// and answer its frame, held, with one extra page reference taken on the
    /// set, which the caller balances with [`release`](Self::release).
    ///
    /// Blocks, so the caller must have dropped the per-process lock.
    fn fault_page(
        &self,
        map: FileMapRef,
        page_index: u64,
        how: HowFaulted,
    ) -> Result<FaultedPage, FilePageError>;

    /// Have pages nobody uses taken back, and wait up to `wait_ms` for it.
    /// Blocks, with no lock held.
    fn make_room(&self, room: Room, wait_ms: u64) -> Made;

    /// The frames the set holds for `out.len()` pages from `first_page`, each
    /// held by the answer, `None` where the set has none. Reads nothing.
    fn resident(&self, map: FileMapRef, first_page: u64, out: &mut [Option<UFrame>]);
}

static FILEMAP_OPS: SpinLock<Option<&'static dyn FileMapOps>> =
    SpinLock::new(None, lock_class!("FILEMAP_OPS", LOCK_LEVEL_RESOURCE));

/// Publish the filesystem's page-set registry. Called once, from boot.
pub fn filemap_register_ops(ops: &'static dyn FileMapOps) {
    *FILEMAP_OPS.lock() = Some(ops);
}

/// Swap the registry, answering the previous one, so a test can observe the
/// retain/release calls and then put the real one back.
#[cfg(feature = "test-hooks")]
pub fn filemap_swap_ops(ops: Option<&'static dyn FileMapOps>) -> Option<&'static dyn FileMapOps> {
    let mut guard = FILEMAP_OPS.lock();
    core::mem::replace(&mut *guard, ops)
}

fn ops() -> Option<&'static dyn FileMapOps> {
    *FILEMAP_OPS.lock()
}

/// `false` if no registry is published or the handle is stale.
pub fn filemap_retain(map: FileMapRef, pages: u32, writable: bool, holder: AccountId) -> bool {
    ops().is_some_and(|o| o.retain(map, pages, writable, holder))
}

pub fn filemap_release(map: FileMapRef, pages: u32) {
    if let Some(o) = ops() {
        o.release(map, pages);
    }
}

/// Complete what the releases queued. Blocks, so the caller must be in syscall
/// context with the per-process lock dropped.
pub fn filemap_drain() {
    if let Some(o) = ops() {
        o.drain();
    }
}

/// [`FileMapOps::resident`]; leaves `out` as it is when no registry is
/// published.
pub fn filemap_resident(map: FileMapRef, first_page: u64, out: &mut [Option<UFrame>]) {
    if let Some(o) = ops() {
        o.resident(map, first_page, out);
    }
}

/// Populate one page of a mapped file. Blocks, so the caller must have dropped
/// the per-process lock. `ENODEV` when no registry is published.
pub fn filemap_fault_page(
    map: FileMapRef,
    page_index: u64,
    how: HowFaulted,
) -> Result<FaultedPage, FilePageError> {
    match ops() {
        Some(o) => o.fault_page(map, page_index, how),
        None => Err(FilePageError::Refused(slopos_abi::Errno::ENODEV)),
    }
}

/// [`FileMapOps::make_room`]; `Nothing` when no registry is published.
pub fn filemap_make_room(room: Room, wait_ms: u64) -> Made {
    ops().map_or(Made::Nothing, |o| o.make_room(room, wait_ms))
}
