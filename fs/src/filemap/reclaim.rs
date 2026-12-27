//! `reclaimd`: taking back file pages nobody uses.
//!
//! Two steps that never run as one. **Trim** goes through the processes: a page
//! used since the last look is rested, any other is taken from the process, and
//! the leaf's reference with it. **Free** goes through the sets: a page whose
//! only reference is the set's own is in no page table. Unused for its laps, it
//! turns *quiet* and joins a batch, and is freed once every CPU has flushed
//! since and nobody has looked it up meanwhile. Freed any sooner, a CPU could
//! read the old frame after a `write(2)` has put newer bytes in another.
//!
//! Which page goes is [`slopos_reclaim_core::page`]'s to say. This thread waits
//! for nobody: it passes over a process whose address space is in use, does no
//! I/O, and holds no lock while an epoch closes. Its buffers are made as it
//! starts, since there is no memory to be had when it is needed.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use slopos_mm::filemap_hook::{Made, Room};
use slopos_mm::mmu::quiesce;
use slopos_mm::process_vm::{AgedPage, TRIM_SPAN_PAGES, TrimCursor, trim_file_pages};
use slopos_ostd::mm::frame::{AnonymousMeta, reference_count_at, release_owned_anon_page};
use slopos_ostd::mm::uframe::UFrame;
use slopos_ostd::sync::kernel_io_task::{KernelIoStop, KernelIoToken, KthreadWait};
use slopos_ostd::sync::{InitFlag, LOCK_LEVEL_RESOURCE, WaitAbort, WaitQueue};
use slopos_ostd::{KVec, klog_info, lock_class};
use slopos_reclaim_core::page::{BATCHES, Lap, Stamp, Verdict};
use slopos_reclaim_core::pressure::EmptyLaps;

use super::{
    EVICTIONS, FILEMAP, MAX_MAPPED_INODES, PageSet, clean_pages, drop_set, frame_of,
    max_mapped_pages, resolve,
};
use slopos_mm::vma_region::FileMapRef;

/// Pages that wait for one epoch together.
const BATCH_PAGES: usize = 4096;

/// Page slots one hold of [`FILEMAP`] looks at, with interrupts off.
const HOLD_SLOTS: usize = 512;

/// Sets one hold steps over, most of them free.
const HOLD_SETS: usize = 256;

/// Frames that let a waiter for one go on: more than one fault takes.
const FRAMES_WANTED: u32 = 256;

/// How long the thread naps for an epoch to close: ticks close them.
const EPOCH_NAP_MS: u64 = 5;

/// The longest nap while pages could go but none does.
const IDLE_NAP_MS: u64 = 1_000;

static STOP: KernelIoStop = KernelIoStop::new(
    "reclaimd",
    lock_class!("RECLAIMD_STOP.waiters", LOCK_LEVEL_RESOURCE),
);
static STARTED: InitFlag = InitFlag::new();

/// Tasks waiting for file pages to go, and for frames.
static WANT_PAGES: AtomicU32 = AtomicU32::new(0);
static WANT_FRAMES: AtomicU32 = AtomicU32::new(0);
static WAITERS: WaitQueue = WaitQueue::new(lock_class!("RECLAIM_WAITERS", LOCK_LEVEL_RESOURCE));

/// Pages freed since boot.
static FREED: AtomicU64 = AtomicU64::new(0);

/// The last laps met nothing that could go.
static NOTHING_LEFT: AtomicBool = AtomicBool::new(false);

/// The thread is parked and wants a wake once pages near their share.
static PARKED: AtomicBool = AtomicBool::new(false);

/// Set by a test that counts pages itself.
#[cfg(feature = "tests")]
static HELD_FOR_TEST: AtomicBool = AtomicBool::new(false);

fn is_held() -> bool {
    #[cfg(feature = "tests")]
    return HELD_FOR_TEST.load(Ordering::Relaxed);
    #[cfg(not(feature = "tests"))]
    false
}

/// Keep the thread off the sets, for a test that sets a ceiling below what they
/// hold or counts what they hold.
#[cfg(feature = "tests")]
pub(crate) fn hold_for_test(held: bool) {
    HELD_FOR_TEST.store(held, Ordering::Relaxed);
}

/// Start the thread. Boot, once tasks can be spawned. Without it a full share
/// is gone over instead of waited for.
pub fn start() {
    if STARTED.init_once() && slopos_ostd::spawn_kernel_io!(&STOP, reclaimd).is_err() {
        STARTED.reset();
        klog_info!("filemap: no reclaimd; file pages will fill memory unbounded");
    }
}

