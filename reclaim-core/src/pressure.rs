//! When memory is out: nothing left to take, a task that has waited too long, or
//! tasks that spend their time bringing the same pages back.

/// The longest a task waits for a page before it stops waiting and decides.
pub const WAIT_LIMIT_MS: u64 = 5_000;

/// How long one thrashing window is.
pub const WINDOW_MS: u64 = 4_000;

/// The share of its time, in percent, a task may lose to memory.
const LOST_LIMIT_PCT: u64 = 60;

/// Whether a task that was first refused at `since` has waited its share. From
/// the first refusal, through every wake: what was busy did not come.
pub fn waited_too_long(since_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(since_ms) >= WAIT_LIMIT_MS
}

/// Laps of the clock hand that met nothing to trim, free or wait for.
///
/// Two of them, two closed epochs apart: a page some CPU may still read is
/// neither free nor waited for within one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EmptyLaps {
    first_at: Option<u64>,
}

impl EmptyLaps {
    /// A lap ended at `epoch`. Answers whether nothing is left.
    pub fn lap(&mut self, met_something: bool, epoch: u64) -> bool {
        if met_something {
            self.first_at = None;
            return false;
        }
        let first = *self.first_at.get_or_insert(epoch);
        epoch >= first.saturating_add(2)
    }
}

/// The time tasks lost to memory in one window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Lost {
    ms: u64,
    tasks: u64,
}

impl Lost {
    /// Over the limit, among the tasks that lost any: seven busy ones do not
    /// hide the one that is stuck.
    fn too_much(self) -> bool {
        self.tasks != 0 && self.ms * 100 > self.tasks * WINDOW_MS * LOST_LIMIT_PCT
    }
}

/// Whether the machine only brings the same pages back: two windows, one after
/// the other, over the limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Thrashing {
    /// Which window `now` counts, from the clock's zero.
    window: u64,
    now: Lost,
    last_over: bool,
}

/// What one task has lost in the window it last lost time in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskLoss {
    window: u64,
    ms: u64,
}

impl Thrashing {
    pub const fn new() -> Self {
        Self {
            window: 0,
            now: Lost { ms: 0, tasks: 0 },
            last_over: false,
        }
    }

    /// `task` lost `[from_ms, to_ms)`. Time before the window in progress is
    /// dropped, not moved into it: a task counts for what it lost in a window
    /// and never for more than the window is long. So a wait is reported in
    /// slices, not once at its end.
    pub fn lost(&mut self, task: &mut TaskLoss, from_ms: u64, to_ms: u64) {
        self.advance(to_ms);
        let ms = to_ms.saturating_sub(from_ms.max(self.window * WINDOW_MS));
        if ms == 0 {
            return;
        }
        if task.window != self.window {
            *task = TaskLoss {
                window: self.window,
                ms: 0,
            };
        }
        if task.ms == 0 {
            self.now.tasks += 1;
        }
        task.ms += ms;
        self.now.ms += ms;
    }

    /// Whether the last window that ended, and the one before it, were over.
    pub fn is_thrashing(&mut self, now_ms: u64) -> bool {
        self.advance(now_ms);
        self.last_over && self.now.too_much()
    }

    /// Start over: a process was ended for it, and its memory comes back only
    /// after a while.
    pub fn restart(&mut self, now_ms: u64) {
        *self = Self {
            window: now_ms / WINDOW_MS,
            ..Self::new()
        };
    }

    fn advance(&mut self, now_ms: u64) {
        let window = now_ms / WINDOW_MS;
        if window <= self.window {
            return;
        }
        // A window nobody lost time in lies between: the chain is broken.
        self.last_over = window == self.window + 1 && self.now.too_much();
        self.window = window;
        self.now = Lost::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_counts_from_its_first_refusal() {
        assert!(!waited_too_long(100, 5_099));
        assert!(waited_too_long(100, 5_100));
        assert!(!waited_too_long(100, 50));
    }

    #[test]
    fn nothing_left_needs_two_laps_two_epochs_apart() {
        let mut laps = EmptyLaps::default();
        assert!(!laps.lap(false, 7));
        assert!(!laps.lap(false, 8));
        assert!(laps.lap(false, 9));
        assert!(!laps.lap(true, 10));
        assert!(!laps.lap(false, 12));
    }

    /// One task that loses `pct` of each of `windows` windows.
    fn runs(pct: u64, windows: u64) -> bool {
        let (mut state, mut task) = (Thrashing::new(), TaskLoss::default());
        let mut found = false;
        for window in 1..=windows {
            let start = window * WINDOW_MS;
            for step in 0..40 {
                let at = start + step * 100;
                state.lost(&mut task, at, at + pct);
                found |= state.is_thrashing(at + 99);
            }
        }
        found
    }

    #[test]
    fn a_stuck_task_is_thrashing_and_a_slow_one_is_not() {
        assert!(runs(90, 2));
        assert!(!runs(90, 1));
        assert!(!runs(50, 20));
    }

    #[test]
    fn a_task_that_loses_little_does_not_hide_behind_or_accuse_another() {
        let mut state = Thrashing::new();
        let (mut stuck, mut busy) = (TaskLoss::default(), TaskLoss::default());
        for window in 1..=2 {
            let start = window * WINDOW_MS;
            state.lost(&mut stuck, start, start + 3_900);
            state.lost(&mut busy, start + 3_900, start + 3_910);
        }
        // Two tasks, 49 % of their time: the busy one lost some.
        assert!(!state.is_thrashing(2 * WINDOW_MS + 3_950));
    }

    #[test]
    fn a_quiet_window_between_breaks_the_chain() {
        let (mut state, mut task) = (Thrashing::new(), TaskLoss::default());
        state.lost(&mut task, WINDOW_MS, 2 * WINDOW_MS - 1);
        state.lost(&mut task, 3 * WINDOW_MS, 4 * WINDOW_MS - 1);
        assert!(!state.is_thrashing(4 * WINDOW_MS - 1));
    }

    #[test]
    fn a_long_loss_counts_once_per_window() {
        let (mut state, mut task) = (Thrashing::new(), TaskLoss::default());
        // Reported at its end, twenty seconds after it began.
        state.lost(&mut task, WINDOW_MS, 6 * WINDOW_MS + 1_000);
        assert_eq!(
            state.now,
            Lost {
                ms: 1_000,
                tasks: 1
            }
        );
    }

    #[test]
    fn a_kill_starts_the_windows_again() {
        let (mut state, mut task) = (Thrashing::new(), TaskLoss::default());
        for window in 1..=2 {
            state.lost(&mut task, window * WINDOW_MS, (window + 1) * WINDOW_MS - 1);
        }
        let now = 3 * WINDOW_MS - 1;
        assert!(state.is_thrashing(now));
        state.restart(now);
        assert!(!state.is_thrashing(now));
    }
}
