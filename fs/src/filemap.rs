//! Per-inode page sets for file-backed `mmap`.
//!
//! **A per-inode page set is the authority for the pages it holds populated
//! while a shared mapping is live.** Nothing here maps an ext4 `BlockCache`
//! frame, so the block cache stays the single device-facing cache, at the cost
//! of one 4 KiB copy per mapped page: a fault reads through
//! [`FileSystem::read_pages`] straight into the frames it publishes. `read(2)`
//! is served from the set for the pages it holds ([`read_through`]), `write(2)`
//! goes to the filesystem and to those pages both ([`write_file`]), so only a
//! mapping's stores are ever in a set alone, and their writeback goes out
//! through [`FileSystem::write`].
//!
//! A mapping reserves an *extent* ([`reserve_range`]) and populates nothing;
//! frames arrive from [`fault_page_in_set`], which runs on the faulting task's
//! kernel stack and may block on the filesystem. A slot holding
//! no frame is a page nobody has faulted yet, or one taken back, for which the
//! filesystem is still the authority. Mapping a file therefore costs frames
//! only for the pages a process touches — and, for a set no mapping can
//! write, the [`READAHEAD_PAGES`] after each one it reads, or the aligned
//! window around it for an executable mapping, in the same request.
//! The fault maps whatever of its aligned window the set already holds
//! ([`resident_in_set`]), and a `MAP_PRIVATE` mapping maps the set's frame
//! copy-on-write rather than copying it, so the only private pages are the
//! ones a process stored to.
//!
//! A set whose last mapping goes is *parked* rather than freed: a program
//! started again maps the same shared objects, and reading them back is most
//! of what starting it costs. A parked set is charged to nobody and gives its
//! frames back oldest first when the page ceiling or the reclaimer asks
//! ([`evict_idle`]).
//!
//! EOF is discovered per page, at fault time: a page starting at or past the
//! end is refused with [`FileMapError::PastEof`], and one straddling it is read
//! short and zero-filled, so a file whose size is not page-aligned maps.
//!
//! Writeback writes every *populated* page of a set a shared mapping reached: a
//! user store sets the PTE dirty bit and nothing here harvests it. A set that
//! only served `MAP_PRIVATE` copies holds what the filesystem holds, so its
//! writeback is skipped.
//!
//! ext4 inode numbers carry no generation, so a set is unkeyed before its
//! number can be given again ([`forget_inode`]). A mapped set holds its inode
//! through [`crate::vfs::orphan`], as a descriptor does, so removing the last
//! name of a mapped file frees nothing: its pages can still be read and its
//! stores written. The hold goes once the last mapping has gone and its
//! writeback is out.
//!
//! A truncate that shrinks a mapped file clears the set's pages past the new end
//! ([`resize`]). A mapping keeps those it has, and reads zeros in them; a fault
//! on one it lacks is refused.
//!
//! Lock order: a [`FILEMAP_IO`] stripe (sleeping, held across the filesystem
//! calls for one inode; never two at once), then either [`FILEMAP`] (spinning;
//! a bounded scan, one index rebuild or one page copy) or the mount's
//! `EXT4_POOL_<n>` lock, neither under the other. Exactly one page is populated per
//! [`FILEMAP`] acquisition and the read that fills it runs with [`FILEMAP`]
//! dropped. [`release`] is reached from process teardown under a preempt
//! guard, so it queues and [`drain_pending`] completes the work.
//!
//! The inode cap bounds the registry. Pages have two ceilings, both derived from
//! usable physical memory. Those of a set nobody writes are only lent: charged
//! to nobody, and at the ceiling [`reclaim`] takes back the ones nobody uses.
//! Those of a set a shared mapping may have stored to are nowhere else. They
//! stay, charged to whoever maps the set for writing, whose share of the second
//! ceiling stops one process cornering it.

pub mod reclaim;

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use slopos_abi::Errno;
use slopos_abi::addr::PhysAddr;
use slopos_abi::quota::PinnedBytesAxis;
use slopos_mm::filemap_hook::{FaultedPage, FileMapOps, FilePageError, HowFaulted, Made, Room};
use slopos_mm::hhdm::PhysAddrHhdm;
use slopos_mm::page_alloc::{alloc_kernel_page_unscrubbed, get_page_allocator_stats};
use slopos_mm::vma_region::FileMapRef;
use slopos_ostd::mm::frame::reference_count_at;
use slopos_ostd::mm::frame::{claim_owned_anon_page, release_owned_anon_page};
use slopos_ostd::mm::uframe::UFrame;
use slopos_ostd::process::AccountId;
use slopos_ostd::process::quota::{ChargeSlot, try_charge};
use slopos_ostd::sync::{LOCK_LEVEL_RESOURCE, Mutex, SpinLock, WaitAbort, WaitQueue};
use slopos_ostd::{KVec, klog_info, lock_class};
use slopos_reclaim_core::page::{Return, Slot, Stamp};

use crate::vfs::orphan::{self, OpenRefError};
use crate::vfs::traits::same_filesystem;
use crate::vfs::{FileSystem, InodeId, VfsError, VfsResult};

const PAGE_SIZE: u64 = 4096;
const PAGE_SIZE_USIZE: usize = 4096;

/// Inodes that may hold a page set at once. `rustc` maps every codegen unit's
/// object to archive a crate, 256 of them for an incremental one, and a `-j4`
/// build can be archiving four crates while the rest map rlibs.
pub(crate) const MAX_MAPPED_INODES: usize = 4096;

/// The registry is `MAX_MAPPED_INODES` of these, so each byte of one is 4 KiB
/// of BSS.
const _: () = assert!(core::mem::size_of::<PageSet>() <= 104);

/// Populated pages across every set, kept beside the sets so a fault's
/// admission check is one load rather than a walk of the registry.
static POPULATED_PAGES: AtomicU32 = AtomicU32::new(0);

/// The part of [`POPULATED_PAGES`] in sets that give none back: what a mapping
/// stored is nowhere else, and a forgotten set can read nothing again.
static KEPT_PAGES: AtomicU32 = AtomicU32::new(0);

/// Pages evicted since boot: the clock an evicted page is stamped with.
static EVICTIONS: AtomicU64 = AtomicU64::new(0);

/// The fraction of usable physical memory file pages may fill, those that can
/// be taken back and those that cannot each.
const MAPPED_PAGE_SHARE: u32 = 4;

/// The fraction of the registry's ceiling one principal may hold: a linker
/// maps every rlib of the kernel and its own output at once.
const PRINCIPAL_PAGE_SHARE: u32 = 2;

/// Floor for a machine whose usable memory is not known yet: 4 MiB.
const MIN_MAPPED_PAGES: u32 = 1024;

/// Pages one set's index may describe. The index is a single `KVec<Slot>`
/// against a 1 MiB `MAX_ALLOC_SIZE`, so this holds the allocation at 512 KiB
/// and still describes 256 MiB of file.
const MAX_SET_PAGES: u32 = 65536;

/// Slots one principal may hold. Kernel work (`AccountId::NONE`) is outside
/// the share, as it is outside ext4's block reserve: it is not a principal.
pub(crate) const MAX_INODES_PER_ACCOUNT: usize = MAX_MAPPED_INODES / 4;

/// Derived once from the page allocator, then cached. Zero is "not derived
/// yet": an unseeded allocator gets the floor and is asked again next time.
static PAGE_CEILING: AtomicU32 = AtomicU32::new(0);

/// Populated pages the whole registry may hold at once.
fn max_mapped_pages() -> u32 {
    let cached = PAGE_CEILING.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let stats = get_page_allocator_stats();
    // The seeded frames, not the highest index: reserved holes and the kernel
    // image never enter the buddy, and this sum survives allocation.
    let usable = stats.free.saturating_add(stats.allocated);
    if usable == 0 {
        return MIN_MAPPED_PAGES;
    }
    let derived = derive_page_ceiling(usable);
    PAGE_CEILING.store(derived, Ordering::Relaxed);
    derived
}

pub(crate) fn derive_page_ceiling(usable_frames: u32) -> u32 {
    (usable_frames / MAPPED_PAGE_SHARE).max(MIN_MAPPED_PAGES)
}

/// Populated pages one principal may hold.
fn max_pages_per_account() -> u32 {
    max_mapped_pages() / PRINCIPAL_PAGE_SHARE
}

/// Make the per-principal share the `PinnedBytes` default of every account
/// row, so the ledger and the walk bound one number; the `abi` default was
/// sized for an appliance, and a compiler's shared objects exceed it.
pub fn install_pinned_default() -> u32 {
    let pages = max_pages_per_account().max(slopos_abi::quota::default_process_limit(
        slopos_abi::quota::ResourceKind::PinnedBytes,
    ));
    slopos_ostd::process::quota::set_derived_process_limit(
        slopos_abi::quota::ResourceKind::PinnedBytes,
        pages,
    );
    pages
}

/// The ceiling in force, for each kind of page.
pub fn page_ceiling() -> u32 {
    max_mapped_pages()
}

/// Override the derived ceiling, so a test can reach a refusal without pinning
/// a quarter of the machine.
#[cfg(feature = "tests")]
pub(crate) fn set_page_ceiling_for_test(pages: u32) -> u32 {
    PAGE_CEILING.swap(pages, Ordering::Relaxed)
}

/// Pages in sets that give them back.
fn clean_pages() -> u32 {
    POPULATED_PAGES
        .load(Ordering::Relaxed)
        .saturating_sub(KEPT_PAGES.load(Ordering::Relaxed))
}

fn frame_of(slot: Slot) -> Option<PhysAddr> {
    slot.frame().map(PhysAddr::new)
}

/// Why a page set could not be handed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMapError {
    /// Every page-set slot is in use.
    TooManyInodes,
    /// The registry's page ceiling, for pages nobody can take back.
    TooManyPages,
    /// The registry's page ceiling, for pages [`reclaim`] can.
    Full,
    NoMemory,
    /// The request covers no page.
    EmptyRange,
    /// The page starts at or past the end of the file.
    PastEof,
    /// The handle names a recycled slot, or a set whose inode was unlinked.
    Stale,
    /// The inode refuses to be written: a writable page set on it would
    /// publish bytes the filesystem will never accept.
    WriteRefused,
    Io,
    Interrupted,
}

impl FileMapError {
    pub fn to_errno(self) -> Errno {
        match self {
            Self::TooManyInodes | Self::TooManyPages | Self::Full | Self::NoMemory => Errno::ENOMEM,
            Self::EmptyRange | Self::PastEof | Self::Stale => Errno::EINVAL,
            Self::WriteRefused => Errno::EACCES,
            Self::Io => Errno::EIO,
            Self::Interrupted => Errno::EINTR,
        }
    }
}

