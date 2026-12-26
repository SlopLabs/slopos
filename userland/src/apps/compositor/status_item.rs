//! The menu bar's status items, each moving its revision when what it shows
//! changes so the bar repaints only those; index 0, the clock, is rightmost.

use std::sync::OnceLock;

use slopos_abi::draw::Color32;
use slopos_appkit::text::{icons, ui};
use slopos_chrome_core::clock::{Hours, WallTime};
use slopos_chrome_core::indicator::indicator_for;
use slopos_chrome_core::netstate::NetIndicatorState;
use slopos_chrome_core::status::{BAR_HEIGHT, StatusItemSpec, StatusKind, StatusSlot};
use slopos_gfx::rounded::Rounded;
use slopos_theme_core::{Icon, State, TextRole, Tone, radius, space};

use crate::gfx::{DamageRect, DrawBuffer};

const CLOCK_INDEX: usize = 0;
const NETWORK_INDEX: usize = 1;
const DISK_INDEX: usize = 2;
pub const STATUS_ITEM_COUNT: usize = 3;

const ROLE: TextRole = TextRole::Label;
const ICON: i32 = ROLE.style().icon;

/// Wider than the slot, so the highlight reads as the item lighting up
/// rather than as a box drawn round its text.
pub fn hover_rect(slot: &StatusSlot) -> DamageRect {
    const INSET_Y: i32 = 2;
    DamageRect {
        x0: slot.x - space::XS,
        y0: INSET_Y,
        x1: slot.x + slot.w - 1 + space::XS,
        y1: BAR_HEIGHT - 1 - INSET_Y,
    }
}

/// The time at its widest on a clock counting `hours`, so the clock and the
/// items beside it hold still as the minutes pass.
fn widest_time(hours: Hours) -> i32 {
    static WIDEST: [OnceLock<i32>; 2] = [OnceLock::new(), OnceLock::new()];
    let at = match hours {
        Hours::TwentyFour => 0,
        Hours::Twelve => 1,
    };
    *WIDEST[at].get_or_init(|| {
        (0..24 * 60)
            .filter_map(|minute| WallTime::from_unix(minute * 60))
            .map(|time| ui::width(&time.counted(hours).time(), ROLE))
            .max()
            .unwrap_or(0)
    })
}

pub struct StatusItems {
    specs: [StatusItemSpec; STATUS_ITEM_COUNT],
    /// Empty while the wall clock is not known.
    clock: String,
    net: NetIndicatorState,
}

impl StatusItems {
    pub fn new() -> Self {
        Self {
            specs: [
                StatusItemSpec::hidden(StatusKind::Clock),
                StatusItemSpec::hidden(StatusKind::Network),
                StatusItemSpec::hidden(StatusKind::Disk),
            ],
            clock: String::new(),
            net: NetIndicatorState::Disconnected,
        }
    }

    pub fn specs(&self) -> &[StatusItemSpec] {
        &self.specs
    }

    pub fn revisions(&self) -> [u32; STATUS_ITEM_COUNT] {
        self.specs.map(|spec| spec.revision)
    }

    pub fn set_time(&mut self, now: Option<&WallTime>) {
        let text = now.map(WallTime::time).unwrap_or_default();
        if text == self.clock {
            return;
        }
        self.clock = text;
        let spec = &mut self.specs[CLOCK_INDEX];
        spec.present = !self.clock.is_empty();
        spec.width = widest_time(now.map_or(Hours::TwentyFour, WallTime::hours));
        spec.revision = spec.revision.wrapping_add(1);
    }

    pub fn set_network(&mut self, present: bool, state: NetIndicatorState) {
        if self.specs[NETWORK_INDEX].present == present && self.net == state {
            return;
        }
        self.net = state;
        let spec = &mut self.specs[NETWORK_INDEX];
        spec.present = present;
        spec.width = ICON;
        spec.revision = spec.revision.wrapping_add(1);
    }

    pub fn set_disk_trouble(&mut self, trouble: bool) {
        let spec = &mut self.specs[DISK_INDEX];
        spec.present = trouble;
        spec.width = ICON;
        spec.revision = spec.revision.wrapping_add(1);
    }

    pub fn draw(&self, buf: &mut DrawBuffer, slot: &StatusSlot, hovered: bool, clip: &DamageRect) {
        let theme = slopos_theme_core::current();
        if hovered {
            let r = hover_rect(slot);
            let (w, h) = (r.x1 - r.x0 + 1, r.y1 - r.y0 + 1);
            let lit = theme.overlay(State::Pressed);
            Rounded::new(r.x0, r.y0, w, h, radius::CONTROL).draw(buf, clip, lit);
        }

        match slot.kind {
            StatusKind::Clock => ui::draw(
                buf,
                slot.x + slot.w - ui::width(&self.clock, ROLE),
                ui::centred_top(0, BAR_HEIGHT, ROLE),
                &self.clock,
                ROLE,
                theme.text,
                Color32::TRANSPARENT,
                clip,
            ),
            StatusKind::Network => {
                let (icon, tone) = indicator_for(self.net);
                let y = (BAR_HEIGHT - ICON) / 2;
                icons::draw_clipped(buf, slot.x, y, icon, ICON, theme.ink(tone), clip);
            }
            StatusKind::Disk => {
                let y = (BAR_HEIGHT - ICON) / 2;
                let ink = theme.ink(Tone::Danger);
                icons::draw_clipped(buf, slot.x, y, Icon::HardDrive, ICON, ink, clip);
            }
        }
    }
}
