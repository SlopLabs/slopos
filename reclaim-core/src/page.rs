//! One page's slot in its file's set: the frame and the page's age, or what an
//! evicted page left behind.

/// A frame's address has its low twelve bits free, and a page's age lives there.
const FRAME_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const YOUNG: u64 = 1 << 0;
const ACTIVE: u64 = 1 << 1;
const CODE: u64 = 1 << 2;
const QUIET: u64 = 1 << 3;
/// Also kept in an evicted page's slot, beside its stamp.
const RETURNED: u64 = 1 << 4;
/// Which batch a quiet page waits in.
const BATCH_SHIFT: u32 = 5;
const BATCH_MASK: u64 = 0b11 << BATCH_SHIFT;
/// Batches a page can wait in, so how many may wait at once.
pub const BATCHES: usize = 4;
/// Set in no frame's address: the slot holds a stamp.
const EVICTED: u64 = 1 << 63;
const STAMP_SHIFT: u32 = 12;
const STAMP_MASK: u64 = (1 << 51) - 1;

/// The slot of one page. The zero slot is a page nobody has read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct Slot(u64);

/// Pages evicted so far, as an evicted page remembers it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp(u64);

impl Stamp {
    pub const fn new(evicted: u64) -> Self {
        Self(evicted & STAMP_MASK)
    }

    /// Pages evicted between this stamp and `now`.
    const fn distance(self, now: Stamp) -> u64 {
        now.0.wrapping_sub(self.0) & STAMP_MASK
    }
}

/// What a page read in again tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Return {
    /// Never here before, or gone so long that keeping it would not have helped.
    New,
    /// Evicted too early: with the memory file pages have now it would have
    /// stayed.
    TooEarly,
    /// Evicted too early, again. A build that changes phase reads its libraries
    /// back once; a page that keeps coming back goes round in a circle.
    Circle,
}

/// What the clock hand does with a page it meets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Leave it for the next lap, with this age.
    Keep(Slot),
    /// Take it from whoever maps it, or free it once nobody does.
    Go,
}

/// How picky the hand is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lap {
    /// Code in use stays.
    Normal,
    /// A full lap found nothing else: the hand takes what it meets.
    Desperate,
}

impl Slot {
    pub const EMPTY: Self = Self(0);

    /// A page just read in at `frame`, whose slot was `before`, with `resident`
    /// file pages in memory. `asked` is false for a page read beside the one a
    /// fault was for.
    pub fn read_in(
        before: Slot,
        frame: u64,
        code: bool,
        asked: bool,
        now: Stamp,
        resident: u64,
    ) -> (Slot, Return) {
        debug_assert!(frame & !FRAME_MASK == 0 && frame != 0);
        let back = before.returning(now, resident);
        let mut slot = Slot(frame);
        if code {
            slot.0 |= CODE;
        }
        if before.evicted_at().is_some() {
            slot.0 |= RETURNED;
        }
        // One read ahead and evicted by mistake proves nothing until it is used.
        if asked {
            slot = slot.seen();
            if back != Return::New {
                slot.0 |= ACTIVE;
            }
        }
        (slot, back)
    }

    fn returning(self, now: Stamp, resident: u64) -> Return {
        match self.evicted_at() {
            Some(at) if at.distance(now) <= resident => {
                if self.0 & RETURNED != 0 {
                    Return::Circle
                } else {
                    Return::TooEarly
                }
            }
            _ => Return::New,
        }
    }

    /// The frame's address, while there is one.
    pub fn frame(self) -> Option<u64> {
        (self.0 & EVICTED == 0 && self.0 & FRAME_MASK != 0).then_some(self.0 & FRAME_MASK)
    }

    pub fn evicted_at(self) -> Option<Stamp> {
        (self.0 & EVICTED != 0).then_some(Stamp((self.0 & !EVICTED) >> STAMP_SHIFT))
    }

    /// Somebody used the page: active from the second time on, and code at once.
    /// Whatever was planned for it is off.
    pub fn seen(mut self) -> Slot {
        if self.frame().is_none() {
            return self;
        }
        if self.0 & (YOUNG | CODE) != 0 {
            self.0 |= ACTIVE;
        }
        self.0 |= YOUNG;
        self.found()
    }

    /// Somebody looked the page up, to map it or to read it. It is not going
    /// any more, though nobody is known to have used it.
    pub fn found(mut self) -> Slot {
        if self.frame().is_some() {
            self.0 &= !(QUIET | BATCH_MASK);
        }
        self
    }

    /// Nobody maps the page, and it waits in `batch` for every CPU to have
    /// flushed. Which batch, since a page found and quiet again waits for its
    /// new one: the old one, answered already, says nothing about what was
    /// mapped since.
    pub fn quieted(mut self, batch: usize) -> Slot {
        debug_assert!(batch < BATCHES);
        if self.frame().is_some() {
            self.0 = (self.0 & !BATCH_MASK) | QUIET | ((batch as u64) << BATCH_SHIFT);
        }
        self
    }