pub(crate) fn stop() {
    STOP.request();
}

/// Above this the thread works ahead of the waiters, down to [`low_water`].
fn high_water() -> u32 {
    let ceiling = max_mapped_pages();
    ceiling - ceiling / 16
}

fn low_water() -> u32 {
    let ceiling = max_mapped_pages();
    ceiling - ceiling / 8
}

/// After a page went in: wake the thread if they near their share.
pub(super) fn nudge() {
    if clean_pages() >= high_water() && PARKED.swap(false, Ordering::AcqRel) {
        STOP.wake_for_work();
    }
}

fn has_frames() -> bool {
    slopos_mm::page_alloc::get_page_allocator_stats().free >= FRAMES_WANTED
}

fn has_file_pages() -> bool {
    clean_pages() < max_mapped_pages()
}

fn has_waiters() -> bool {
    WANT_PAGES.load(Ordering::Acquire) != 0 || WANT_FRAMES.load(Ordering::Acquire) != 0
}

/// Whether somebody waits for what is not there yet.
fn is_short() -> bool {
    (WANT_PAGES.load(Ordering::Acquire) != 0 && !has_file_pages())
        || (WANT_FRAMES.load(Ordering::Acquire) != 0 && !has_frames())
}

/// Ask for room and wait up to `wait_ms` for it.
pub(super) fn make_room(room: Room, wait_ms: u64) -> Made {
    if !STARTED.is_set() || is_held() || !quiesce::is_active() {
        return Made::Nothing;
    }
    let (want, there): (&AtomicU32, fn() -> bool) = match room {
        Room::FilePages => (&WANT_PAGES, has_file_pages),
        Room::Frames => (&WANT_FRAMES, has_frames),
    };
    if clean_pages() == 0 {
        return if there() { Made::Room } else { Made::Nothing };
    }
    let freed = FREED.load(Ordering::Relaxed);
    NOTHING_LEFT.store(false, Ordering::Relaxed);
    want.fetch_add(1, Ordering::AcqRel);
    STOP.wake_for_work();
    let waited = WAITERS.wait_event_timeout(
        || {
            there()
                || FREED.load(Ordering::Relaxed) != freed
                || NOTHING_LEFT.load(Ordering::Acquire)
        },
        wait_ms,
    );
    want.fetch_sub(1, Ordering::AcqRel);
    match waited {
        Err(WaitAbort::Killed) => Made::Killed,
        Err(WaitAbort::NoRuntime) => Made::Nothing,
        _ if there() || FREED.load(Ordering::Relaxed) != freed => Made::Room,
        _ if NOTHING_LEFT.load(Ordering::Acquire) => Made::Nothing,
        _ => Made::Waiting,
    }
}

/// One quiet page.
#[derive(Clone, Copy)]
struct Quiet {
    map: FileMapRef,
    page: u64,
}

/// Pages that turned quiet together, and the epoch they did it in, read after
/// the last of them was counted.
struct Batch {
    pages: KVec<Quiet>,
    epoch: u64,
    waits: bool,
}

/// What a lap over the sets met.
#[derive(Clone, Copy, Default)]
struct Met {
    /// Pages that turned quiet, or lost some of their age on the way.
    moved: u32,
    /// Code in use, which a [`Lap::Normal`] leaves.
    spared: u32,
}

struct Reclaimer {
    batches: [Batch; BATCHES],
    seen: KVec<AgedPage>,
    taken: KVec<UFrame<AnonymousMeta>>,
    /// The clock hand: the next page slot of the next set.
    set: usize,
    page: usize,
    lap: Lap,
    laps: EmptyLaps,
    /// The last trim's epoch. A bit cleared without a flush may not be set again
    /// by a CPU that still caches the page, so no page is judged twice before
    /// every CPU has flushed.
    trimmed_at: Option<u64>,
}

impl Reclaimer {
    fn new() -> Option<Self> {
        let batch = || {
            Some(Batch {
                pages: KVec::with_capacity(BATCH_PAGES).ok()?,
                epoch: 0,
                waits: false,
            })
        };
        Some(Self {
            batches: [batch()?, batch()?, batch()?, batch()?],
            seen: KVec::with_capacity(TRIM_SPAN_PAGES).ok()?,
            taken: KVec::with_capacity(TRIM_SPAN_PAGES).ok()?,
            set: 0,
            page: 0,
            lap: Lap::Normal,
            laps: EmptyLaps::default(),
            trimmed_at: None,
        })
    }

    fn waits(&self) -> bool {
        self.batches.iter().any(|batch| batch.waits)
    }