impl From<FileMapError> for VfsError {
    fn from(e: FileMapError) -> Self {
        match e {
            FileMapError::Interrupted => VfsError::Interrupted,
            FileMapError::WriteRefused => VfsError::PermissionDenied,
            FileMapError::NoMemory => VfsError::NoMemory,
            _ => VfsError::IoError,
        }
    }
}

impl From<VfsError> for FileMapError {
    fn from(e: VfsError) -> Self {
        match e {
            VfsError::Interrupted => FileMapError::Interrupted,
            VfsError::NoMemory => FileMapError::NoMemory,
            _ => FileMapError::Io,
        }
    }
}

/// One inode's pages. A free slot has `fs == None`.
struct PageSet {
    fs: Option<&'static dyn FileSystem>,
    inode: InodeId,
    /// File-relative index of `pages[0]`.
    first_page: u64,
    /// The reserved extent, one entry per page: its frame and age, what it left
    /// behind when it was evicted, or nothing yet.
    pages: KVec<Slot>,
    /// Entries of `pages` with a frame — what the charge and both ceilings
    /// count. Not the reference count: a reserved page costs a reference, no
    /// frame.
    populated: u32,
    /// Mapping references, counted in pages, plus the one unit an in-flight
    /// fault holds until its caller has installed the PTE or given up.
    refs: u32,
    generation: u32,
    /// A writable shared mapping reached this set, so its pages may differ
    /// from the filesystem's.
    dirtyable: bool,
    /// The set holds its inode in [`crate::vfs::orphan`]: from the first
    /// mapping's reservation to the end of the last one's writeback.
    held: bool,
    /// The last reference went; writeback and the frame frees are owed.
    pending_release: bool,
    /// `msync(MS_ASYNC)`: writeback is owed, the set stays.
    pending_flush: bool,
    /// The inode's last name is going away: the set stops being findable by
    /// `(filesystem, inode)` and stops being written back, while every live
    /// mapping keeps reading the pages it already has.
    forgotten: bool,
    /// The principal the frames are charged to. One charge per slot, so a
    /// second principal takes the whole set rather than a share of it.
    owner: AccountId,
    /// The frames' charge: `populated` for a `dirtyable` set, nothing for any
    /// other, whose pages are only lent.
    charge: ChargeSlot<PinnedBytesAxis>,
    /// Non-zero once nothing maps the set any more and its pages are clean:
    /// they are then a cache of the file, charged to nobody, served to
    /// `read(2)` and to the next mapping of the inode, and the first thing
    /// dropped when a slot, the page ceiling or the machine runs short. The
    /// value orders idle sets: the lowest went idle first and goes first.
    idle_since: u32,
}

impl PageSet {
    /// Deliberately `false` once forgotten: the inode number may already have
    /// been reallocated to a different file.
    fn holds(&self, fs: &'static dyn FileSystem, inode: InodeId) -> bool {
        match self.fs {
            Some(mine) => !self.forgotten && self.inode == inode && same_filesystem(mine, fs),
            None => false,
        }
    }

    /// Index of `page` in the extent, whether or not it is populated.
    fn index_of(&self, page: u64) -> Option<usize> {
        if page < self.first_page {
            return None;
        }
        let idx = usize::try_from(page - self.first_page).ok()?;
        (idx < self.pages.len()).then_some(idx)
    }

    fn frame_at(&self, page: u64) -> Option<PhysAddr> {
        frame_of(*self.pages.get(self.index_of(page)?)?)
    }

    /// Whether the set's pages stay until it goes.
    fn keeps_pages(&self) -> bool {
        self.dirtyable || self.forgotten
    }

    /// Change what decides [`Self::keeps_pages`], with the pages moved from one
    /// count to the other.
    fn change_kind(&mut self, change: impl FnOnce(&mut Self)) {
        let before = self.keeps_pages();
        change(self);
        match (before, self.keeps_pages()) {
            (false, true) => KEPT_PAGES.fetch_add(self.populated, Ordering::Relaxed),
            (true, false) => KEPT_PAGES.fetch_sub(self.populated, Ordering::Relaxed),
            _ => 0,
        };
    }

    fn count_in(&mut self, pages: u32) {
        self.populated += pages;
        POPULATED_PAGES.fetch_add(pages, Ordering::Relaxed);
        if self.keeps_pages() {
            KEPT_PAGES.fetch_add(pages, Ordering::Relaxed);
        }
        if self.is_idle() {
            IDLE_PAGES.fetch_add(pages, Ordering::Relaxed);
        }
    }

    fn count_out(&mut self, pages: u32) {
        self.populated -= pages;
        POPULATED_PAGES.fetch_sub(pages, Ordering::Relaxed);
        if self.keeps_pages() {
            KEPT_PAGES.fetch_sub(pages, Ordering::Relaxed);
        }
        if self.is_idle() {
            IDLE_PAGES.fetch_sub(pages, Ordering::Relaxed);
        }
    }

    fn is_idle(&self) -> bool {
        self.idle_since != 0
    }

    fn extent_end(&self) -> u64 {
        self.first_page + self.pages.len() as u64
    }
}

/// Open-addressed index from `(filesystem, inode)` to the slot keyed by it,
/// so the lookup every `read(2)`, `write(2)` and fault makes is a probe rather
/// than a walk of [`MAX_MAPPED_INODES`] sets under [`FILEMAP`]. It holds
/// exactly the sets [`PageSet::holds`] can answer for — keyed and not
/// forgotten — and is read and written only under [`FILEMAP`]; the atomics are
/// what a `static` needs, not a second synchronisation.
mod index {
    use core::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};

    use super::MAX_MAPPED_INODES;
    use crate::vfs::{FileSystem, InodeId};

    const BITS: u32 = 13;
    const LEN: usize = 1 << BITS;
    const _: () = assert!(LEN >= 2 * MAX_MAPPED_INODES && MAX_MAPPED_INODES < u16::MAX as usize);

    static FS: [AtomicUsize; LEN] = [const { AtomicUsize::new(0) }; LEN];
    static INODE: [AtomicU64; LEN] = [const { AtomicU64::new(0) }; LEN];
    /// Slot plus one; zero is an empty bucket.
    static SLOT: [AtomicU16; LEN] = [const { AtomicU16::new(0) }; LEN];

    /// The identity `same_filesystem` compares: the instance's address.
    fn fs_key(fs: &'static dyn FileSystem) -> usize {
        fs as *const dyn FileSystem as *const () as usize
    }

    fn home(fs: usize, inode: InodeId) -> usize {
        let mixed = (inode ^ (fs as u64).rotate_left(29)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (mixed >> (64 - BITS)) as usize
    }

    fn next(i: usize) -> usize {
        (i + 1) & (LEN - 1)
    }

    /// The bucket holding `(fs, inode)`, if any.
    fn bucket(fs: usize, inode: InodeId) -> Option<usize> {
        let mut i = home(fs, inode);
        loop {
            if SLOT[i].load(Ordering::Relaxed) == 0 {
                return None;
            }
            if FS[i].load(Ordering::Relaxed) == fs && INODE[i].load(Ordering::Relaxed) == inode {
                return Some(i);
            }
            i = next(i);
        }
    }

    pub(super) fn find(fs: &'static dyn FileSystem, inode: InodeId) -> Option<usize> {
        let i = bucket(fs_key(fs), inode)?;
        Some(SLOT[i].load(Ordering::Relaxed) as usize - 1)
    }

    pub(super) fn insert(fs: &'static dyn FileSystem, inode: InodeId, slot: usize) {
        let key = fs_key(fs);
        let mut i = home(key, inode);
        while SLOT[i].load(Ordering::Relaxed) != 0 {
            i = next(i);
        }
        FS[i].store(key, Ordering::Relaxed);
        INODE[i].store(inode, Ordering::Relaxed);
        SLOT[i].store(slot as u16 + 1, Ordering::Relaxed);
    }

    /// Linear probing's backward-shift delete: every later entry of the
    /// cluster whose home the hole now separates it from moves into the hole,
    /// so a probe never stops short of an entry it should find.
    pub(super) fn remove(fs: &'static dyn FileSystem, inode: InodeId) {
        let Some(mut hole) = bucket(fs_key(fs), inode) else {
            return;
        };
        let mut j = hole;
        loop {
            j = next(j);
            let slot = SLOT[j].load(Ordering::Relaxed);
            if slot == 0 {
                break;
            }
            let (key, ino) = (
                FS[j].load(Ordering::Relaxed),
                INODE[j].load(Ordering::Relaxed),
            );
            let k = home(key, ino);
            // `k` cyclically in `(hole, j]` means the entry is still reachable
            // from its home without crossing the hole.
            let reachable = if hole < j {
                hole < k && k <= j
            } else {
                hole < k || k <= j
            };
            if !reachable {
                FS[hole].store(key, Ordering::Relaxed);
                INODE[hole].store(ino, Ordering::Relaxed);
                SLOT[hole].store(slot, Ordering::Relaxed);
                hole = j;
            }
        }
        SLOT[hole].store(0, Ordering::Relaxed);
    }
}

impl PageSet {
    /// Take the set out of the index before its key or its `forgotten` flag
    /// changes, if it is in it.
    fn unindex(&self) {
        if let Some(fs) = self.fs
            && !self.forgotten
        {
            index::remove(fs, self.inode);
        }
    }
}

/// The set for `(fs, inode)`, through the index.
fn find_set(sets: &[PageSet], fs: &'static dyn FileSystem, inode: InodeId) -> Option<usize> {
    let slot = index::find(fs, inode)?;
    debug_assert!(
        sets[slot].holds(fs, inode),
        "page-set index names the wrong slot"
    );
    sets[slot].holds(fs, inode).then_some(slot)
}

/// A keyed set as [`FILEMAP`] was seen to hold it, for work that lets that
/// lock go: the slot, and what tells the set from the slot's next one.
#[derive(Clone, Copy)]
struct SetName {
    slot: usize,
    generation: u32,
    fs: &'static dyn FileSystem,
    inode: InodeId,
}

impl SetName {
    fn of(sets: &[PageSet], slot: usize) -> Option<SetName> {
        let entry = sets.get(slot)?;
        Some(SetName {
            slot,
            generation: entry.generation,
            fs: entry.fs?,
            inode: entry.inode,
        })
    }

    fn find(fs: &'static dyn FileSystem, inode: InodeId) -> Option<SetName> {
        let sets = FILEMAP.lock();
        SetName::of(sets.as_slice(), find_set(sets.as_slice(), fs, inode)?)
    }

    /// The set `map` names, forgotten or not.
    fn by_ref(map: FileMapRef) -> Option<SetName> {
        SetName::of(FILEMAP.lock().as_slice(), map.slot as usize)
            .filter(|set| set.generation == map.generation)
    }

    fn names(&self, entry: &PageSet) -> bool {
        entry.fs.is_some() && entry.generation == self.generation
    }

