//! Who waits for memory, since when, and how much of their time it costs them.
//!
//! The arithmetic is [`slopos_reclaim_core::pressure`]'s; this keeps the state
//! it runs on, for the tasks that lost time lately.

use slopos_ostd::lock_class;
use slopos_ostd::sync::{LOCK_LEVEL_RESOURCE, SpinLock};
pub use slopos_reclaim_core::pressure::waited_too_long;
use slopos_reclaim_core::pressure::{TaskLoss, Thrashing};

/// Tasks remembered at once. The one that lost time longest ago is forgotten
/// for a new one, which starts from nothing.
const TASKS: usize = 512;

/// A task refused again this soon after its last wait is still in the same
/// shortage: its five seconds go on.
const SAME_SHORTAGE_MS: u64 = 1_000;

#[derive(Clone, Copy)]
struct Waiter {
    task_id: u32,
    /// The address it wants a page for: one it has got ends the shortage.
    page: u64,
    /// First refused at, in the shortage in progress.
    since_ms: u64,
    last_ms: u64,
    loss: TaskLoss,
}

struct Pressure {
    thrashing: Thrashing,
    waiters: [Option<Waiter>; TASKS],
}

static PRESSURE: SpinLock<Pressure> = SpinLock::new(
    Pressure {
        thrashing: Thrashing::new(),
        waiters: [None; TASKS],
    },
    lock_class!("MEMORY_PRESSURE", LOCK_LEVEL_RESOURCE),
);

impl Pressure {
    fn waiter(&mut self, task_id: u32, now_ms: u64) -> &mut Waiter {
        let slot = self
            .waiters
            .iter()
            .position(|w| w.is_some_and(|w| w.task_id == task_id))
            .unwrap_or_else(|| {
                let oldest = self
                    .waiters
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, w)| w.map_or(0, |w| w.last_ms + 1));
                oldest.map_or(0, |(slot, _)| slot)
            });
        let entry = &mut self.waiters[slot];
        if entry.is_none_or(|w| w.task_id != task_id) {
            *entry = None;
        }
        entry.get_or_insert(Waiter {
            task_id,
            page: 0,
            since_ms: now_ms,
            last_ms: now_ms,
            loss: TaskLoss::default(),
        })
    }
}

/// A task was refused the page at `page` at `now_ms`. Answers whether it has
/// waited its share for it already, from the first refusal on. One that gets its
/// pages, however slowly, never has.
pub fn refused(task_id: u32, page: u64, now_ms: u64) -> bool {
    let mut state = PRESSURE.lock();
    let waiter = state.waiter(task_id, now_ms);
    if waiter.page != page || now_ms.saturating_sub(waiter.last_ms) > SAME_SHORTAGE_MS {
        waiter.page = page;
        waiter.since_ms = now_ms;
    }
    waiter.last_ms = now_ms;
    waited_too_long(waiter.since_ms, now_ms)
}

/// A task spent `[from_ms, to_ms)` waiting for memory, or bringing back a page
/// that keeps going. Answers whether the machine does little else.
pub fn lost(task_id: u32, from_ms: u64, to_ms: u64) -> bool {
    let mut state = PRESSURE.lock();
    let mut waiter = *state.waiter(task_id, from_ms);
    waiter.last_ms = to_ms;
    state.thrashing.lost(&mut waiter.loss, from_ms, to_ms);
    *state.waiter(task_id, to_ms) = waiter;
    state.thrashing.is_thrashing(to_ms)
}

/// A process was ended for its memory, which comes back only after a while:
/// everybody's windows and waits start again, or one shortage takes two.
pub fn relieved(now_ms: u64) {
    let mut state = PRESSURE.lock();
    state.thrashing.restart(now_ms);
    state.waiters = [None; TASKS];
}