    /// Free the batches every CPU has flushed since.
    fn free_ripe(&mut self) -> u32 {
        let mut freed = 0;
        for (id, batch) in self.batches.iter_mut().enumerate() {
            if !batch.waits || !quiesce::all_acked_after(batch.epoch) {
                continue;
            }
            for held in batch.pages.as_slice().chunks(HOLD_SLOTS / 4) {
                freed += free_quiet(id, held);
            }
            batch.pages.clear();
            batch.waits = false;
        }
        freed
    }

    /// Look at every process once. Answers whether another round may find more:
    /// it took a page, or passed over a process that was busy. A page that was
    /// only rested says nothing: one in use all the time is rested every time.
    fn trim(&mut self) -> bool {
        let mut at = TrimCursor::default();
        let mut more = false;
        while trim_file_pages(&mut at, &mut self.seen, &mut self.taken) {
            more |= !self.taken.is_empty();
            note_seen(self.seen.as_slice());
            self.seen.clear();
            // The leaves' references, and with them who maps the pages.
            self.taken.clear();
        }
        self.trimmed_at = Some(quiesce::current_epoch());
        more || at.passed_over()
    }

    fn may_trim(&self) -> bool {
        self.trimmed_at.is_none_or(quiesce::all_acked_after)
    }

    /// Take the hand once round the sets, filling a free batch with the pages
    /// that go. `None` when no batch is free.
    fn sweep(&mut self) -> Option<Met> {
        let id = self.batches.iter().position(|batch| !batch.waits)?;
        let mut met = Met::default();
        let (from_set, from_page) = (self.set, self.page);
        let mut rounded = false;
        while self.batches[id].pages.len() < BATCH_PAGES - HOLD_SLOTS {
            let before = self.set;
            self.sweep_hold(id, &mut met);
            // The hold that reaches the last set stops at the first, so a start
            // inside it is never met again: the second wrap ends the lap too.
            let wrapped = self.set < before;
            let past_start = (self.set, self.page) >= (from_set, from_page);
            if (rounded && wrapped) || ((rounded || wrapped) && past_start) {
                break;
            }
            rounded |= wrapped;
        }
        let batch = &mut self.batches[id];
        if !batch.pages.is_empty() {
            batch.epoch = quiesce::current_epoch();
            batch.waits = true;
        }
        Some(met)
    }

    fn sweep_hold(&mut self, id: usize, met: &mut Met) {
        let mut sets = FILEMAP.lock();
        let mut slots = HOLD_SLOTS;
        for _ in 0..HOLD_SETS {
            let entry = &mut sets[self.set];
            let queue = &mut self.batches[id].pages;
            while gives_back(entry) && self.page < entry.pages.len() {
                if slots == 0 {
                    return;
                }
                slots -= 1;
                look_at(entry, self.set, self.page, id, self.lap, queue, met);
                self.page += 1;
            }
            self.page = 0;
            self.set = (self.set + 1) % MAX_MAPPED_INODES;
            if self.set == 0 {
                return;
            }
        }
    }

    /// Judge a lap: whether anything is left, and how picky the next one is.
    fn end_lap(&mut self, more: bool, met: Met) {
        let something = more || met.moved != 0 || self.waits();
        let nothing = self
            .laps
            .lap(something || met.spared != 0, quiesce::current_epoch());
        self.lap = if !something && met.spared != 0 {
            Lap::Desperate
        } else {
            Lap::Normal
        };
        if nothing {
            // The next shortage takes two laps of its own.
            self.laps = EmptyLaps::default();
            NOTHING_LEFT.store(true, Ordering::Release);
            let _ = WAITERS.wake_all();
        }
    }

    /// One round of whatever can be done now. Answers whether anything moved.
    fn round(&mut self) -> bool {
        let freed = self.free_ripe();
        if freed != 0 {
            FREED.fetch_add(u64::from(freed), Ordering::Relaxed);
            let _ = WAITERS.wake_all();
        }
        // For the batches that wait, and for a lap that meets nothing, which
        // needs two epochs to say so.
        quiesce::request_advance();
        if !wanted() || !self.may_trim() {
            return freed != 0;
        }
        // What was just freed is still on its way through the allocator.
        let more = self.trim() || freed != 0;
        match self.sweep() {
            Some(met) => {
                self.end_lap(more, met);
                freed != 0 || met.moved != 0
            }
            None => freed != 0,
        }
    }
}