    /// The set itself, while it still answers for its inode.
    fn keyed<'s>(&self, sets: &'s [PageSet]) -> Option<&'s PageSet> {
        sets.get(self.slot)
            .filter(|entry| self.names(entry) && !entry.forgotten)
    }

    fn is_dirtyable(&self) -> bool {
        self.keyed(FILEMAP.lock().as_slice())
            .is_some_and(|entry| entry.dirtyable)
    }
}

/// Sleeping, because population and writeback reach the filesystem. Holding
/// an inode's stripe orders a fault's read of it against a `write(2)` to it and
/// against a rebuild of its extent; faults and writebacks of other files run
/// alongside. A holder never takes a second stripe.
static FILEMAP_IO: [Mutex<()>; IO_STRIPES] =
    [const { Mutex::new((), lock_class!("FILEMAP_IO", LOCK_LEVEL_RESOURCE)) }; IO_STRIPES];

const IO_STRIPES: usize = 64;

/// Spinning, and must stay so: [`release`] runs from a `Drop` the task-exit
/// path reaches under a preempt guard. No filesystem call is made under it.
static FILEMAP: SpinLock<[PageSet; MAX_MAPPED_INODES]> = SpinLock::new(
    [const {
        PageSet {
            fs: None,
            inode: 0,
            first_page: 0,
            pages: KVec::new(),
            populated: 0,
            refs: 0,
            generation: 0,
            dirtyable: false,
            held: false,
            pending_release: false,
            pending_flush: false,
            forgotten: false,
            owner: AccountId::NONE,
            charge: ChargeSlot::empty(),
            idle_since: 0,
        }
    }; MAX_MAPPED_INODES],
    lock_class!("FILEMAP", LOCK_LEVEL_RESOURCE),
);

/// Sets owing writeback, so a flusher's wait predicate takes no lock.
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// Jobs taken off the registry and not yet finished, whoever took them: what
/// [`drain_pending`] waits out, since a job another task holds is writeback
/// the drain's caller is owed as much as a queued one.
static JOBS_TAKEN: AtomicUsize = AtomicUsize::new(0);
static JOBS_DONE: WaitQueue = WaitQueue::new(lock_class!("FILEMAP_JOBS_DONE", LOCK_LEVEL_RESOURCE));

/// Populated pages held by idle sets: what the reclaimer can give back.
static IDLE_PAGES: AtomicU32 = AtomicU32::new(0);
static IDLE_SEQ: AtomicU32 = AtomicU32::new(0);

/// Pages a fault reads ahead of the one it needs, in one filesystem read,
/// when they sit in the same read-only set and nobody has populated them: a
/// shared library's text faults in page order, and each page read alone is a
/// device round trip.
const READAHEAD_PAGES: u64 = 32;

/// Whether `inode` is sealed, read under its stripe: `seal_unmapped` seals
/// under it too, so a seal is seen here or comes after whatever the holder
/// does to the set, which its sealer then reads back.
fn sealed_under(
    _stripe: &slopos_ostd::sync::MutexGuard<'static, ()>,
    fs: &'static dyn FileSystem,
    inode: InodeId,
) -> VfsResult<bool> {
    Ok(fs.stat(inode)?.sealed)
}

fn io_lock(inode: InodeId) -> Result<slopos_ostd::sync::MutexGuard<'static, ()>, FileMapError> {
    let stripe = ((inode as u32).wrapping_mul(0x9E37_79B9) >> 26) as usize % IO_STRIPES;
    FILEMAP_IO[stripe]
        .lock()
        .map_err(|_| FileMapError::Interrupted)
}

fn ref_for(slot: usize, generation: u32) -> FileMapRef {
    FileMapRef {
        slot: slot as u16,
        generation,
    }
}

fn resolve(sets: &mut [PageSet], map: FileMapRef) -> Option<&mut PageSet> {
    let entry = sets.get_mut(map.slot as usize)?;
    if entry.fs.is_none() || entry.generation != map.generation {
        return None;
    }
    Some(entry)
}

/// Reserve `[first_page, first_page + page_count)` of `inode` and answer a
/// handle to the set that will hold it.
///
/// Nothing is read and no frame is claimed; the pages arrive from
/// [`fault_page_in_set`]. The file's size is deliberately not consulted: a
/// mapping may reach past the end, and each page discovers that when faulted.
///
/// A writable set on a sealed inode is refused here as well as by `open(2)`:
/// the set is what `read(2)` is routed through, so bytes stored into it are
/// published to every reader of the file.
///
/// The returned [`FileMapRef`] carries `page_count` reference units, given back
/// with `release(map, pages)` at teardown — or at once, if no mapping lands.
///
/// `owner` is the principal the frames are charged to and whose share the
/// request is measured against: the mapping process, not the calling task.
///
/// The caller holds the inode open across the call: the set takes a hold of
/// its own here, which must not find the inode already on its way out.
pub fn reserve_range(
    fs: &'static dyn FileSystem,
    inode: InodeId,
    first_page: u64,
    page_count: u32,
    writable: bool,
    owner: AccountId,
) -> Result<FileMapRef, FileMapError> {
    if page_count == 0 {
        return Err(FileMapError::EmptyRange);
    }
    if page_count > MAX_SET_PAGES {
        return Err(FileMapError::TooManyPages);
    }
    // A set queued by a process that exited has nobody else to complete it on
    // a boot that runs no ext4 flusher, and the slot it holds would refuse
    // every later mapping.
    drain_pending();
    let io = io_lock(inode)?;
    if writable && sealed_under(&io, fs, inode)? {
        return Err(FileMapError::WriteRefused);
    }
    // Taken before the slot, whose lock it must not nest in, and given back
    // when the set turns out to hold the inode already.
    orphan::hold_ref(fs, inode).map_err(|e| match e {
        OpenRefError::Detached => FileMapError::Stale,
        OpenRefError::TableFull => FileMapError::TooManyInodes,
    })?;
    let (reserved, spare) = match reserve_slot(fs, inode, first_page, page_count, writable, owner) {
        Ok((map, held)) => (Ok(map), held),
        Err(e) => (Err(e), true),
    };
    drop(io);
    if spare {
        end_hold(fs, inode);
    }
    reserved
}

/// Give back one hold on an inode, and free the inode if a removed name was
/// waiting for it. The caller holds no filesystem lock.
fn end_hold(fs: &'static dyn FileSystem, inode: InodeId) {
    if orphan::close_ref(fs, inode) {
        orphan::drain_or_wake(fs);
    }
}

/// The bookkeeping half of [`reserve_range`]: claim the slot, widen the extent
/// and take the mapping's references. Answers whether the set held its inode
/// before; it does now.
#[inline(never)]
fn reserve_slot(
    fs: &'static dyn FileSystem,
    inode: InodeId,
    first_page: u64,
    page_count: u32,
    writable: bool,
    owner: AccountId,
) -> Result<(FileMapRef, bool), FileMapError> {
    let mut sets = FILEMAP.lock();

    let mut owned_sets = 0usize;
    let mut owned_pages = 0u32;
    let mut existing = None;
    let mut free = None;
    for (idx, entry) in sets.iter().enumerate() {
        if entry.fs.is_some() && !owner.is_none() && entry.owner == owner {
            owned_sets += 1;
            if entry.dirtyable {
                owned_pages = owned_pages.saturating_add(entry.populated);
            }
        }
        if entry.holds(fs, inode) {
            existing = Some(idx);
        } else if entry.fs.is_none() && free.is_none() {
            free = Some(idx);
        }
    }

    let (slot, fresh) = match existing {
        Some(idx) => (idx, false),
        None => match free {
            Some(idx) => (idx, true),
            // Every slot is in use: an idle set's cache is worth less than a
            // mapping.
            None => match oldest_idle(sets.as_slice(), None) {
                Some(idx) => {
                    drop_set(&mut sets[idx]);
                    (idx, true)
                }
                None => return Err(FileMapError::TooManyInodes),
            },
        },
    };

    let (union_first, union_count) = if fresh {
        (first_page, page_count)
    } else {
        let entry = &sets[slot];
        let end = entry.extent_end().max(first_page + page_count as u64);
        let start = entry.first_page.min(first_page);
        let count = u32::try_from(end - start).map_err(|_| FileMapError::TooManyPages)?;
        (start, count)
    };
    if union_count > MAX_SET_PAGES {
        return Err(FileMapError::TooManyPages);
    }

    // A set the caller does not own is re-homed whole, so it costs a slot and,
    // once it can be written, every frame it already holds. A fresh slot is the
    // same case: its owner is nobody, and it holds nothing. A reader takes no
    // written set over while its writer lives: the pages are the writer's.
    let rehome = sets[slot].owner != owner
        && (writable || !sets[slot].dirtyable || is_gone(sets[slot].owner));
    let first_write = writable && !sets[slot].dirtyable;
    let written = writable || sets[slot].dirtyable;
    if !owner.is_none() && rehome && owned_sets >= MAX_INODES_PER_ACCOUNT {
        return Err(FileMapError::TooManyInodes);
    }
    let over_share = |taking: u32| {
        !owner.is_none() && owned_pages.saturating_add(taking) > max_pages_per_account()
    };
    let mut taking = if written && (rehome || first_write) {
        sets[slot].populated
    } else {
        0
    };
    // An idle set's pages are a cache: when the caller cannot take them on, the
    // mapping starts empty rather than failing. Decided here, done below the
    // last refusable step.
    let mut shed = false;
    let sheddable = sets[slot].is_idle() && sets[slot].refs == 0;
    if sheddable && over_share(taking) {
        shed = true;
        taking = 0;
    }
    // Pages that could be taken back until now, and would no longer.
    let over_ceiling = first_write
        && KEPT_PAGES.load(Ordering::Relaxed).saturating_add(taking) > max_mapped_pages();
    if sheddable && over_ceiling {
        shed = true;
        taking = 0;
    }
    if !shed && ((written && (rehome || first_write) && over_share(taking)) || over_ceiling) {
        return Err(FileMapError::TooManyPages);
    }

    let widened =
        if union_first != sets[slot].first_page || union_count as usize != sets[slot].pages.len() {
            Some(widen_index(&sets[slot], union_first, union_count)?)
        } else {
            None
        };

    // Last refusable step: everything after this mutates the slot.
    let reservation = if taking > 0 {
        match try_charge::<PinnedBytesAxis>(owner, taking) {
            Ok(reservation) => Some(reservation),
            Err(_) if sheddable => {
                shed = true;
                None
            }
            Err(_) => return Err(FileMapError::TooManyPages),
        }
    } else {
        None
    };

    let entry = &mut sets[slot];
    if let Some(pages) = widened {
        entry.pages = pages;
        entry.first_page = union_first;
    }
    if shed {
        shed_pages(entry);
    }
    if rehome || first_write {
        match reservation {
            Some(reservation) => entry.charge.put(reservation),
            None => entry.charge.take(),
        }
    }
    if rehome {
        entry.owner = owner;
    }
    if fresh {
        entry.fs = Some(fs);
        entry.inode = inode;
        entry.generation = entry.generation.wrapping_add(1);
        index::insert(fs, inode, slot);
    }
    take_refs(entry, page_count);
    entry.change_kind(|entry| entry.dirtyable |= writable);
    revive(entry);
    let held = core::mem::replace(&mut entry.held, true);

    Ok((ref_for(slot, entry.generation), held))
}