    pub fn is_quiet(self) -> bool {
        self.0 & QUIET != 0
    }

    /// Whether the page has waited in `batch` without a break.
    pub fn waits_in(self, batch: usize) -> bool {
        self.is_quiet() && (self.0 & BATCH_MASK) >> BATCH_SHIFT == batch as u64
    }

    pub fn is_active(self) -> bool {
        self.0 & ACTIVE != 0
    }

    /// The clock hand meets the page, `used` since the last time it did.
    pub fn meet(self, used: bool, lap: Lap) -> Verdict {
        if lap == Lap::Desperate {
            return Verdict::Go;
        }
        let mut slot = if used { self.seen() } else { self };
        if used {
            return Verdict::Keep(slot);
        }
        if slot.0 & (ACTIVE | CODE) == ACTIVE | CODE {
            return Verdict::Keep(slot);
        }
        if slot.0 & ACTIVE != 0 {
            slot.0 &= !ACTIVE;
            return Verdict::Keep(slot);
        }
        if slot.0 & YOUNG != 0 {
            slot.0 &= !YOUNG;
            return Verdict::Keep(slot);
        }
        Verdict::Go
    }

    /// What the page leaves in its slot as its frame is freed.
    pub fn evict(self, now: Stamp) -> Slot {
        Slot(EVICTED | (now.0 << STAMP_SHIFT) | (self.0 & RETURNED))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: u64 = 0x1234_5000;

    fn fresh(code: bool, asked: bool) -> Slot {
        Slot::read_in(Slot::EMPTY, FRAME, code, asked, Stamp::new(9), 100).0
    }

    /// Laps until the page goes, nobody using it.
    fn laps(mut slot: Slot) -> usize {
        for lap in 0..16 {
            match slot.meet(false, Lap::Normal) {
                Verdict::Keep(next) => slot = next,
                Verdict::Go => return lap,
            }
        }
        usize::MAX
    }

    #[test]
    fn a_page_nobody_asked_for_goes_first() {
        assert_eq!(laps(fresh(false, false)), 0);
        assert_eq!(laps(fresh(false, true)), 1);
        assert_eq!(laps(fresh(false, true).seen()), 2);
    }

    #[test]
    fn code_in_use_outlasts_every_normal_lap() {
        let code = fresh(true, true);
        assert!(code.is_active());
        assert_eq!(laps(code), usize::MAX);
        assert_eq!(code.meet(true, Lap::Desperate), Verdict::Go);
        // Code read ahead and never run is no better than data.
        assert_eq!(laps(fresh(true, false)), 0);
    }

    #[test]
    fn a_page_in_use_is_never_taken() {
        let mut slot = fresh(false, true);
        for _ in 0..100 {
            match slot.meet(true, Lap::Normal) {
                Verdict::Keep(next) => slot = next,
                Verdict::Go => panic!("a used page went"),
            }
        }
        assert_eq!(slot.frame(), Some(FRAME));
    }

    #[test]
    fn a_lookup_ends_quiet() {
        let quiet = fresh(false, false).quieted(2);
        assert!(quiet.waits_in(2) && !quiet.waits_in(1));
        assert!(!quiet.seen().is_quiet());
        let again = quiet.found().quieted(3);
        assert!(again.waits_in(3) && !again.waits_in(2));
        assert_eq!(again.frame(), Some(FRAME));
    }

    #[test]
    fn an_early_return_is_told_from_a_late_one() {
        let gone = fresh(false, true).evict(Stamp::new(1000));
        assert_eq!(
            (gone.frame(), gone.evicted_at()),
            (None, Some(Stamp::new(1000)))
        );
        let back = |now| Slot::read_in(gone, FRAME, false, true, Stamp::new(now), 50);
        assert_eq!(back(1050).1, Return::TooEarly);
        assert!(back(1050).0.is_active());
        assert_eq!(back(1051).1, Return::New);
        assert!(!back(1051).0.is_active());
    }

    #[test]
    fn only_the_second_return_is_a_circle() {
        let once = fresh(false, true).evict(Stamp::new(10));
        let (slot, first) = Slot::read_in(once, FRAME, false, true, Stamp::new(12), 50);
        let twice = slot.evict(Stamp::new(20));
        let (_, second) = Slot::read_in(twice, FRAME, false, true, Stamp::new(22), 50);
        assert_eq!((first, second), (Return::TooEarly, Return::Circle));
    }

    #[test]
    fn a_stamp_survives_its_counter_wrapping() {
        let gone = fresh(false, true).evict(Stamp::new(STAMP_MASK));
        let (_, back) = Slot::read_in(gone, FRAME, false, true, Stamp::new(STAMP_MASK + 3), 5);
        assert_eq!(back, Return::TooEarly);
    }

    #[test]
    fn an_empty_slot_has_no_age() {
        assert_eq!(Slot::EMPTY.seen(), Slot::EMPTY);
        assert_eq!(Slot::EMPTY.quieted(1), Slot::EMPTY);
        assert_eq!(Slot::EMPTY.evicted_at(), None);
    }
}