/// Whether the hand may take pages from this set: one that can read them again,
/// and owes no writeback that would look for them.
fn gives_back(entry: &PageSet) -> bool {
    entry.fs.is_some()
        && entry.populated != 0
        && !entry.keeps_pages()
        && !entry.pending_release
        && !entry.pending_flush
}

/// The hand meets one page slot.
fn look_at(
    entry: &mut PageSet,
    set: usize,
    idx: usize,
    batch: usize,
    lap: Lap,
    queue: &mut KVec<Quiet>,
    met: &mut Met,
) {
    let slot = entry.pages[idx];
    let Some(pa) = frame_of(slot) else {
        return;
    };
    // Mapped, or held by a fault or a pin: the trim's to see to. Quiet already:
    // it waits.
    if slot.is_quiet() || reference_count_at(pa) != 1 {
        return;
    }
    match slot.meet(false, lap) {
        Verdict::Keep(next) if next == slot => met.spared += 1,
        Verdict::Keep(next) => {
            entry.pages[idx] = next;
            met.moved += 1;
        }
        Verdict::Go => {
            let quiet = Quiet {
                map: super::ref_for(set, entry.generation),
                page: entry.first_page + idx as u64,
            };
            // Under capacity: the caller stops a hold's worth before the end.
            if queue.push(quiet).is_ok() {
                entry.pages[idx] = slot.quieted(batch);
                met.moved += 1;
            }
        }
    }
}

/// Tell the sets which of their pages the trim found used.
fn note_seen(pages: &[AgedPage]) {
    let mut sets = FILEMAP.lock();
    for seen in pages.iter().filter(|seen| seen.used) {
        if let Some(entry) = resolve(sets.as_mut_slice(), seen.map)
            && let Some(idx) = entry.index_of(seen.page)
        {
            entry.pages[idx] = entry.pages[idx].seen();
        }
    }
}

/// Free the pages of batch `id` that stayed quiet and unmapped; the others wait
/// for the hand again.
fn free_quiet(id: usize, pages: &[Quiet]) -> u32 {
    let mut sets = FILEMAP.lock();
    let mut freed = 0;
    for quiet in pages {
        let Some(entry) = resolve(sets.as_mut_slice(), quiet.map) else {
            continue;
        };
        let Some(idx) = entry.index_of(quiet.page) else {
            continue;
        };
        let slot = entry.pages[idx];
        let Some(pa) = frame_of(slot).filter(|_| slot.waits_in(id)) else {
            continue;
        };
        if !gives_back(entry) || reference_count_at(pa) != 1 {
            entry.pages[idx] = slot.found();
            continue;
        }
        let now = EVICTIONS.fetch_add(1, Ordering::Relaxed);
        entry.pages[idx] = slot.evict(Stamp::new(now));
        entry.count_out(1);
        release_owned_anon_page(pa);
        freed += 1;
        // A cache of a file with nothing in it is only a slot taken.
        if entry.is_idle() && entry.populated == 0 {
            drop_set(entry);
        }
    }
    freed
}

/// Whether anybody waits, or pages are above where the thread works ahead to.
fn wanted() -> bool {
    is_short() || clean_pages() > low_water()
}

fn reclaimd(token: KernelIoToken<'static>) {
    let Some(mut reclaimer) = Reclaimer::new() else {
        klog_info!("filemap: reclaimd found no memory to start with");
        STARTED.reset();
        STOP.note_exited();
        return;
    };
    let mut nap = EPOCH_NAP_MS;
    loop {
        // Room may have come from elsewhere: a process ended, a cache dropped.
        if has_waiters() && !is_short() {
            let _ = WAITERS.wake_all();
        }
        let waited = if is_held() || !(wanted() || reclaimer.waits()) {
            PARKED.store(true, Ordering::Release);
            token.park(&STOP, || {
                !is_held() && (is_short() || clean_pages() >= high_water())
            })
        } else {
            let patient = nap > EPOCH_NAP_MS;
            token.park_timeout(&STOP, || patient && is_short(), nap)
        };
        if waited == KthreadWait::Stop {
            STARTED.reset();
            NOTHING_LEFT.store(true, Ordering::Release);
            let _ = WAITERS.wake_all();
            STOP.note_exited();
            return;
        }
        if is_held() {
            continue;
        }
        let moved = reclaimer.round();
        // Everything is in use and nobody waits: look less and less often.
        nap = if moved || is_short() || reclaimer.waits() {
            EPOCH_NAP_MS
        } else {
            (nap * 2).min(IDLE_NAP_MS)
        };
    }
}

/// Pages freed since boot, for tests and diagnostics.
pub fn freed_pages() -> u64 {
    FREED.load(Ordering::Relaxed)
}