/// The idle set that went idle first, other than `except`.
fn oldest_idle(sets: &[PageSet], except: Option<u32>) -> Option<usize> {
    sets.iter()
        .enumerate()
        .filter(|(idx, e)| {
            e.fs.is_some() && e.is_idle() && e.refs == 0 && Some(*idx as u32) != except
        })
        .min_by_key(|(_, e)| e.idle_since)
        .map(|(idx, _)| idx)
}

/// Drop the oldest idle sets until `want` pages have gone back, answering how
/// many did.
fn evict_idle(sets: &mut [PageSet], want: u32) -> u32 {
    evict_idle_except(sets, want, None)
}

/// [`evict_idle`], sparing the set in slot `except`.
fn evict_idle_except(sets: &mut [PageSet], want: u32, except: Option<u32>) -> u32 {
    let mut freed = 0u32;
    while freed < want {
        let Some(idx) = oldest_idle(sets, except) else {
            break;
        };
        freed = freed.saturating_add(sets[idx].populated);
        drop_set(&mut sets[idx]);
    }
    freed
}

/// Keep an idle set's frames as a cache of the file rather than freeing them.
/// Its charge goes: nothing maps the frames, so nothing pins them.
fn park_set(entry: &mut PageSet) {
    entry.charge.take();
    entry.owner = AccountId::NONE;
    entry.change_kind(|entry| entry.dirtyable = false);
    // Zero means live, so the counter skips it when it wraps.
    entry.idle_since = IDLE_SEQ
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1)
        .max(1);
    IDLE_PAGES.fetch_add(entry.populated, Ordering::Relaxed);
}

fn unpark(entry: &mut PageSet) {
    if entry.is_idle() {
        entry.idle_since = 0;
        IDLE_PAGES.fetch_sub(entry.populated, Ordering::Relaxed);
    }
}

/// Take `n` references on a set. A parked set is unparked first: eviction and
/// shedding free an idle set's frames, so a set anyone holds must never read
/// as idle — a fault that found it parked is about to map those frames.
fn take_refs(entry: &mut PageSet, n: u32) {
    unpark(entry);
    entry.refs = entry.refs.saturating_add(n);
}

/// Free every frame a set holds while keeping its extent and identity, for an
/// idle set whose cache nobody can take on.
fn shed_pages(entry: &mut PageSet) {
    unpark(entry);
    for slot in entry.pages.iter_mut() {
        if let Some(pa) = frame_of(*slot) {
            release_owned_anon_page(pa);
            *slot = Slot::EMPTY;
        }
    }
    entry.count_out(entry.populated);
    entry.charge.take();
}

/// Rebuild the index over `[union_first, union_first + union_count)`, every
/// held frame at its new position. Fallible before anything is mutated.
fn widen_index(
    entry: &PageSet,
    union_first: u64,
    union_count: u32,
) -> Result<KVec<Slot>, FileMapError> {
    let mut out =
        KVec::filled(Slot::EMPTY, union_count as usize).map_err(|_| FileMapError::NoMemory)?;
    let shift = usize::try_from(entry.first_page.saturating_sub(union_first))
        .map_err(|_| FileMapError::TooManyPages)?;
    let slots = out.as_mut_slice();
    for (i, pa) in entry.pages.iter().enumerate() {
        let Some(dst) = slots.get_mut(shift + i) else {
            return Err(FileMapError::TooManyPages);
        };
        *dst = *pa;
    }
    Ok(out)
}

/// A set queued for writeback is revived rather than replaced: it still holds
/// the authoritative bytes for its pages.
fn revive(entry: &mut PageSet) {
    if entry.pending_release || entry.pending_flush {
        entry.pending_release = false;
        entry.pending_flush = false;
        PENDING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Populate `page_index` of the set `map` names, for a fault on a mapping that
/// has already reserved its extent. `read_around` reads the aligned window of
/// [`READAHEAD_PAGES`] around it rather than the pages after it.
///
/// Blocks. Answers the frame, held, with one page reference taken on the set,
/// which the caller gives back with `release(map, 1)`. A page another CPU
/// populated first is answered rather than copied, and the loser's frame goes
/// back.
///
/// [`FileMapError::Stale`] means the handle no longer names a live set, whose
/// blocks may already belong to another file.
pub fn fault_page_in_set(
    map: FileMapRef,
    page_index: u64,
    read_around: bool,
) -> Result<UFrame, FileMapError> {
    let how = HowFaulted {
        read_around,
        over_share: false,
    };
    fault_page_how(map, page_index, how).map(|page| page.frame)
}

fn fault_page_how(
    map: FileMapRef,
    page_index: u64,
    how: HowFaulted,
) -> Result<FaultedPage, FileMapError> {
    match read_into_set(map, page_index, how) {
        // A released set keeps its frames and its charge until its writeback
        // runs, and until then no eviction can take them; run it rather than
        // refuse a fault the queue is standing in the way of.
        Err(FileMapError::TooManyPages | FileMapError::Full)
            if PENDING.load(Ordering::Relaxed) != 0 =>
        {
            drain_pending();
            read_into_set(map, page_index, how)
        }
        other => other,
    }
}

fn read_into_set(
    map: FileMapRef,
    page_index: u64,
    how: HowFaulted,
) -> Result<FaultedPage, FileMapError> {
    let found = |frame| FaultedPage {
        frame,
        went_round: false,
    };
    // A populated page needs no read, so it is answered without queueing
    // behind whichever fault or writeback holds the file's I/O stripe. Queued
    // writeback is the flusher's: a fault that drained it would wait there
    // for another process's teardown.
    let inode = match probe_fault(map, page_index, how.read_around)? {
        FaultProbe::Present(frame) => return Ok(found(frame)),
        FaultProbe::Missing(missing) => missing.inode,
    };
    let _io = io_lock(inode)?;
    let missing = match probe_fault(map, page_index, how.read_around)? {
        FaultProbe::Present(frame) => return Ok(found(frame)),
        FaultProbe::Missing(missing) => missing,
    };

    let size = missing.fs.stat(missing.inode)?.size;
    if page_index.saturating_mul(PAGE_SIZE) >= size {
        return Err(FileMapError::PastEof);
    }
    let wide = missing
        .window
        .min(size.div_ceil(PAGE_SIZE) - missing.first)
        .max(1);

    // Before the read, which a refusal would waste.
    if !how.over_share {
        room_for_page(map)?;
    }
    let page = fill_window(map, page_index, &missing, wide as usize, how)?;
    reclaim::nudge();
    Ok(page)
}

/// Whether the set `map` names may take a page now. Idle sets make room first.
fn room_for_page(map: FileMapRef) -> Result<(), FileMapError> {
    let mut sets = FILEMAP.lock();
    match resolve(sets.as_mut_slice(), map) {
        Some(entry) if entry.keeps_pages() => Ok(()),
        Some(_) => clean_room(sets.as_mut_slice(), map),
        None => Err(FileMapError::Stale),
    }
}

/// [`room_for_page`] for a set that gives its pages back.
fn clean_room(sets: &mut [PageSet], map: FileMapRef) -> Result<(), FileMapError> {
    let ceiling = max_mapped_pages();
    let held = clean_pages();
    if held < ceiling {
        return Ok(());
    }
    // Never this set: a fault that found it parked is about to reference it.
    evict_idle_except(sets, held - ceiling + 1, Some(u32::from(map.slot)));
    if clean_pages() < ceiling {
        Ok(())
    } else {
        Err(FileMapError::Full)
    }
}

/// Read up to `wide` pages from the window's first into fresh frames and
/// publish them. Its own frame: the window's frame list lives here.
#[inline(never)]
fn fill_window(
    map: FileMapRef,
    page_index: u64,
    missing: &Missing,
    wide: usize,
    how: HowFaulted,
) -> Result<FaultedPage, FileMapError> {
    // Readahead is best effort: frames the allocator cannot find cost it and
    // nothing else. A write to the file cannot land between the read and the
    // install: the caller holds the inode's I/O stripe across both, and so
    // does every write, through `write_file`.
    let mut fill = FillWindow::new();
    fill.claim(wide)?;
    let mut first = missing.first;
    if fill.len as u64 <= page_index - first {
        // Too few frames to reach the faulting page from the window's start.
        fill.truncate(1);
        first = page_index;
    }
    let filled = match fill.read(missing.fs, missing.inode, first * PAGE_SIZE) {
        // The fault asked for one page; an unreadable one beside it is not its
        // failure.
        Err(_) if fill.len > 1 => {
            fill.truncate(1);
            first = page_index;
            fill.read(missing.fs, missing.inode, first * PAGE_SIZE)?
        }
        filled => filled?,
    };
    publish_read(map, first, page_index, fill.publish(filled)?, how)
}

/// Install the faulting page, then as many of the pages read around it as
/// find room: first, so pages read before it cannot spend the room it needs.
fn publish_read(
    map: FileMapRef,
    first: u64,
    page_index: u64,
    mut pages: FilledPages<'_>,
    how: HowFaulted,
) -> Result<FaultedPage, FileMapError> {
    let at = (page_index - first) as usize;
    let fault = pages.take(at).ok_or(FileMapError::NoMemory)?;
    // Text's faults alone read around the page.
    let code = how.read_around;
    let answer = install_page(map, page_index, fault, how)?;
    // Best effort: a page read around the fault that finds no room is left
    // for its own fault. After the fault the frames past the first refused go
    // back with `pages`; before it a page another fault filled meanwhile is
    // passed over.
    for k in at + 1.. {
        match pages.take(k) {
            Some(frame) if install_readahead(map, first + k as u64, frame, code) => {}
            _ => break,
        }
    }
    for k in 0..at {
        if let Some(frame) = pages.take(k) {
            install_readahead(map, first + k as u64, frame, code);
        }
    }
    Ok(answer)
}

const FILL_PAGES: usize = READAHEAD_PAGES as usize;

/// Frames claimed for one fill and not yet publishable. They come from
/// [`alloc_kernel_page_unscrubbed`], so each may still hold its previous
/// owner's bytes; dropping the window gives them back unread, and
/// [`Self::publish`] is the only way one leaves otherwise. That is what makes
/// skipping the scrub safe: `publish` zeroes every byte the read did not
/// write, so a published frame holds the file's bytes and zeros, nothing else.
struct FillWindow {
    frames: [PhysAddr; FILL_PAGES],
    len: usize,
}

impl FillWindow {
    fn new() -> Self {
        Self {
            frames: [PhysAddr::NULL; FILL_PAGES],
            len: 0,
        }
    }

    /// The faulting page's frame, then up to `want - 1` more as they come.
    fn claim(&mut self, want: usize) -> Result<(), FileMapError> {
        while self.len < want.min(FILL_PAGES) {
            match claim_unscrubbed_page() {
                Ok(pa) => {
                    self.frames[self.len] = pa;
                    self.len += 1;
                }
                Err(e) if self.len == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(())
    }

    /// Read the file from `offset` straight into the frames, one filesystem
    /// call for the window. Answers the bytes written from the first frame on.
    #[inline(never)]
    fn read(
        &mut self,
        fs: &'static dyn FileSystem,
        inode: InodeId,
        offset: u64,
    ) -> Result<usize, FileMapError> {
        let len = self.len;
        let mut views: [&mut [u8]; FILL_PAGES] = Default::default();
        for (view, frame) in views.iter_mut().zip(self.frames[..len].iter_mut()) {
            *view = frame_bytes(frame).ok_or(FileMapError::Io)?;
        }
        let filled = fs.read_pages(inode, offset, &mut views[..len])?;
        Ok(filled.min(len * PAGE_SIZE_USIZE))
    }

    /// Give back every frame from the `keep`-th on.
    fn truncate(&mut self, keep: usize) {
        while self.len > keep {
            self.len -= 1;
            release_owned_anon_page(self.frames[self.len]);
        }
    }

    /// Zero each frame past its share of the `filled` bytes the read wrote,
    /// and only then hand the frames out. The window is spent: the frames and
    /// the duty to give back any not installed pass to the answer.
    fn publish(&mut self, filled: usize) -> Result<FilledPages<'_>, FileMapError> {
        for k in 0..self.len {
            let written = filled.saturating_sub(k * PAGE_SIZE_USIZE);
            match frame_bytes(&mut self.frames[k]) {
                Some(bytes) => {
                    if let Some(tail) = bytes.get_mut(written..) {
                        tail.fill(0);
                    }
                }
                None => {
                    self.truncate(k);
                    break;
                }
            }
        }
        if self.len == 0 {
            return Err(FileMapError::Io);
        }
        let len = core::mem::replace(&mut self.len, 0);
        Ok(FilledPages {
            frames: &mut self.frames[..len],
        })
    }
}

impl Drop for FillWindow {
    fn drop(&mut self) {
        self.truncate(0);
    }
}

/// The frames [`FillWindow::publish`] made safe to map, in page order. Those
/// not taken go back to the allocator.
struct FilledPages<'a> {
    frames: &'a mut [PhysAddr],
}

impl FilledPages<'_> {
    /// The `k`-th frame, once.
    fn take(&mut self, k: usize) -> Option<PhysAddr> {
        let slot = self.frames.get_mut(k)?;
        let pa = core::mem::replace(slot, PhysAddr::NULL);
        (!pa.is_null()).then_some(pa)
    }
}

impl Drop for FilledPages<'_> {
    fn drop(&mut self) {
        for k in 0..self.frames.len() {
            if let Some(pa) = self.take(k) {
                release_owned_anon_page(pa);
            }
        }
    }
}

