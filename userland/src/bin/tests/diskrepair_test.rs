//! `diskrepair` over a scratch disk: what `e2fsck` mends safely is mended
//! unasked, what it does not is left alone until it is told to.

use std::ffi::CString;
use std::fs::{self, File};
use std::os::unix::fs::FileExt;

use slopos_ext4_core::superblock::{self, off};
use slopos_userland::apps::diskrepair::{How, Unmended, mend};
use slopos_userland::{e2fsprogs, syscall};

/// A disk of the suite's no other test mounts.
const DISK: &str = "/dev/disk/by-id/virtio-slopos-scratch";
const AT: &str = "/tmp/diskrepair";
const KEPT: &str = "/tmp/diskrepair/kept";

fn ran(program: &str, args: &[&str]) -> Result<(), String> {
    let mut said = String::new();
    match e2fsprogs::run(program, args, &mut |line| said = line.into())? {
        0 => Ok(()),
        code => Err(format!("{program} {}: {code}: {said}", args.join(" "))),
    }
}

fn mount(node: &str) -> Result<(), String> {
    syscall::fs::mount(node.as_bytes(), AT.as_bytes(), b"ext4", 0)
        .map_err(|e| format!("mounting {node}: {e:?}"))
}

fn umount() -> Result<(), String> {
    let at = CString::new(AT).expect("no NUL in a fixed path");
    syscall::fs::umount2(at.as_ptr(), 0).map_err(|e| format!("unmounting {AT}: {e:?}"))
}

/// A volume with one file in it, at rest.
fn volume() -> Result<String, String> {
    let link = fs::read_link(DISK).map_err(|e| format!("{DISK}: {e}"))?;
    let name = link.file_name().and_then(|name| name.to_str());
    let node = format!("/dev/{}", name.ok_or("the disk has no name")?);
    ran(
        e2fsprogs::MKE2FS,
        &["-q", "-F", "-t", "ext4", "-b", "1024", &node],
    )?;
    fs::create_dir_all(AT).map_err(|e| e.to_string())?;
    mount(&node)?;
    fs::write(KEPT, "kept").map_err(|e| format!("{KEPT}: {e}"))?;
    umount()?;
    Ok(node)
}

/// Mark the volume as the kernel marks one it found damage on.
fn mark(node: &str) -> Result<(), String> {
    let disk = File::options()
        .read(true)
        .write(true)
        .open(node)
        .map_err(|e| format!("{node}: {e}"))?;
    let mut sb = [0u8; superblock::SIZE];
    disk.read_exact_at(&mut sb, superblock::OFFSET)
        .map_err(|e| e.to_string())?;
    sb[off::STATE] |= superblock::STATE_ERROR as u8;
    superblock::seal(&mut sb);
    disk.write_all_at(&sb, superblock::OFFSET)
        .map_err(|e| e.to_string())?;
    // As boot leaves it: mounted, and refusing writes.
    mount(node)?;
    match fs::write(format!("{AT}/refused"), "") {
        Ok(()) => Err("a marked volume took a write".into()),
        Err(_) => Ok(()),
    }
}

/// The volume is sound, takes writes and still has its file.
fn sound(node: &str) -> Result<(), String> {
    ran(e2fsprogs::E2FSCK, &["-f", "-n", node])?;
    mount(node)?;
    let kept = fs::read_to_string(KEPT);
    let wrote = fs::write(format!("{AT}/new"), "new");
    umount()?;
    match (kept, wrote) {
        (Ok(text), Ok(())) if text == "kept" => Ok(()),
        (kept, wrote) => Err(format!("the file reads {kept:?}, a new one {wrote:?}")),
    }
}

fn marked_disk_is_mended_unasked() -> Result<(), String> {
    let node = volume()?;
    mark(&node)?;
    let open = File::open(KEPT).map_err(|e| format!("{KEPT}: {e}"))?;
    let busy = mend(&node, AT, How::Safely);
    if busy != Err(Unmended::InUse) {
        return Err(format!("with a file of it open: {busy:?}"));
    }
    drop(open);
    mended(mend(&node, AT, How::Safely))?;
    sound(&node)
}

fn unsafe_damage_waits_to_be_asked() -> Result<(), String> {
    let node = volume()?;
    // The root directory gone: nothing `e2fsck -p` decides alone.
    ran("/sbin/debugfs", &["-w", "-R", "clri <2>", &node])?;
    mark(&node)?;
    if !matches!(mend(&node, AT, How::Safely), Err(Unmended::Damaged(_))) {
        return Err("a lost root directory was made anew unasked".into());
    }
    mended(mend(&node, AT, How::Fully))?;
    ran(e2fsprogs::E2FSCK, &["-f", "-n", &node])
}

fn what_is_past_repair_is_said_to_be() -> Result<(), String> {
    let node = volume()?;
    File::options()
        .write(true)
        .open(&node)
        .and_then(|disk| disk.write_all_at(&[0; superblock::SIZE], superblock::OFFSET))
        .map_err(|e| format!("{node}: {e}"))?;
    // Too small a volume for a backup of it.
    for how in [How::Safely, How::Fully] {
        let made = mend(&node, AT, how);
        if !matches!(made, Err(Unmended::Damaged(_))) {
            return Err(format!("a volume with no superblock, {how:?}: {made:?}"));
        }
    }
    Ok(())
}

fn mended(made: Result<(), Unmended>) -> Result<(), String> {
    made.map_err(|why| format!("the repair: {why:?}"))
}

fn case(run: fn() -> Result<(), String>) -> bool {
    let done = run();
    if let Err(why) = &done {
        slopos_slibc::test_harness::note(why);
        let _ = umount();
    }
    done.is_ok()
}

fn main() {
    slopos_slibc::test_harness::run(&[
        ("a_marked_disk_is_mended_unasked", || {
            case(marked_disk_is_mended_unasked)
        }),
        ("damage_beyond_a_safe_repair_waits_to_be_asked", || {
            case(unsafe_damage_waits_to_be_asked)
        }),
        ("what_is_past_repair_is_said_to_be", || {
            case(what_is_past_repair_is_said_to_be)
        }),
    ]);
}
