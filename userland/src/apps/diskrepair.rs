//! `/bin/diskrepair`: mends the root's disk when the kernel would not use it.
//!
//! A damaged disk is left beside a root in memory, so nothing runs from it and
//! it can be checked. The kernel names it [`ROOT_DISK`] when that may help.
//! Init runs `diskrepair startup` before anything is saved to that root:
//! `e2fsck -p`, which mends what leaves nothing to decide. `diskrepair repair`
//! is [`ACTION`], which an administrator allows: `e2fsck -y`, which decides.
//!
//! Both end in a restart, onto the disk, and only once it has been mounted for
//! writing here: a disk the next boot would refuse again must not restart the
//! computer for ever. Otherwise [`NOTE`] tells the desktop there is something
//! to ask.

use std::ffi::CString;

use slopos_abi::fs::{EXT2_SUPER_MAGIC, OWNERS_RECORD, RAMFS_MAGIC, ST_RDONLY, UserStatfs};
use slopos_chrome_core::disk::{BESIDE, NOTE};

use crate::e2fsprogs::{self, E2FSCK};
use crate::syscall::core as sys_core;
use crate::syscall::error::SyscallError;
use crate::syscall::{fs, process};

pub const ACTION: &str = "org.slopos.disk.repair";
const ROOT_DISK: &str = "/dev/root";

/// `repair`'s exit status when something on the disk is open.
pub const IN_USE: i32 = 3;
const FAILED: i32 = 1;

/// `e2fsck`'s exit bits for "corrected" and "corrected, restart". Any other
/// one says that damage is left or that it could not run.
const CORRECTED: i32 = 0b11;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum How {
    /// What leaves nothing to decide, or nothing at all.
    Safely,
    /// Whatever it takes.
    Fully,
}

/// Why a disk still takes no writes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Unmended {
    /// Something on it is open; it was not touched.
    InUse,
    /// Damage is left, or the check could not run.
    Damaged(String),
    /// It is sound and yet refuses writes, which no check changes.
    Sound,
}

/// Whether this boot left a disk out that a repair may help: the root is in
/// memory, though boot found one for it.
pub fn left_out() -> bool {
    statfs("/").is_some_and(|root| root.f_type == RAMFS_MAGIC)
        && std::fs::symlink_metadata(ROOT_DISK).is_ok()
}

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let code = match args[..] {
        ["startup"] => startup(),
        ["repair"] => repair(),
        _ => {
            eprintln!("usage: diskrepair startup | repair");
            2
        }
    };
    sys_core::exit_with_code(code)
}

fn startup() -> i32 {
    let Some(node) = left_out().then(root_node).flatten() else {
        return 0;
    };
    // Boot may have taken another system's disk for the root's, which is not
    // this one's to write unasked. One that cannot be read was named to boot.
    let ours = disk_at(BESIDE).is_none()
        || std::fs::symlink_metadata(format!("{BESIDE}{OWNERS_RECORD}")).is_ok();
    let why = if ours {
        println!("diskrepair: the disk {node} is damaged; checking it");
        match mend(&node, BESIDE, How::Safely) {
            Ok(()) => restart(),
            Err(Unmended::Sound) => {
                println!("diskrepair: {node} is sound but takes no writes");
                return 0;
            }
            Err(Unmended::InUse) => "it is in use".to_owned(),
            Err(Unmended::Damaged(why)) => why,
        }
    } else {
        "it holds no SlopOS to be read".to_owned()
    };
    eprintln!("diskrepair: {node} waits to be asked about: {why}");
    if let Err(why) = std::fs::write(NOTE, format!("{node}\n")) {
        eprintln!("diskrepair: {NOTE}: {why}");
    }
    FAILED
}

fn repair() -> i32 {
    // Never a disk in use: the note stands only while the root is in memory.
    let node = (left_out() && std::fs::exists(NOTE).unwrap_or(false))
        .then(root_node)
        .flatten();
    let Some(node) = node else {
        eprintln!("diskrepair: this boot left no damaged disk out");
        return FAILED;
    };
    match mend(&node, BESIDE, How::Fully) {
        Ok(()) => restart(),
        Err(Unmended::InUse) => {
            eprintln!("diskrepair: something in {BESIDE} is open");
            IN_USE
        }
        Err(why) => {
            eprintln!("diskrepair: {node}: {why:?}");
            FAILED
        }
    }
}

fn restart() -> ! {
    println!("diskrepair: the disk is sound again; restarting from it");
    process::reboot()
}

fn root_node() -> Option<String> {
    let target = std::fs::read_link(ROOT_DISK).ok()?;
    Some(format!("/dev/{}", target.to_str()?))
}

/// Check the volume on `node`, mounted at `at` or nowhere, and leave it mounted
/// there again. `Ok` once it takes writes, and then it is mounted nowhere.
pub fn mend(node: &str, at: &str, how: How) -> Result<(), Unmended> {
    let failed = |what: &str, e: SyscallError| Unmended::Damaged(format!("{what} {at}: {e:?}"));
    let target = CString::new(at).map_err(|e| Unmended::Damaged(e.to_string()))?;
    let unmount = || fs::umount2(target.as_ptr(), 0);
    if disk_at(at).is_some() {
        unmount().map_err(|e| match e {
            SyscallError::EBUSY => Unmended::InUse,
            e => failed("unmounting", e),
        })?;
    }
    let checked = check(node, how);
    // The kernel mounts there before the root in memory is laid out.
    let _ = std::fs::create_dir_all(at);
    let mounted = fs::mount(node.as_bytes(), at.as_bytes(), b"ext4", 0);
    checked.map_err(Unmended::Damaged)?;
    mounted.map_err(|e| failed("mounting at", e))?;
    if disk_at(at).is_none_or(|disk| disk.f_flags & ST_RDONLY != 0) {
        return Err(Unmended::Sound);
    }
    unmount().map_err(|e| failed("unmounting", e))
}

/// A check of everything, since not all damage is marked on the volume.
fn check(node: &str, how: How) -> Result<(), String> {
    let how = match how {
        How::Safely => "-p",
        How::Fully => "-y",
    };
    let args = ["-f", how, node];
    match e2fsprogs::run(E2FSCK, &args, &mut |line| println!("e2fsck: {line}"))? {
        code if code & !CORRECTED == 0 => Ok(()),
        code => Err(format!("e2fsck {} exited {code}", args.join(" "))),
    }
}

fn disk_at(path: &str) -> Option<UserStatfs> {
    statfs(path).filter(|disk| disk.f_type == EXT2_SUPER_MAGIC)
}

fn statfs(path: &str) -> Option<UserStatfs> {
    fs::statfs_path(CString::new(path).ok()?.as_ptr()).ok()
}