/// The 4 KiB behind `frame`, borrowed for as long as the slot holding it is:
/// a window owns its frames outright until it publishes them, so the slot's
/// `&mut` is the frame's.
fn frame_bytes(frame: &mut PhysAddr) -> Option<&mut [u8]> {
    let ptr = frame.try_to_virt()?.as_mut_ptr::<u8>();
    Some(slopos_ostd::util::ptr_buf::anchored_buf_mut(
        frame,
        ptr,
        PAGE_SIZE_USIZE,
    ))
}

/// The frames the set holds for `out.len()` pages from `first_page`, each held
/// by the answer, `None` where the set has none. Reads nothing.
pub fn resident_in_set(map: FileMapRef, first_page: u64, out: &mut [Option<UFrame>]) {
    let mut sets = FILEMAP.lock();
    let entry = resolve(sets.as_mut_slice(), map);
    let Some(entry) = entry else {
        return;
    };
    for (page, slot) in (first_page..).zip(out.iter_mut()) {
        *slot = entry.index_of(page).and_then(|idx| {
            let held = hold_frame(frame_of(entry.pages[idx])?).ok()?;
            entry.pages[idx] = entry.pages[idx].found();
            Some(held)
        });
    }
}

/// Take a reference on a frame a set holds. Under [`FILEMAP`], so the set's own
/// cannot go first.
fn hold_frame(pa: PhysAddr) -> Result<UFrame, FileMapError> {
    UFrame::alias_user_paddr(pa).map_err(|_| FileMapError::Io)
}

/// What the set already holds for the faulting page.
enum FaultProbe {
    /// Populated; the reference on the set is already taken.
    Present(UFrame),
    Missing(Missing),
}

/// The pages from `first` on, `window` of them, none populated: the faulting
/// page among them.
struct Missing {
    fs: &'static dyn FileSystem,
    inode: InodeId,
    first: u64,
    window: u64,
}

fn probe_fault(
    map: FileMapRef,
    page_index: u64,
    read_around: bool,
) -> Result<FaultProbe, FileMapError> {
    let mut sets = FILEMAP.lock();
    let entry = resolve(sets.as_mut_slice(), map).ok_or(FileMapError::Stale)?;
    let fs = entry.fs.ok_or(FileMapError::Stale)?;
    if entry.index_of(page_index).is_none() {
        return Err(FileMapError::Stale);
    }
    if let Some(pa) = entry.frame_at(page_index) {
        let frame = hold_frame(pa)?;
        if let Some(idx) = entry.index_of(page_index) {
            entry.pages[idx] = entry.pages[idx].seen();
        }
        take_refs(entry, 1);
        revive(entry);
        return Ok(FaultProbe::Present(frame));
    }
    if entry.forgotten {
        return Err(FileMapError::Stale);
    }
    let missing = |page: u64| entry.index_of(page).is_some() && entry.frame_at(page).is_none();
    let end = if read_around {
        (page_index & !(READAHEAD_PAGES - 1)) + READAHEAD_PAGES
    } else {
        page_index + READAHEAD_PAGES
    };
    let mut first = page_index;
    while read_around && first > end - READAHEAD_PAGES && missing(first - 1) {
        first -= 1;
    }
    // A writable set is written back whole, so a page read ahead into one is
    // written back too, touched or not. Read ahead anyway: a linker writes
    // its output through a mapping, every page of it, and a window of one
    // is a fault and a fill per page of a 100 MiB kernel image.
    let mut last = page_index + 1;
    while last < end && missing(last) {
        last += 1;
    }
    Ok(FaultProbe::Missing(Missing {
        fs,
        inode: entry.inode,
        first,
        window: last - first,
    }))
}

/// Publish the page a fault asked for, or answer the one another CPU published
/// first. The frame not used goes back.
fn install_page(
    map: FileMapRef,
    page_index: u64,
    pa: PhysAddr,
    how: HowFaulted,
) -> Result<FaultedPage, FileMapError> {
    let installed = install_page_locked(map, page_index, pa, how);
    if !matches!(&installed, Ok(page) if page.frame.paddr() == pa) {
        release_owned_anon_page(pa);
    }
    installed
}

fn install_page_locked(
    map: FileMapRef,
    page_index: u64,
    pa: PhysAddr,
    how: HowFaulted,
) -> Result<FaultedPage, FileMapError> {
    let mut sets = FILEMAP.lock();
    let entry = resolve(sets.as_mut_slice(), map).ok_or(FileMapError::Stale)?;
    let idx = entry.index_of(page_index).ok_or(FileMapError::Stale)?;
    if let Some(taken) = frame_of(entry.pages[idx]) {
        let frame = hold_frame(taken)?;
        entry.pages[idx] = entry.pages[idx].seen();
        take_refs(entry, 1);
        return Ok(FaultedPage {
            frame,
            went_round: false,
        });
    }
    if !entry.keeps_pages() && !how.over_share {
        clean_room(sets.as_mut_slice(), map)?;
    }
    let entry = &mut sets[map.slot as usize];
    let frame = hold_frame(pa)?;
    let back = put_page(entry, idx, pa, how.read_around, true)?;
    take_refs(entry, 1);
    Ok(FaultedPage {
        frame,
        went_round: back == Return::Circle,
    })
}

/// Put a page just read into its empty slot, charged to the set's owner when
/// the set keeps its pages. `asked` for the page a fault was for.
fn put_page(
    entry: &mut PageSet,
    idx: usize,
    pa: PhysAddr,
    code: bool,
    asked: bool,
) -> Result<Return, FileMapError> {
    if entry.keeps_pages() {
        if KEPT_PAGES.load(Ordering::Relaxed) >= max_mapped_pages() {
            return Err(FileMapError::TooManyPages);
        }
        let reservation = try_charge::<PinnedBytesAxis>(entry.owner, 1)
            .map_err(|_| FileMapError::TooManyPages)?;
        entry.charge.grow(reservation);
    }
    let (slot, back) = Slot::read_in(
        entry.pages[idx],
        pa.as_u64(),
        code,
        asked,
        Stamp::new(EVICTIONS.load(Ordering::Relaxed)),
        u64::from(clean_pages()),
    );
    entry.pages[idx] = slot;
    entry.count_in(1);
    Ok(back)
}

/// Publish a page read ahead of any fault: no reference is taken, and a page
/// that lost a race or finds no room gives its frame back. Answers whether
/// the page went in.
fn install_readahead(map: FileMapRef, page_index: u64, pa: PhysAddr, code: bool) -> bool {
    let took = {
        let mut sets = FILEMAP.lock();
        resolve(sets.as_mut_slice(), map).is_some_and(|entry| {
            let room = entry.keeps_pages() || clean_pages() < max_mapped_pages();
            entry.index_of(page_index).is_some_and(|idx| {
                room && frame_of(entry.pages[idx]).is_none()
                    && put_page(entry, idx, pa, code, false).is_ok()
            })
        })
    };
    if !took {
        release_owned_anon_page(pa);
    }
    took
}

/// One owned frame, claimed the way a memfd claims its pages, so it outlives
/// every mapping of it and aliasing it into a user PTE is legal. Unscrubbed:
/// only a [`FillWindow`] holds one before it is overwritten.
fn claim_unscrubbed_page() -> Result<PhysAddr, FileMapError> {
    let pa = alloc_kernel_page_unscrubbed();
    if pa.is_null() {
        return Err(FileMapError::NoMemory);
    }
    if !claim_owned_anon_page(pa) {
        klog_info!("filemap: allocator returned a non-UNUSED frame; leaking it");
        return Err(FileMapError::NoMemory);
    }
    Ok(pa)
}

