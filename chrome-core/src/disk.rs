//! Whether what a person saves is kept, from what `statfs` says of the root
//! and of the disk the kernel leaves beside a RAM root.

use slopos_abi::fs::{EXT2_SUPER_MAGIC, RAMFS_MAGIC, ST_RDONLY, UserStatfs};

/// Where the kernel mounts a disk it did not take as the root.
pub const BESIDE: &str = "/mnt";

/// Stands while the disk beside a RAM root is damaged beyond what startup may
/// mend unasked.
pub const NOTE: &str = "/run/disk-damaged";

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiskState {
    /// Nothing to say: the root takes writes, or never was a disk.
    Fine,
    /// The root's disk takes no more writes.
    ReadOnly,
    /// The disk took none at startup, so the root is in memory.
    LeftOut,
    /// Left out since it is damaged; its files can be read.
    Damaged,
    /// Damaged until nothing on it can be read.
    Unreadable,
}

impl DiskState {
    pub const TROUBLES: [DiskState; 4] = [
        DiskState::ReadOnly,
        DiskState::LeftOut,
        DiskState::Damaged,
        DiskState::Unreadable,
    ];

    /// `beside` is what is mounted at [`BESIDE`], or the root where nothing
    /// is; `noted` whether [`NOTE`] stands.
    pub fn of(root: &UserStatfs, beside: Option<&UserStatfs>, noted: bool) -> DiskState {
        let refuses =
            |fs: &UserStatfs| fs.f_type == EXT2_SUPER_MAGIC && fs.f_flags & ST_RDONLY != 0;
        if refuses(root) {
            return DiskState::ReadOnly;
        }
        let out = root.f_type == RAMFS_MAGIC;
        match (out && beside.is_some_and(refuses), out && noted) {
            (true, true) => DiskState::Damaged,
            (true, false) => DiskState::LeftOut,
            (false, true) => DiskState::Unreadable,
            (false, false) => DiskState::Fine,
        }
    }

    pub fn from_u8(raw: u8) -> DiskState {
        Self::TROUBLES
            .into_iter()
            .find(|state| *state as u8 == raw)
            .unwrap_or(DiskState::Fine)
    }

    /// Whether the desktop offers to repair it.
    pub const fn repairable(self) -> bool {
        matches!(self, DiskState::Damaged | DiskState::Unreadable)
    }

    pub const fn title(self) -> &'static str {
        match self {
            DiskState::Fine => "The disk is working",
            DiskState::ReadOnly => "Changes can’t be saved",
            DiskState::LeftOut | DiskState::Damaged | DiskState::Unreadable => {
                "Nothing you save will be kept"
            }
        }
    }

    pub const fn detail(self) -> &'static str {
        match self {
            DiskState::Fine => "What you save is kept.",
            DiskState::ReadOnly => {
                "SlopOS stopped writing to the disk, as it does when it finds damage. \
                 You can still open your files."
            }
            DiskState::LeftOut => {
                "The disk can’t be written to, so SlopOS started without it. \
                 What you save now is lost when the computer restarts. \
                 Your files are in /mnt, where you can open and copy them."
            }
            DiskState::Damaged => {
                "The disk is damaged, so SlopOS started without it. \
                 What you save now is lost when the computer restarts. \
                 Your files are in /mnt, where you can open and copy them."
            }
            DiskState::Unreadable => {
                "The disk is damaged and its files can’t be read, so SlopOS started without it. \
                 What you save now is lost when the computer restarts."
            }
        }
    }

    /// What to do about it.
    pub const fn advice(self) -> &'static str {
        match self {
            DiskState::Fine => "",
            DiskState::ReadOnly => "To repair the disk, restart the computer.",
            DiskState::LeftOut => "Check that nothing protects the disk against changes.",
            DiskState::Damaged => {
                "A repair can lose files that are too damaged. \
                 Copy what you need to another disk first."
            }
            DiskState::Unreadable => "A repair can lose files that are too damaged.",
        }
    }
}

/// How far the repair a person asked for is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Repair {
    Offered,
    Asked,
    /// Something is open on the disk, so it could not begin.
    InUse,
    Failed,
}

impl Repair {
    pub const ALL: [Repair; 4] = [
        Repair::Offered,
        Repair::Asked,
        Repair::InUse,
        Repair::Failed,
    ];
    pub const LABEL: &'static str = "Repair…";

    /// What takes the advice's place.
    pub const fn news(self) -> Option<&'static str> {
        match self {
            Repair::Offered => None,
            Repair::Asked => Some("The computer restarts once the disk is repaired."),
            Repair::InUse => Some("Close everything you opened from /mnt, then try again."),
            Repair::Failed => Some(
                "The disk couldn’t be repaired. \
                 To install SlopOS again, start the computer from its installer.",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fs(f_type: u64, f_flags: u64) -> UserStatfs {
        UserStatfs {
            f_type,
            f_flags,
            ..UserStatfs::default()
        }
    }

    #[test]
    fn only_a_disk_that_refuses_writes_is_trouble() {
        let disk = fs(EXT2_SUPER_MAGIC, 0);
        let refusing = fs(EXT2_SUPER_MAGIC, ST_RDONLY);
        let ram = fs(RAMFS_MAGIC, 0);
        let cases = [
            (disk, None, false, DiskState::Fine),
            (disk, Some(refusing), true, DiskState::Fine),
            (refusing, None, false, DiskState::ReadOnly),
            (ram, None, false, DiskState::Fine),
            (ram, Some(ram), false, DiskState::Fine),
            (ram, Some(disk), false, DiskState::Fine),
            (ram, Some(refusing), false, DiskState::LeftOut),
            (ram, Some(refusing), true, DiskState::Damaged),
            (ram, Some(ram), true, DiskState::Unreadable),
        ];
        for (at, (root, beside, noted, state)) in cases.into_iter().enumerate() {
            assert_eq!(
                DiskState::of(&root, beside.as_ref(), noted),
                state,
                "case {at}"
            );
        }
    }

    #[test]
    fn a_state_survives_its_number() {
        for state in DiskState::TROUBLES.into_iter().chain([DiskState::Fine]) {
            assert_eq!(DiskState::from_u8(state as u8), state);
        }
    }

    #[test]
    fn every_word_speaks_plainly() {
        use slopos_theme_core::words::{label, sentence};
        for state in DiskState::TROUBLES {
            assert_eq!(label(state.title(), &[]), Ok(()), "{state:?}");
            assert_eq!(sentence(state.detail(), &[]), Ok(()), "{state:?}");
            assert_eq!(sentence(state.advice(), &[]), Ok(()), "{state:?}");
        }
        assert_eq!(label(Repair::LABEL, &[]), Ok(()));
        for news in Repair::ALL.into_iter().filter_map(Repair::news) {
            assert_eq!(sentence(news, &[]), Ok(()), "{news}");
        }
    }
}
