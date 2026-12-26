//! Whether what a person saves is kept, from what `statfs` says of the root
//! and of the disk the kernel leaves beside a RAM root.

use slopos_abi::fs::{EXT2_SUPER_MAGIC, RAMFS_MAGIC, ST_RDONLY, UserStatfs};

/// Where the kernel mounts a disk it did not take as the root.
pub const BESIDE: &str = "/mnt";

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiskState {
    /// Nothing to say: the root takes writes, or never was a disk.
    Fine,
    /// The root's disk takes no more writes.
    ReadOnly,
    /// The disk took none at startup, so the root is in memory.
    LeftOut,
}

impl DiskState {
    pub const TROUBLES: [DiskState; 2] = [DiskState::ReadOnly, DiskState::LeftOut];

    /// `beside` is what is mounted at [`BESIDE`], or the root where nothing
    /// is.
    pub fn of(root: &UserStatfs, beside: Option<&UserStatfs>) -> DiskState {
        let refuses =
            |fs: &UserStatfs| fs.f_type == EXT2_SUPER_MAGIC && fs.f_flags & ST_RDONLY != 0;
        if refuses(root) {
            DiskState::ReadOnly
        } else if root.f_type == RAMFS_MAGIC && beside.is_some_and(refuses) {
            DiskState::LeftOut
        } else {
            DiskState::Fine
        }
    }

    pub fn from_u8(raw: u8) -> DiskState {
        Self::TROUBLES
            .into_iter()
            .find(|state| *state as u8 == raw)
            .unwrap_or(DiskState::Fine)
    }

    pub const fn title(self) -> &'static str {
        match self {
            DiskState::Fine => "The disk is working",
            DiskState::ReadOnly => "Changes can’t be saved",
            DiskState::LeftOut => "Nothing you save will be kept",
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
                "The disk is damaged or can’t be written to, so SlopOS started without it. \
                 What you save now is lost when the computer restarts. \
                 Your files are in /mnt, where you can open and copy them."
            }
        }
    }

    pub const REPAIR: &'static str =
        "To repair the disk, start the computer from the SlopOS installer.";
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
            (disk, None, DiskState::Fine),
            (disk, Some(refusing), DiskState::Fine),
            (refusing, None, DiskState::ReadOnly),
            (ram, None, DiskState::Fine),
            (ram, Some(ram), DiskState::Fine),
            (ram, Some(disk), DiskState::Fine),
            (ram, Some(refusing), DiskState::LeftOut),
        ];
        for (at, (root, beside, state)) in cases.into_iter().enumerate() {
            assert_eq!(DiskState::of(&root, beside.as_ref()), state, "case {at}");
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
        }
        assert_eq!(sentence(DiskState::REPAIR, &[]), Ok(()));
    }
}