/// Write `buf` at `offset`, into the filesystem and into every page of it a set
/// holds, answering the bytes the filesystem took.
///
/// The inode's stripe is held over all of it: a page a fault read before the
/// write is then in the set to be updated, and one read after it holds the new
/// bytes. Looking for the pages before taking the stripe would leave a page
/// that arrived in between with the old ones, for every reader.
pub fn write_file(
    fs: &'static dyn FileSystem,
    inode: InodeId,
    offset: u64,
    buf: &[u8],
) -> VfsResult<usize> {
    let _io = io_lock(inode).map_err(|_| VfsError::Interrupted)?;
    if !holds_pages(fs, inode) {
        return fs.write(inode, offset, buf);
    }
    let size = fs.stat(inode)?.size;
    if offset > size {
        zero_past_end(fs, inode, size);
    }
    // A read takes no stripe, so what lies past the end is in the set before
    // the file reaches over it.
    let grown = offset.saturating_add(buf.len() as u64) > size;
    if grown {
        let kept = size.saturating_sub(offset) as usize;
        store_into_set(fs, inode, offset.max(size), &buf[kept..]);
    }
    let result = fs.write(inode, offset, buf);
    if grown && result != Ok(buf.len()) {
        let end = fs.stat(inode).map_or(size, |stat| stat.size);
        zero_past_end(fs, inode, end);
    }
    let written = result?;
    store_into_set(fs, inode, offset, &buf[..written]);
    Ok(written)
}

/// Does a set hold any page of `inode`, for a mapping or as a cache?
fn holds_pages(fs: &'static dyn FileSystem, inode: InodeId) -> bool {
    let sets = FILEMAP.lock();
    find_set(sets.as_slice(), fs, inode).is_some_and(|slot| sets[slot].populated > 0)
}

/// Copy `bytes` into the pages the set holds of `[offset, offset + len)`, a
/// page to a hold of [`FILEMAP`]. A page it holds none of is the filesystem's.
fn store_into_set(fs: &'static dyn FileSystem, inode: InodeId, offset: u64, bytes: &[u8]) {
    let mut done = 0usize;
    while done < bytes.len() {
        let at = offset + done as u64;
        let within = (at % PAGE_SIZE) as usize;
        let take = (PAGE_SIZE_USIZE - within).min(bytes.len() - done);
        let sets = FILEMAP.lock();
        let Some(slot) = find_set(sets.as_slice(), fs, inode) else {
            return;
        };
        if let Some(virt) = sets[slot]
            .frame_at(at / PAGE_SIZE)
            .and_then(|pa| pa.try_to_virt())
        {
            let _ =
                slopos_ostd::mm::hhdm_bytes::write_bytes(virt, within, &bytes[done..done + take]);
        }
        drop(sets);
        done += take;
    }
}

/// Clear what a set holds of `inode` past `size`: a mapping may have stored
/// there, and what it stored is no part of the file. A whole page past it
/// leaves the set, unless somebody maps it: then it stays, counted and charged
/// as before, and reads as the zeros a file that grows again has there.
fn zero_past_end(fs: &'static dyn FileSystem, inode: InodeId, size: u64) {
    let within = (size % PAGE_SIZE) as usize;
    if within != 0 {
        store_into_set(fs, inode, size, &ZEROS[within..]);
    }
    let mut from = 0;
    loop {
        let mut sets = FILEMAP.lock();
        let Some(slot) = find_set(sets.as_slice(), fs, inode) else {
            return;
        };
        let entry = &mut sets[slot];
        let first = size.div_ceil(PAGE_SIZE).saturating_sub(entry.first_page);
        let start = usize::try_from(first).unwrap_or(usize::MAX).max(from);
        if start >= entry.pages.len() {
            return;
        }
        let end = (start + CUT_SLOTS).min(entry.pages.len());
        from = end;
        let (mut cut, mut zeroed) = (0, 0);
        for at in start..end {
            let Some(pa) = frame_of(entry.pages[at]) else {
                entry.pages[at] = Slot::EMPTY;
                continue;
            };
            if reference_count_at(pa) == 1 {
                release_owned_anon_page(pa);
                entry.pages[at] = Slot::EMPTY;
                cut += 1;
                continue;
            }
            if let Some(virt) = pa.try_to_virt() {
                let _ = slopos_ostd::mm::hhdm_bytes::write_bytes(virt, 0, &ZEROS);
            }
            zeroed += 1;
            if zeroed == CUT_ZEROED {
                from = at + 1;
                break;
            }
        }
        entry.count_out(cut);
        if entry.dirtyable {
            entry.charge.shrink(cut);
        }
    }
}

static ZEROS: [u8; PAGE_SIZE_USIZE] = [0; PAGE_SIZE_USIZE];

/// Page slots one hold of [`FILEMAP`] clears, with interrupts off, and the
/// pages it zeroes.
const CUT_SLOTS: usize = 512;
const CUT_ZEROED: usize = 32;

/// Set the file's length, under its stripe, with what a set holds of it.
///
/// Growing keeps the set. Shrinking first writes back what the new length
/// keeps, and changes nothing if that fails; only then are the set's pages past
/// the end cleared, which would otherwise answer for the file once it grows
/// again.
pub fn resize(fs: &'static dyn FileSystem, inode: InodeId, len: u64) -> VfsResult<()> {
    let _io = io_lock(inode).map_err(|_| VfsError::Interrupted)?;
    let Some(set) = SetName::find(fs, inode) else {
        return fs.truncate(inode, len);
    };
    let size = fs.stat(inode)?.size;
    if len >= size {
        zero_past_end(fs, inode, size);
        return fs.truncate(inode, len);
    }
    if set.is_dirtyable() {
        write_pages(&set, len)?;
    }
    fs.truncate(inode, len)?;
    zero_past_end(fs, inode, len);
    Ok(())
}

/// Run `seal` on `inode` unless a writable shared mapping holds its set:
/// what such a mapping stores reaches every `read(2)` of the file, past any
/// seal. `Busy` then, as Linux refuses `F_SEAL_WRITE` on a memfd so mapped.
/// What a mapping now gone stored is written first: a sealed file takes none.
pub fn seal_unmapped(
    fs: &'static dyn FileSystem,
    inode: InodeId,
    seal: impl FnOnce() -> VfsResult<()>,
) -> VfsResult<()> {
    let _stripe = io_lock(inode).map_err(|_| VfsError::Interrupted)?;
    if let Some(set) = SetName::find(fs, inode)
        && set.is_dirtyable()
    {
        if FILEMAP.lock()[set.slot].refs > 0 {
            return Err(VfsError::Busy);
        }
        if let Some(job) = take_job(set) {
            write_back(&job)?;
        }
    }
    seal()
}

/// Add `pages` mapping references; `false` if the handle is stale.
///
/// A *writable* mapping arms the writeback: a user store sets the CPU's PTE
/// dirty bit and nothing in this kernel harvests it, so every populated page of
/// such a set must be assumed written. Arming on a read-only mapping would
/// rewrite an unmodified file, stamping its timestamps and un-attesting its
/// blocks.
///
/// The set is re-homed to `holder` within that principal's share, because a
/// set whose owner has exited is charged to nobody and counted against
/// nobody's share. `fork` is the case that decides the timing: the child
/// retains while the parent is still alive, so waiting for an owner to die
/// means never re-homing at all. A holder at its share re-homes nothing, so
/// what a principal *holds* can exceed what it may *reserve* — `fork` is not
/// refusable for an accounting reason.
pub fn retain(map: FileMapRef, pages: u32, writable: bool, holder: AccountId) -> bool {
    let per_account = max_pages_per_account();
    let mut sets = FILEMAP.lock();
    let (held_sets, held_pages) = owned_by(sets.as_slice(), holder);
    let Some(entry) = resolve(sets.as_mut_slice(), map) else {
        return false;
    };
    take_refs(entry, pages);
    if writable {
        entry.change_kind(|entry| entry.dirtyable = true);
    }
    rehome(entry, holder, writable, held_sets, held_pages, per_account);
    revive(entry);
    true
}

/// Sets `owner` holds, and the pages of them it is charged for.
fn owned_by(sets: &[PageSet], owner: AccountId) -> (usize, u32) {
    if owner.is_none() {
        return (0, 0);
    }
    sets.iter()
        .filter(|entry| entry.fs.is_some() && entry.owner == owner)
        .fold((0usize, 0u32), |(count, pages), entry| {
            let charged = if entry.dirtyable { entry.populated } else { 0 };
            (count + 1, pages.saturating_add(charged))
        })
}

/// Whether nobody answers for `owner`'s pages any more.
fn is_gone(owner: AccountId) -> bool {
    owner.is_none()
        || slopos_ostd::process::quota::stats(owner, slopos_abi::quota::ResourceKind::PinnedBytes)
            .is_none()
}

/// Charge the set to `holder` instead of its current owner, when that fits in
/// `holder`'s share. A refused charge leaves the set as it was: failing the
/// retain would tear down a mapping over accounting. A written set stays its
/// writer's when `holder` only reads it, for as long as the writer lives.
fn rehome(
    entry: &mut PageSet,
    holder: AccountId,
    writable: bool,
    held_sets: usize,
    held_pages: u32,
    per_account: u32,
) {
    if holder.is_none() || entry.owner == holder {
        return;
    }
    if entry.dirtyable && !writable && !is_gone(entry.owner) {
        return;
    }
    let pages = if entry.dirtyable { entry.populated } else { 0 };
    if held_sets >= MAX_INODES_PER_ACCOUNT || held_pages.saturating_add(pages) > per_account {
        return;
    }
    if let Ok(reservation) = try_charge::<PinnedBytesAxis>(holder, pages) {
        entry.charge.put(reservation);
        entry.owner = holder;
    }
}

/// Drop `pages` mapping references, queueing the writeback, the frame frees and
/// the end of the inode's hold when the last one goes.
///
/// Must not block, allocate or reach the filesystem: it is reached from process
/// teardown, under a preempt guard. A forgotten set owes no writeback and holds
/// no inode, so its frames go back here rather than through the queue.
pub fn release(map: FileMapRef, pages: u32) {
    let mut sets = FILEMAP.lock();
    let Some(entry) = resolve(sets.as_mut_slice(), map) else {
        return;
    };
    entry.refs = entry.refs.saturating_sub(pages);
    if entry.refs != 0 {
        return;
    }
    if entry.forgotten {
        drop_set(entry);
        return;
    }
    if !entry.pending_release {
        if entry.pending_flush {
            entry.pending_flush = false;
        } else {
            PENDING.fetch_add(1, Ordering::Relaxed);
        }
        entry.pending_release = true;
    }
}

