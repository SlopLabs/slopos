//! What the desktop says of a crash that ended an earlier boot: `bootctl
//! collect` leaves it at startup, in memory, so it is news for one boot.

use alloc::format;
use alloc::string::String;

use crate::clock::WallTime;

pub const DIR: &str = "/run";
pub const NAME: &str = "last-crash";

pub const TITLE: &str = "SlopOS crashed and had to restart";
pub const DETAIL: &str =
    "Anything that wasn’t saved was lost. A report was kept, which helps to find the cause.";
pub const WHEN: &str = "When";
pub const VERSION: &str = "Version";
pub const CAUSE: &str = "Cause";
pub const REPORT: &str = "Report";
pub const UNKNOWN: &str = "Unknown";

/// The most of a panic's message the dialog shows; the report has it whole.
const CAUSE_CHARS: usize = 160;

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct LastCrash {
    /// Unix seconds, where the clock was set.
    pub time: Option<u64>,
    /// The commit the kernel that crashed was built from.
    pub build: String,
    /// Where the whole record was saved.
    pub record: String,
    pub panic: String,
}

impl LastCrash {
    /// A line each, the message last.
    pub fn render(&self) -> String {
        let line = |text: &str| text.replace(['\n', '\r'], " ");
        format!(
            "{}\n{}\n{}\n{}\n",
            self.time.map_or_else(String::new, |secs| format!("{secs}")),
            line(&self.build),
            line(&self.record),
            line(&self.panic),
        )
    }

    pub fn parse(text: &str) -> Option<LastCrash> {
        let mut lines = text.lines();
        Some(LastCrash {
            time: lines.next()?.parse().ok(),
            build: lines.next()?.into(),
            record: lines.next()?.into(),
            panic: lines.next()?.into(),
        })
    }

    pub fn when(&self) -> String {
        self.time
            .and_then(|secs| WallTime::from_unix(i64::try_from(secs).ok()?))
            .map_or_else(
                || UNKNOWN.into(),
                |at| format!("{}, {} UTC", at.date(), at.time()),
            )
    }

    pub fn version(&self) -> &str {
        match self.build.as_str() {
            "" | "-" => UNKNOWN,
            build => build,
        }
    }

    pub fn cause(&self) -> String {
        match self.panic.char_indices().nth(CAUSE_CHARS) {
            Some((end, _)) => format!("{}…", self.panic[..end].trim_end()),
            None if self.panic.is_empty() => UNKNOWN.into(),
            None => self.panic.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_reads_back_as_written() {
        let whole = LastCrash {
            time: Some(1_793_085_900),
            build: "4b0fb6ea1912-dirty".into(),
            record: "/var/log/crash/000003-20261027T072500Z-b.txt".into(),
            panic: "mm/src/x.rs:4: a message".into(),
        };
        assert_eq!(LastCrash::parse(&whole.render()), Some(whole.clone()));
        assert_eq!(whole.when(), "Tuesday 27 October 2026, 07:25 UTC");

        // A record cut short has no summary to tell any of it.
        let torn = LastCrash {
            record: "/var/log/crash/000004-unknown-time-kernel-torn.txt".into(),
            ..LastCrash::default()
        };
        assert_eq!(LastCrash::parse(&torn.render()), Some(torn.clone()));
        assert_eq!(torn.when(), UNKNOWN);
        assert_eq!((torn.version(), torn.cause().as_str()), (UNKNOWN, UNKNOWN));
    }

    #[test]
    fn a_message_neither_breaks_the_note_nor_fills_the_screen() {
        let crash = LastCrash {
            panic: "é\n".repeat(200),
            ..LastCrash::default()
        };
        let read = LastCrash::parse(&crash.render()).unwrap();
        assert!(read.cause().chars().count() <= CAUSE_CHARS + 1);
        assert_eq!(LastCrash::parse("1\nbuild\n"), None);
    }

    #[test]
    fn its_words_speak_plainly() {
        use slopos_theme_core::words::{label, sentence};
        for text in [TITLE, WHEN, VERSION, CAUSE, REPORT, UNKNOWN] {
            assert_eq!(label(text, &[]), Ok(()), "{text}");
        }
        assert_eq!(sentence(DETAIL, &[]), Ok(()));
    }
}