/// Take the set for `(fs, inode)` out of lookup and out of writeback.
///
/// Not a free: a live mapping keeps reading the frames, which go back when the
/// last mapping does. What ends here is the *identity* — the inode number may
/// be reallocated to another file the moment its name is gone — and with it
/// the hold on the inode, since nothing is read or written through it again.
pub fn forget_inode(fs: &'static dyn FileSystem, inode: InodeId) {
    let held = {
        let mut sets = FILEMAP.lock();
        let Some(slot) = find_set(sets.as_slice(), fs, inode) else {
            return;
        };
        forget_set(&mut sets[slot])
    };
    if held {
        end_hold(fs, inode);
    }
}

/// Unkey one set, dropping it if nothing maps it. Answers whether it held its
/// inode, a hold the caller now ends.
#[must_use]
fn forget_set(entry: &mut PageSet) -> bool {
    if entry.pending_release || entry.pending_flush {
        entry.pending_release = false;
        entry.pending_flush = false;
        PENDING.fetch_sub(1, Ordering::Relaxed);
    }
    entry.unindex();
    entry.change_kind(|entry| {
        entry.forgotten = true;
        entry.dirtyable = false;
    });
    let held = core::mem::replace(&mut entry.held, false);
    if entry.refs == 0 {
        drop_set(entry);
    }
    held
}

/// Take every set of `fs` out of lookup, for a filesystem instance about to
/// be handed to another mount: an idle set is dropped, a live one is
/// forgotten as an unlinked inode's is.
pub fn forget_filesystem(fs: &'static dyn FileSystem) {
    forget_where(fs, |_| true);
}

/// Whether a mapping, or a fault in flight, holds a set of `fs` whose inode
/// `test` holds for.
pub fn any_mapped(fs: &'static dyn FileSystem, test: impl Fn(InodeId) -> bool) -> bool {
    let sets = FILEMAP.lock();
    sets.iter().any(|entry| {
        entry.refs > 0
            && entry
                .fs
                .is_some_and(|mine| same_filesystem(mine, fs) && test(entry.inode))
    })
}

/// [`forget_filesystem`] for the sets of `fs` whose inode `test` holds for.
pub fn forget_where(fs: &'static dyn FileSystem, test: impl Fn(InodeId) -> bool) {
    for slot in 0..MAX_MAPPED_INODES {
        let held = {
            let mut sets = FILEMAP.lock();
            let entry = &mut sets[slot];
            let inode = entry.inode;
            let named = entry
                .fs
                .is_some_and(|mine| same_filesystem(mine, fs) && test(inode));
            (named && forget_set(entry)).then_some(inode)
        };
        if let Some(inode) = held {
            end_hold(fs, inode);
        }
    }
}

/// Free a set's frames and retire its slot. The generation bump is what makes
/// every outstanding [`FileMapRef`] for it resolve to a miss.
fn drop_set(entry: &mut PageSet) {
    entry.unindex();
    unpark(entry);
    // `PENDING` counts the sets carrying a flag, so clearing one here without
    // the matching decrement leaves the flusher's park predicate true forever.
    if entry.pending_release || entry.pending_flush {
        PENDING.fetch_sub(1, Ordering::Relaxed);
    }
    for pa in entry.pages.iter().filter_map(|slot| frame_of(*slot)) {
        // The set's own MetaSlot ref, claimed in `claim_unscrubbed_page`; with
        // no mapping left this is the last, so the frame returns to the buddy.
        release_owned_anon_page(pa);
    }
    entry.pages = KVec::new();
    entry.count_out(entry.populated);
    entry.fs = None;
    entry.dirtyable = false;
    entry.pending_release = false;
    entry.pending_flush = false;
    entry.forgotten = false;
    entry.charge.take();
    entry.owner = AccountId::NONE;
    entry.generation = entry.generation.wrapping_add(1);
}

/// Write one set's pages back and wait for the filesystem to take them.
///
/// A live set that owes nothing — a forgotten one, whose pages are
/// deliberately not written back — answers `Ok`; only a handle naming no set
/// at all is [`FileMapError::Stale`].
pub fn flush(map: FileMapRef) -> Result<(), FileMapError> {
    let set = SetName::by_ref(map).ok_or(FileMapError::Stale)?;
    let _io = io_lock(set.inode)?;
    if SetName::by_ref(map).is_none() {
        return Err(FileMapError::Stale);
    }
    match take_job(set) {
        Some(job) => write_back(&job),
        None => Ok(()),
    }
}

/// [`flush`] for every set naming `inode`, for `fsync`/`sync`.
pub fn flush_inode(fs: &'static dyn FileSystem, inode: InodeId) -> Result<(), FileMapError> {
    let _io = io_lock(inode)?;
    match SetName::find(fs, inode).and_then(take_job) {
        Some(job) => write_back(&job),
        None => Ok(()),
    }
}

/// Queue a writeback for `msync(MS_ASYNC)`; `false` if the handle names no set.
///
/// A forgotten set takes no queue entry: nothing would ever pick it up, and
/// the flusher's park predicate reads exactly that count.
pub fn queue_flush(map: FileMapRef) -> bool {
    let mut sets = FILEMAP.lock();
    let Some(entry) = resolve(sets.as_mut_slice(), map) else {
        return false;
    };
    if entry.forgotten {
        return true;
    }
    if !entry.pending_flush && !entry.pending_release {
        entry.pending_flush = true;
        PENDING.fetch_add(1, Ordering::Relaxed);
    }
    true
}

/// Sets owing writeback. Read by a writeback thread's wait predicate, which
/// must take no lock.
pub fn pending_count() -> usize {
    PENDING.load(Ordering::Relaxed)
}

/// One set's owed writeback, taken off the queue by whoever holds the inode's
/// stripe. It names no frame: each page is copied out under [`FILEMAP`], from
/// the set it names, for as long as that is still the same one.
struct WriteJob {
    set: SetName,
    dirtyable: bool,
    release: bool,
}

/// Take what the set in `slot` owes, clearing whatever queue entry it had. The
/// caller holds the inode's stripe, so nothing else writes this set back or
/// reads into it until the job is done.
///
/// `None` for a set recycled since it was named, and for a forgotten one: the
/// blocks its pages came from may already belong to something else.
fn take_job(set: SetName) -> Option<WriteJob> {
    let mut sets = FILEMAP.lock();
    let entry = &mut sets[set.slot];
    if !set.names(entry) || entry.forgotten {
        return None;
    }
    // Before the queue entry goes, or `drain_pending` sees neither.
    JOBS_TAKEN.fetch_add(1, Ordering::AcqRel);
    if entry.pending_release || entry.pending_flush {
        PENDING.fetch_sub(1, Ordering::Release);
    }
    let release = entry.pending_release && entry.refs == 0;
    entry.pending_flush = false;
    entry.pending_release = false;
    Some(WriteJob {
        set,
        dirtyable: entry.dirtyable && entry.populated > 0,
        release,
    })
}

impl Drop for WriteJob {
    fn drop(&mut self) {
        if JOBS_TAKEN.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _ = JOBS_DONE.wake_all();
        }
    }
}

/// The next set owing writeback. Its queue entry stays until its stripe is
/// held, so a wait cut short leaves the work queued.
fn next_queued() -> Option<SetName> {
    let sets = FILEMAP.lock();
    let slot = sets
        .iter()
        .position(|e| (e.pending_release || e.pending_flush) && !e.forgotten)?;
    SetName::of(sets.as_slice(), slot)
}

/// Write a job's pages out, then complete a queued release. One cut short, by a
/// kill of whoever wrote or for want of memory, is queued again: the filesystem
/// refused nothing, and the pages are the only copy of what was stored.
fn write_back(job: &WriteJob) -> Result<(), FileMapError> {
    let result = if job.dirtyable {
        write_pages(&job.set, u64::MAX)
    } else {
        Ok(())
    };
    if job.release {
        match result {
            Err(FileMapError::Interrupted | FileMapError::NoMemory) => requeue_release(job),
            _ => finish_release(job, result.is_ok()),
        }
    }
    result
}

fn requeue_release(job: &WriteJob) {
    let mut sets = FILEMAP.lock();
    let entry = &mut sets[job.set.slot];
    if !job.set.names(entry) || entry.refs != 0 || entry.forgotten || entry.pending_release {
        return;
    }
    if !core::mem::replace(&mut entry.pending_flush, false) {
        PENDING.fetch_add(1, Ordering::Relaxed);
    }
    entry.pending_release = true;
}

/// Pages one writeback request carries: a run this long goes to the file as
/// one write and one transaction, where a page at a time is a transaction each.
const WRITEBACK_BATCH_PAGES: usize = 64;

/// The staging of a writeback no allocation is to be had for: writing back is
/// how memory comes free, and a store lost to its shortage is lost for good.
static SPARE_STAGING: Mutex<[u8; PAGE_SIZE_USIZE]> = Mutex::new(
    [0; PAGE_SIZE_USIZE],
    lock_class!("FILEMAP_SPARE_STAGING", LOCK_LEVEL_RESOURCE),
);

/// The device-facing half, clamped to the file's current size and to `end`:
/// the last page of a mapping may extend past EOF, and writing all of it would
/// grow the file by whatever the zero-fill put there.
fn write_pages(set: &SetName, end: u64) -> Result<(), FileMapError> {
    let size = set.fs.stat(set.inode)?.size;
    let end = size.min(end);
    for pages in [WRITEBACK_BATCH_PAGES, 1] {
        if let Ok(mut staging) = KVec::<u8>::zeroed(pages * PAGE_SIZE_USIZE) {
            return write_runs(set, end, staging.as_mut_slice());
        }
    }
    let mut spare = SPARE_STAGING
        .lock()
        .map_err(|_| FileMapError::Interrupted)?;
    write_runs(set, end, spare.as_mut_slice())
}

/// Write each run of populated pages below `end`, `staging` at a time. A page
/// nobody faulted is skipped: the set never held its bytes.
fn write_runs(set: &SetName, end: u64, staging: &mut [u8]) -> Result<(), FileMapError> {
    let mut from = 0u64;
    while let Some(first) = next_populated(set, from) {
        let offset = first * PAGE_SIZE;
        if offset >= end {
            break;
        }
        let mut len = 0usize;
        from = first;
        for chunk in staging.chunks_mut(PAGE_SIZE_USIZE) {
            let left = end.saturating_sub(from * PAGE_SIZE);
            let take = usize::try_from(left).map_or(chunk.len(), |left| left.min(chunk.len()));
            if take == 0 || !copy_page_out(set, from, &mut chunk[..take]) {
                break;
            }
            len += take;
            from += 1;
        }
        let mut done = 0usize;
        while done < len {
            match set
                .fs
                .write(set.inode, offset + done as u64, &staging[done..len])
            {
                Ok(0) => return Err(FileMapError::Io),
                Ok(n) => done += n,
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

/// The first page at or past `from` the set holds.
fn next_populated(set: &SetName, from: u64) -> Option<u64> {
    let sets = FILEMAP.lock();
    let entry = set.keyed(sets.as_slice())?;
    let skip = usize::try_from(from.saturating_sub(entry.first_page)).ok()?;
    let at = entry
        .pages
        .get(skip..)?
        .iter()
        .position(|slot| slot.frame().is_some())?;
    Some(entry.first_page + (skip + at) as u64)
}

/// Copy the head of one page of the set; `false` when it holds none.
fn copy_page_out(set: &SetName, page: u64, out: &mut [u8]) -> bool {
    let sets = FILEMAP.lock();
    set.keyed(sets.as_slice())
        .and_then(|entry| entry.frame_at(page))
        .and_then(|pa| pa.try_to_virt())
        .is_some_and(|virt| slopos_ostd::mm::hhdm_bytes::read_bytes(virt, 0, out))
}

/// The last mapping is gone and the writeback is out: keep the pages as an
/// idle cache of the file, or free the slot if there is nothing to keep — or
/// if the writeback failed, since the pages then hold bytes the filesystem
/// never took and a cache of them would answer reads with what it lost. The
/// inode's hold ends with it.
fn finish_release(job: &WriteJob, written: bool) {
    let held = {
        let mut sets = FILEMAP.lock();
        let entry = &mut sets[job.set.slot];
        if !job.set.names(entry) || entry.refs != 0 || entry.is_idle() {
            return;
        }
        let held = core::mem::replace(&mut entry.held, false);
        if entry.populated == 0 || entry.forgotten || !written {
            drop_set(entry);
        } else {
            park_set(entry);
        }
        held
    };
    if held {
        end_hold(job.set.fs, job.set.inode);
    }
}

/// Complete every queued writeback and frame free; `false` when one was cut
/// short and is still queued.
///
/// Blocks and reaches the filesystem, so the caller must be able to sleep and
/// hold no filesystem lock.
pub fn drain_pending() -> bool {
    while PENDING.load(Ordering::Acquire) != 0 {
        let Some(set) = next_queued() else {
            break;
        };
        if !run_job(set) {
            return false;
        }
    }
    if JOBS_TAKEN.load(Ordering::Acquire) == 0 {
        return true;
    }
    match JOBS_DONE.wait_event(|| JOBS_TAKEN.load(Ordering::Acquire) == 0) {
        Ok(()) => {}
        // A dying caller is owed nothing more; the jobs finish without it.
        Err(WaitAbort::Killed) => {}
        // No task to park means no other task holds a job either.
        Err(WaitAbort::NoRuntime | WaitAbort::Interrupted | WaitAbort::Timeout) => {}
    }
    true
}

/// Write back every set, queued or live, and complete the queued frees — the
/// scope `sync(2)` and shutdown need, where a mapped page that never reached
/// the filesystem would be lost while the image was marked clean.
pub fn flush_all() {
    for slot in 0..MAX_MAPPED_INODES {
        let set = SetName::of(FILEMAP.lock().as_slice(), slot);
        if let Some(set) = set
            && !run_job(set)
        {
            return;
        }
    }
}

/// Write one set back under its file's stripe; `false`, with the set still
/// queued, if the wait for the stripe or the write itself was cut short.
///
/// The bytes are lost when the filesystem refuses them; re-queueing would spin
/// against one that refuses every write.
fn run_job(set: SetName) -> bool {
    let Ok(_io) = io_lock(set.inode) else {
        return false;
    };
    if let Some(job) = take_job(set)
        && let Err(e) = write_back(&job)
    {
        klog_info!("filemap: writeback of inode {} failed: {:?}", set.inode, e);
        return !matches!(e, FileMapError::Interrupted | FileMapError::NoMemory);
    }
    true
}

/// What a page set holds around a file offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// The set holds this offset; it is the authority for the bytes there.
    Here,
    /// Nothing here, and possibly a page at this higher offset, so a chunk
    /// starting below must be cut there rather than run into it.
    Above(u64),
    /// Nothing here or above: the filesystem answers the whole chunk.
    Absent,
}

/// Where the page set for `(fs, inode)` stands relative to `offset`.
///
/// One lookup for both questions the `read(2)` hook asks, on the path every
/// regular-file chunk takes: an unmapped file pays one bounded scan under a
/// spinlock and no filesystem call.
///
/// An unfaulted page answers [`Coverage::Above`] the next page boundary rather
/// than scanning for the next populated one: the filesystem serves that page
/// and the caller asks again, which is O(1) per chunk however sparse the set.
pub fn coverage_at(fs: &'static dyn FileSystem, inode: InodeId, offset: u64) -> Coverage {
    let sets = FILEMAP.lock();
    let Some(slot) = find_set(sets.as_slice(), fs, inode) else {
        return Coverage::Absent;
    };
    let entry = &sets[slot];
    if entry.populated == 0 {
        return Coverage::Absent;
    }
    if page_cursor(entry, offset).is_some() {
        return Coverage::Here;
    }
    let page = offset / PAGE_SIZE;
    if page < entry.first_page {
        Coverage::Above(entry.first_page * PAGE_SIZE)
    } else if page < entry.extent_end() {
        Coverage::Above((page + 1) * PAGE_SIZE)
    } else {
        Coverage::Absent
    }
}

/// Does the set hold `offset` itself?
pub fn covers_offset(fs: &'static dyn FileSystem, inode: InodeId, offset: u64) -> bool {
    coverage_at(fs, inode, offset) == Coverage::Here
}

/// Serve a `read(2)` from the page set, when it covers `offset`.
///
/// `None` means the caller must read the filesystem instead. A short answer is
/// the end of the covered range, not EOF. `buf` must already be clipped to the
/// file's length: the set holds whole pages, whose tail past EOF is zero-fill.
pub fn read_through(
    fs: &'static dyn FileSystem,
    inode: InodeId,
    offset: u64,
    buf: &mut [u8],
) -> Option<usize> {
    if buf.is_empty() {
        return None;
    }
    let mut sets = FILEMAP.lock();
    let slot = find_set(sets.as_slice(), fs, inode)?;
    let entry = &mut sets[slot];
    let (mut idx, mut page_off) = page_cursor(entry, offset)?;
    let mut done = 0usize;
    while done < buf.len() && idx < entry.pages.len() {
        let Some(pa) = frame_of(entry.pages[idx]) else {
            break;
        };
        entry.pages[idx] = entry.pages[idx].seen();
        let take = (PAGE_SIZE_USIZE - page_off).min(buf.len() - done);
        let virt = pa.try_to_virt()?;
        if !slopos_ostd::mm::hhdm_bytes::read_bytes(virt, page_off, &mut buf[done..done + take]) {
            break;
        }
        done += take;
        idx += 1;
        page_off = 0;
    }
    (done > 0).then_some(done)
}

/// `(index into `pages`, byte offset in that page)` for a file offset the set
/// holds a frame for.
fn page_cursor(entry: &PageSet, offset: u64) -> Option<(usize, usize)> {
    let idx = entry.index_of(offset / PAGE_SIZE)?;
    entry.pages[idx].frame()?;
    Some((idx, (offset % PAGE_SIZE) as usize))
}

struct FileMapHook;

static FILEMAP_HOOK: FileMapHook = FileMapHook;

impl FileMapOps for FileMapHook {
    fn retain(&self, map: FileMapRef, pages: u32, writable: bool, holder: AccountId) -> bool {
        retain(map, pages, writable, holder)
    }

    fn release(&self, map: FileMapRef, pages: u32) {
        release(map, pages);
    }

    fn drain(&self) {
        drain_pending();
    }

    fn fault_page(
        &self,
        map: FileMapRef,
        page_index: u64,
        how: HowFaulted,
    ) -> Result<FaultedPage, FilePageError> {
        fault_page_how(map, page_index, how).map_err(|e| match e {
            FileMapError::Interrupted => FilePageError::Interrupted,
            FileMapError::NoMemory => FilePageError::NoMemory,
            FileMapError::Full => FilePageError::Full,
            e => FilePageError::Refused(e.to_errno()),
        })
    }

    fn make_room(&self, room: Room, wait_ms: u64) -> Made {
        reclaim::make_room(room, wait_ms)
    }

    fn resident(&self, map: FileMapRef, first_page: u64, out: &mut [Option<UFrame>]) {
        resident_in_set(map, first_page, out);
    }
}

/// The registry, for `mm` to call on unmap, fork, fault and teardown.
pub fn filemap_ops() -> &'static dyn FileMapOps {
    &FILEMAP_HOOK
}

/// Page sets a mapping holds or a writeback owes, for tests and diagnostics.
/// Idle sets are a cache and not counted.
pub fn mapped_inode_count() -> usize {
    FILEMAP
        .lock()
        .iter()
        .filter(|e| e.fs.is_some() && !e.is_idle())
        .count()
}

/// Frames live sets hold; reserved-but-unfaulted pages and idle caches are not
/// among them.
pub fn populated_page_count() -> u32 {
    FILEMAP
        .lock()
        .iter()
        .filter(|e| !e.is_idle())
        .fold(0u32, |acc, e| acc.saturating_add(e.populated))
}

/// Pages that are only lent: every one [`reclaim`] may take back.
pub fn clean_page_count() -> u32 {
    clean_pages()
}

/// Pages idle sets hold as a cache of their files.
pub fn idle_page_count() -> u32 {
    IDLE_PAGES.load(Ordering::Relaxed)
}

/// Drop every idle set's pages. A test that measures frames or slots from a
/// known state starts here.
pub fn drop_idle_sets() -> u32 {
    let mut sets = FILEMAP.lock();
    evict_idle(sets.as_mut_slice(), u32::MAX)
}

struct FileMapReclaim;

impl slopos_ostd::mm::reclaim::Reclaimable for FileMapReclaim {
    fn name(&self) -> &'static str {
        "filemap-idle"
    }

    fn reclaimable_pages(&self) -> u32 {
        IDLE_PAGES.load(Ordering::Relaxed)
    }

    fn reclaim(&self, want: u32) -> u32 {
        match FILEMAP.try_lock() {
            Some(mut sets) => evict_idle(sets.as_mut_slice(), want),
            None => 0,
        }
    }
}

static FILEMAP_RECLAIM: FileMapReclaim = FileMapReclaim;

pub fn register_reclaim(token: &slopos_ostd::sync::BspToken<'_>) {
    slopos_ostd::mm::reclaim::register(token, &FILEMAP_RECLAIM);
}
