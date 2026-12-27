use slopos_userland as _;

use slopos_abi::Errno;
use slopos_abi::fs::{MNT_DETACH, O_RDONLY, O_RDWR};
use slopos_abi::syscall::posix::{MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE};
use slopos_abi::syscall::{
    BOOT_FLAG_ROOT_PERSISTENT, FUTEX_CMP_REQUEUE, FUTEX_PRIVATE_FLAG, FUTEX_WAIT, MS_SYNC,
    SYSCALL_FUTEX, UserSysInfo,
};
use slopos_userland::syscall::fs as fs_syscall;
use slopos_userland::syscall::memory;
use std::ffi::c_char;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Where a durable write goes. `/var` on the disk root, which is where a
/// persistent thing belongs; `/mnt` when `/` is RAM and the disk is the
/// secondary mount, because a RAM `/var` persists nothing.
fn durable_dir() -> &'static str {
    if root_persists() { "/var" } else { "/mnt" }
}

/// Whether `/` is backed by a block device. A RAM root answers every syscall
/// this test makes identically — including a successful `fsync` — so nothing
/// short of asking the kernel distinguishes them.
fn root_persists() -> bool {
    let mut info = UserSysInfo::default();
    if slopos_userland::syscall::core::sys_info(&mut info) != 0 {
        return false;
    }
    info.boot_flags & BOOT_FLAG_ROOT_PERSISTENT != 0
}

fn probe_path() -> String {
    format!("{}/persist-probe", durable_dir())
}

/// Self-detecting, so one ISO serves both boots of `just test-persist`.
fn persist_roundtrip() -> bool {
    let probe = probe_path();
    let payload: &[u8] = b"slopos-persist\n";
    match File::open(&probe) {
        Ok(mut f) => {
            let mut got = Vec::new();
            if f.read_to_end(&mut got).is_err() {
                println!("PERSIST: probe unreadable");
                return false;
            }
            if got == payload {
                println!("PERSIST: verified");
                true
            } else {
                println!("PERSIST: payload mismatch ({} bytes)", got.len());
                false
            }
        }
        // Only an absent probe means "first boot"; seeding over any other
        // error would report the failure this test exists to catch as a pass.
        Err(e) if e.kind() != ErrorKind::NotFound => {
            println!("PERSIST: probe unopenable: {e}");
            false
        }
        Err(_) => {
            let mut f = match File::create(&probe) {
                Ok(f) => f,
                Err(e) => {
                    println!("PERSIST: create failed: {e}");
                    return false;
                }
            };
            if f.write_all(payload).is_err() {
                println!("PERSIST: write failed");
                return false;
            }
            // Without this the payload sits in the block cache.
            if let Err(e) = f.sync_all() {
                println!("PERSIST: sync_all failed: {e}");
                return false;
            }
            drop(f);

            match fs::read(&probe) {
                Ok(got) if got == payload => {
                    println!("PERSIST: seeded");
                    true
                }
                _ => {
                    println!("PERSIST: seeded probe did not read back");
                    false
                }
            }
        }
    }
}

fn sync_all_mounts() -> bool {
    slopos_userland::syscall::fs::sync().is_ok()
}

/// `fsync` commits the inode rather than the mount, so it must still commit
/// *this* inode: a payload written and fsync'd has to read back, and the call
/// must succeed on a filesystem with nothing else dirty.
///
/// A fresh name per boot, because `File::create` implies `O_TRUNC` and a
/// re-run on a persistent image must not depend on overwriting.
fn fsync_commits_the_written_file() -> bool {
    let path = unique_probe_path("fsync");
    let payload = b"fsync-scope\n";
    let mut f = match File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            println!("FSYNC: create failed: {e}");
            return false;
        }
    };
    if f.write_all(payload).is_err() {
        println!("FSYNC: write failed");
        return false;
    }
    if let Err(e) = f.sync_data() {
        println!("FSYNC: sync_data failed: {e}");
        return false;
    }
    if let Err(e) = f.sync_all() {
        println!("FSYNC: sync_all failed: {e}");
        return false;
    }
    // Idempotent: a second commit of an already-clean inode is not an error.
    if f.sync_all().is_err() {
        println!("FSYNC: repeat sync_all failed");
        return false;
    }
    drop(f);

    match fs::read(&path) {
        Ok(got) if got == payload => true,
        Ok(got) => {
            println!("FSYNC: payload mismatch ({} bytes)", got.len());
            false
        }
        Err(e) => {
            println!("FSYNC: read back failed: {e}");
            false
        }
    }
}

/// A name no previous boot of this image used, so a test that cannot yet
/// overwrite still runs on every boot.
fn unique_probe_path(tag: &str) -> String {
    let dir = durable_dir();
    for n in 0..64u32 {
        let candidate = format!("{dir}/{tag}-probe{n}");
        if fs::metadata(&candidate).is_err() {
            return candidate;
        }
    }
    format!("{dir}/{tag}-probe-overflow")
}

/// No `fsync` call anywhere in this path: `O_SYNC` alone must put the bytes on
/// the device.
fn o_sync_write_needs_no_fsync() -> bool {
    use std::ffi::CString;

    let path = unique_probe_path("osync");
    let cpath = match CString::new(path.as_str()) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let payload = b"o-sync\n";
    if let Err(e) = o_sync_write(&cpath, payload) {
        println!("OSYNC: durable write failed: {e:?}");
        return false;
    }
    match fs::read(&path) {
        Ok(got) if got == payload => true,
        _ => {
            println!("OSYNC: probe did not read back");
            false
        }
    }
}

fn o_sync_write(path: &std::ffi::CStr, data: &[u8]) -> slopos_userland::syscall::SyscallResult<()> {
    use slopos_abi::fs::{O_CREAT, O_SYNC, O_TRUNC, O_WRONLY};
    let fd = fs_syscall::open_cstr(path, O_WRONLY | O_CREAT | O_TRUNC | O_SYNC)?;
    let written = fs_syscall::write_slice(fd.raw(), data)?;
    if written != data.len() {
        return Err(slopos_slibc::errno::EIO.into());
    }
    Ok(())
}

/// The root the test image boots is the disk. A RAM root passes every other
/// test here and persists nothing, so without this the suite would report a
/// regression to a RAM root as green.
fn the_root_is_the_disk() -> bool {
    if root_persists() {
        return true;
    }
    println!("PERSIST: / is not disk-backed — a write to it does not survive a reboot");
    false
}

/// `/etc` is the settings root and must be writable on whichever root booted:
/// `/etc/keymap` is written by `/bin/keymap` and read by `init` on the next
/// boot, which is the whole point of persisting it.
fn etc_is_writable() -> bool {
    let probe = "/etc/.persist-probe";
    if let Err(e) = fs::write(probe, b"x") {
        println!("ETC: /etc is not writable: {e}");
        return false;
    }
    let ok = fs::read(probe).map(|got| got == b"x").unwrap_or(false);
    let _ = fs::remove_file(probe);
    if !ok {
        println!("ETC: probe did not read back");
    }
    ok
}

/// `statfs(2)` and `fstatfs(2)` must describe the same filesystem: a caller
/// sizes a write from one form and performs it through the other.
///
/// The probe lives under `/etc` so the descriptor and `/` name one filesystem
/// on a RAM root too, where `durable_dir()` would be a second mount.
fn statfs_agrees_with_fstatfs() -> bool {
    let probe = "/etc/.statfs-probe\0";
    if let Err(e) = fs::write(&probe[..probe.len() - 1], b"x") {
        println!("STATFS: probe create failed: {e}");
        return false;
    }
    let by_path = fs_syscall::statfs_path(b"/\0".as_ptr() as *const c_char);
    let fd = fs_syscall::open_path(probe.as_ptr() as *const c_char, O_RDONLY);
    let by_fd = fd.and_then(|fd| fs_syscall::fstatfs(fd.raw()));
    let _ = fs::remove_file(&probe[..probe.len() - 1]);

    let (by_path, by_fd) = match (by_path, by_fd) {
        (Ok(p), Ok(f)) => (p, f),
        (Err(e), _) => {
            println!("STATFS: statfs(\"/\") failed: {e}");
            return false;
        }
        (_, Err(e)) => {
            println!("STATFS: fstatfs failed: {e}");
            return false;
        }
    };

    if by_path.f_bsize == 0 {
        println!("STATFS: f_bsize is zero — a caller cannot size anything from that");
        return false;
    }
    // Free counts are live; the filesystem's identity and geometry are not.
    if (
        by_path.f_type,
        by_path.f_bsize,
        by_path.f_blocks,
        by_path.f_files,
    ) != (by_fd.f_type, by_fd.f_bsize, by_fd.f_blocks, by_fd.f_files)
    {
        println!(
            "STATFS: path and fd disagree: type {:#x}/{:#x} bsize {}/{} blocks {}/{} files {}/{}",
            by_path.f_type,
            by_fd.f_type,
            by_path.f_bsize,
            by_fd.f_bsize,
            by_path.f_blocks,
            by_fd.f_blocks,
            by_path.f_files,
            by_fd.f_files,
        );
        return false;
    }
    if by_path.f_bavail > by_path.f_bfree {
        println!("STATFS: f_bavail exceeds f_bfree — the reserve was not subtracted");
        return false;
    }
    true
}

/// The block reserve (`s_r_blocks_count`) is what stops an unprivileged writer
/// denying the disk to the system.
///
/// The reserve is uid 0's, so the [`FILL_ARG`] child runs as uid 1000. It
/// writes until refused and exits **leaving its filler in place**, and
/// `f_bavail` must read zero: one process may take all but the reserve. The
/// discriminating observation is then `f_bfree`: with a reserve the refused
/// blocks are still free; on a disk that simply filled, nothing is. An entitled
/// writer spending the reserve is `slopos_fs`'s
/// `test_ext4_reserve_refuses_unprivileged_allocation`.
fn the_disk_reserve_refuses_an_unprivileged_filler() -> bool {
    if !root_persists() {
        return true;
    }
    let _ = fs::create_dir(FILLER_DIR);
    if let Err(e) = std::os::unix::fs::chown(FILLER_DIR, Some(FILLER_UID), Some(FILLER_UID)) {
        println!("RESERVE: could not hand {FILLER_DIR} to uid {FILLER_UID}: {e}");
        return false;
    }
    let path = format!("{FILLER_DIR}/filler");
    let _ = fs::remove_file(&path);
    let verdict = match spawn_filler(&path) {
        0 => match fs_syscall::statfs_path(b"/\0".as_ptr() as *const c_char) {
            Ok(stats) if stats.f_bavail != 0 => Err(format!(
                "one filler was refused with {} blocks still available",
                stats.f_bavail
            )),
            Ok(stats) if stats.f_bfree == 0 => {
                Err("the disk filled to its last block: nothing was held back".to_string())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(format!("statfs(\"/\") failed: {e}")),
        },
        rc => Err(format!("unprivileged filler {path} exited {rc}")),
    };
    let _ = fs::remove_file(&path);
    let _ = fs::remove_dir(FILLER_DIR);
    match verdict {
        Ok(()) => true,
        Err(why) => {
            println!("RESERVE: {why}");
            false
        }
    }
}

const FILLER_DIR: &str = "/var/reserve-fillers";
const FILLER_UID: u32 = 1000;

/// Run this binary as a [`FILL_ARG`] child of uid [`FILLER_UID`].
fn spawn_filler(path: &str) -> i32 {
    use std::os::unix::process::CommandExt;

    match std::process::Command::new("/bin/persist_test")
        .arg0("persist_test")
        .arg(FILL_ARG)
        .arg(path)
        .uid(FILLER_UID)
        .gid(FILLER_UID)
        .status()
    {
        Ok(status) => status.code().unwrap_or(-1),
        Err(e) => {
            println!("RESERVE: could not run a filler: {e}");
            -1
        }
    }
}

/// `lsattr`'s and `chattr`'s ioctls on the disk root: a new file is extent-mapped,
/// `nodump` sticks, append-only is refused, and only a `Seal` holder moves the seal.
fn inode_flags_follow_chattr() -> bool {
    use slopos_abi::fs::inode_flags::{FS_APPEND_FL, FS_EXTENT_FL, FS_IMMUTABLE_FL, FS_NODUMP_FL};
    use slopos_userland::syscall::SyscallError;
    use std::os::fd::AsRawFd;

    if !root_persists() {
        return true;
    }
    let path = unique_probe_path("chattr");
    let file = match File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            println!("CHATTR: create failed: {e}");
            return false;
        }
    };
    let fd = file.as_raw_fd();
    let mut failures = Vec::new();
    let flags = fs_syscall::inode_flags(fd).unwrap_or_else(|e| {
        failures.push(format!("FS_IOC_GETFLAGS: {e}"));
        0
    });
    if flags & FS_EXTENT_FL == 0 || flags & FS_IMMUTABLE_FL != 0 {
        failures.push(format!(
            "a new file reads {flags:#x}, want extents and no seal"
        ));
    }
    if let Err(e) = fs_syscall::set_inode_flags(fd, flags | FS_NODUMP_FL) {
        failures.push(format!("setting nodump: {e}"));
    }
    if fs_syscall::inode_flags(fd).map(|f| f & FS_NODUMP_FL) != Ok(FS_NODUMP_FL) {
        failures.push("nodump did not stick".to_string());
    }
    let unhonoured = fs_syscall::set_inode_flags(fd, flags | FS_APPEND_FL);
    if unhonoured != Err(SyscallError::EOPNOTSUPP) {
        failures.push(format!("append-only gave {unhonoured:?}, want EOPNOTSUPP"));
    }
    match unprivileged_seal(&path) {
        0 => {}
        rc => failures.push(format!("the unprivileged seal attempt exited {rc}")),
    }
    let sealed = flags | FS_NODUMP_FL | FS_IMMUTABLE_FL;
    if let Err(e) = fs_syscall::set_inode_flags(fd, sealed) {
        failures.push(format!("sealing as a Seal holder: {e}"));
    }
    if fs::OpenOptions::new().write(true).open(&path).is_ok() {
        failures.push("a sealed file opened for writing".to_string());
    }
    if let Err(e) = fs_syscall::set_inode_flags(fd, flags) {
        failures.push(format!("unsealing: {e}"));
    }
    drop(file);
    if fs::remove_file(&path).is_err() {
        failures.push("the unsealed file could not be removed".to_string());
    }
    for failure in &failures {
        println!("CHATTR: {failure}");
    }
    failures.is_empty()
}

/// Spawn this binary, delegating nothing and so holding no `Seal`, to try
/// sealing `path`.
fn unprivileged_seal(path: &str) -> i32 {
    use slopos_abi::task::{TASK_FLAG_USER_MODE, TaskPriority};
    use slopos_userland::syscall::process;

    let stdio = [
        process::clone_fd(0, 0),
        process::clone_fd(1, 1),
        process::clone_fd(2, 2),
    ];
    let target = format!("{path}\0");
    let argv = [
        b"persist_test\0".as_ptr(),
        SEAL_ARG.as_ptr(),
        target.as_ptr(),
    ];
    let tid = process::spawn_path_with_actions(
        b"/bin/persist_test",
        &argv,
        TaskPriority::Normal,
        TASK_FLAG_USER_MODE,
        &stdio,
        0,
    );
    if tid <= 0 {
        return -1;
    }
    process::wait_exit_code(tid as u32)
}

/// The unprivileged half: exit 0 when sealing `path` is refused with `EPERM`.
fn seal_refused(path: &str) -> i32 {
    use slopos_abi::fs::inode_flags::FS_IMMUTABLE_FL;
    use slopos_userland::syscall::SyscallError;
    use std::os::fd::AsRawFd;

    let Ok(file) = File::open(path) else {
        return 2;
    };
    let Ok(flags) = fs_syscall::inode_flags(file.as_raw_fd()) else {
        return 3;
    };
    match fs_syscall::set_inode_flags(file.as_raw_fd(), flags | FS_IMMUTABLE_FL) {
        Err(SyscallError::EPERM) => 0,
        Ok(()) => 4,
        Err(_) => 5,
    }
}

/// A `MAP_SHARED` mapping and `read(2)` agree in both directions: the mapping
/// shows the file's bytes, and a store through it is what a later `read(2)`
/// returns.
fn mmap_shared_file_is_coherent_with_read() -> bool {
    const BODY: &[u8] = b"mmap-shared-original-contents-0123456789";
    const STORED: &[u8] = b"STORED";

    let path = unique_probe_path("mmap-shared");
    if let Err(e) = fs::write(&path, BODY) {
        println!("MMAP: create failed: {e}");
        return false;
    }
    let mut path_z = path.clone();
    path_z.push('\0');
    let Ok(fd) = fs_syscall::open_path(path_z.as_ptr() as *const c_char, O_RDWR) else {
        println!("MMAP: open failed");
        return false;
    };

    let base = memory::mmap(
        0,
        BODY.len() as u64,
        PROT_READ | PROT_WRITE,
        MAP_SHARED,
        fd.raw() as i64,
        0,
    );
    if base == 0 || (base as i64) < 0 {
        println!("MMAP: MAP_SHARED of a regular file was refused ({base:#x})");
        return false;
    }

    let mapped_matches = read_mapping(base, BODY.len()) == BODY;
    store_through(base, STORED);
    let synced = memory::msync(base, BODY.len() as u64, MS_SYNC);
    let _ = memory::munmap(base, BODY.len() as u64);
    let _ = fs_syscall::close_fd(fd);

    let readback = fs::read(&path).unwrap_or_default();
    let _ = fs::remove_file(&path);

    if !mapped_matches {
        println!("MMAP: the mapping did not show the file's bytes");
        return false;
    }
    if synced != 0 {
        println!("MMAP: msync(MS_SYNC) failed: {synced}");
        return false;
    }
    if readback.len() != BODY.len() {
        println!(
            "MMAP: read back {} bytes, expected {}",
            readback.len(),
            BODY.len()
        );
        return false;
    }
    if &readback[..STORED.len()] != STORED {
        println!("MMAP: read(2) did not see the bytes stored through the mapping");
        return false;
    }
    if readback[STORED.len()..] != BODY[STORED.len()..] {
        println!("MMAP: the store clobbered bytes outside its own range");
        return false;
    }
    true
}

/// A file that keeps a name stays mapped after losing another, including the
/// pages nobody had touched yet: rustc's incremental cache hard-links a
/// session's files and deletes the old names while the new ones are mapped.
fn mmap_survives_losing_one_of_two_names() -> bool {
    const BODY: &[u8] = b"mmap-linked-original-contents-klmnopqrst";

    let path = unique_probe_path("mmap-linked");
    let second = unique_probe_path("mmap-linked-second");
    if let Err(e) = fs::write(&path, BODY) {
        println!("MMAP: create failed: {e}");
        return false;
    }
    let mut path_z = path.clone();
    path_z.push('\0');
    let Ok(fd) = fs_syscall::open_path(path_z.as_ptr() as *const c_char, O_RDONLY) else {
        println!("MMAP: open failed");
        let _ = fs::remove_file(&path);
        return false;
    };
    let base = memory::mmap(
        0,
        BODY.len() as u64,
        PROT_READ,
        MAP_PRIVATE,
        fd.raw() as i64,
        0,
    );
    let _ = fs_syscall::close_fd(fd);
    if base == 0 || (base as i64) < 0 {
        println!("MMAP: MAP_PRIVATE of a regular file was refused ({base:#x})");
        let _ = fs::remove_file(&path);
        return false;
    }

    let relinked = fs::hard_link(&path, &second).and_then(|()| fs::remove_file(&path));
    let seen = relinked.is_ok().then(|| read_mapping(base, BODY.len()));
    let _ = memory::munmap(base, BODY.len() as u64);
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(&second);

    match seen {
        Some(bytes) if bytes == BODY => true,
        Some(_) => {
            println!("MMAP: the mapping lost the file's bytes with its first name");
            false
        }
        None => {
            println!("MMAP: link then unlink failed: {:?}", relinked.err());
            false
        }
    }
}

/// A `MAP_PRIVATE` mapping is populated from the same authority, and a store
/// through it never reaches the file.
fn mmap_private_file_keeps_its_store_private() -> bool {
    const BODY: &[u8] = b"mmap-private-original-contents-abcdefghij";
    const STORED: &[u8] = b"PRIVATE";

    let path = unique_probe_path("mmap-private");
    if let Err(e) = fs::write(&path, BODY) {
        println!("MMAP: create failed: {e}");
        return false;
    }
    let mut path_z = path.clone();
    path_z.push('\0');
    let Ok(fd) = fs_syscall::open_path(path_z.as_ptr() as *const c_char, O_RDWR) else {
        println!("MMAP: open failed");
        return false;
    };

    let base = memory::mmap(
        0,
        BODY.len() as u64,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE,
        fd.raw() as i64,
        0,
    );
    if base == 0 || (base as i64) < 0 {
        println!("MMAP: MAP_PRIVATE of a regular file was refused ({base:#x})");
        return false;
    }

    let mapped_matches = read_mapping(base, BODY.len()) == BODY;
    store_through(base, STORED);
    let stored_visible = read_mapping(base, STORED.len()) == STORED;
    let _ = memory::munmap(base, BODY.len() as u64);
    let _ = fs_syscall::close_fd(fd);

    let readback = fs::read(&path).unwrap_or_default();
    let _ = fs::remove_file(&path);

    if !mapped_matches {
        println!("MMAP: the private mapping did not show the file's bytes");
        return false;
    }
    if !stored_visible {
        println!("MMAP: a store through a private mapping was not readable back");
        return false;
    }
    if readback != BODY {
        println!("MMAP: a private store reached the file");
        return false;
    }
    true
}

/// A read-only descriptor cannot be turned into write access to the file:
/// neither by a shared writable `mmap` nor by `mprotect` afterwards. A private
/// writable mapping stays legal, since its store never reaches the file.
fn mmap_shared_write_needs_a_writable_descriptor() -> bool {
    const BODY: &[u8] = b"mmap-mode-gate-contents";

    let path = unique_probe_path("mmap-mode");
    if let Err(e) = fs::write(&path, BODY) {
        println!("MMAP: create failed: {e}");
        return false;
    }
    let mut path_z = path.clone();
    path_z.push('\0');
    let Ok(fd) = fs_syscall::open_path(path_z.as_ptr() as *const c_char, O_RDONLY) else {
        println!("MMAP: open failed");
        return false;
    };

    let len = BODY.len() as u64;
    let raw = fd.raw() as i64;
    let mut ok = true;

    let refused = memory::mmap(0, len, PROT_READ | PROT_WRITE, MAP_SHARED, raw, 0);
    if refused != 0 && (refused as i64) > 0 {
        println!("MMAP: a read-only descriptor mapped shared-writable");
        let _ = memory::munmap(refused, len);
        ok = false;
    }

    let private = memory::mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, raw, 0);
    if private == 0 || (private as i64) < 0 {
        println!("MMAP: a private writable mapping of a read-only fd was refused ({private:#x})");
        ok = false;
    } else {
        if read_mapping(private, BODY.len()) != BODY {
            println!("MMAP: the private mapping did not show the file's bytes");
            ok = false;
        }
        let _ = memory::munmap(private, len);
    }

    let shared_ro = memory::mmap(0, len, PROT_READ, MAP_SHARED, raw, 0);
    if shared_ro == 0 || (shared_ro as i64) < 0 {
        println!("MMAP: a read-only shared mapping was refused ({shared_ro:#x})");
        ok = false;
    } else {
        if memory::mprotect(shared_ro, len, PROT_READ | PROT_WRITE) == 0 {
            println!("MMAP: mprotect widened a shared file mapping to writable");
            ok = false;
        }
        let _ = memory::munmap(shared_ro, len);
    }

    let _ = fs_syscall::close_fd(fd);
    let _ = fs::remove_file(&path);
    ok
}

/// A truncation under a live mapping is not undone by that mapping's
/// writeback: the page set is unkeyed before the size changes.
fn truncate_under_a_mapping_stays_truncated() -> bool {
    const BODY: &[u8] = b"mmap-truncate-original-contents";

    let path = unique_probe_path("mmap-trunc");
    if let Err(e) = fs::write(&path, BODY) {
        println!("MMAP: create failed: {e}");
        return false;
    }
    let mut path_z = path.clone();
    path_z.push('\0');
    let Ok(fd) = fs_syscall::open_path(path_z.as_ptr() as *const c_char, O_RDWR) else {
        println!("MMAP: open failed");
        return false;
    };

    let len = BODY.len() as u64;
    let base = memory::mmap(
        0,
        len,
        PROT_READ | PROT_WRITE,
        MAP_SHARED,
        fd.raw() as i64,
        0,
    );
    if base == 0 || (base as i64) < 0 {
        println!("MMAP: MAP_SHARED of a regular file was refused ({base:#x})");
        let _ = fs_syscall::close_fd(fd);
        let _ = fs::remove_file(&path);
        return false;
    }
    store_through(base, b"CLOBBER");

    let truncated = fs_syscall::truncate_path(path_z.as_ptr() as *const c_char, 0);
    let synced = memory::msync(base, len, MS_SYNC);
    let _ = memory::munmap(base, len);
    let _ = fs_syscall::close_fd(fd);
    let _ = fs_syscall::sync();

    let readback = fs::read(&path).unwrap_or_default();
    let _ = fs::remove_file(&path);

    if truncated.is_err() {
        println!("MMAP: truncate of a mapped file failed");
        return false;
    }
    if synced != 0 {
        println!("MMAP: msync after a truncate failed: {synced}");
        return false;
    }
    if !readback.is_empty() {
        println!(
            "MMAP: a mapping's writeback resurrected {} bytes over a truncate",
            readback.len()
        );
        return false;
    }
    true
}

const PAGE: usize = 4096;

/// A mapping of a scratch file, both gone with it.
struct Mapped {
    path: String,
    file: Option<File>,
    base: u64,
    len: usize,
}

impl Mapped {
    fn new(tag: &str, body: &[u8], pages: usize, prot: u64) -> Option<Mapped> {
        let path = unique_probe_path(tag);
        fs::write(&path, body).ok()?;
        let file = File::options().read(true).write(true).open(&path).ok()?;
        let len = pages * PAGE;
        let base = map_file(&file, len, prot)?;
        Some(Mapped {
            path,
            file: Some(file),
            base,
            len,
        })
    }

    fn unmap(&mut self) {
        if self.base != 0 {
            let _ = memory::munmap(self.base, self.len as u64);
            self.base = 0;
        }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        self.unmap();
        let _ = fs::remove_file(&self.path);
    }
}

fn map_file(file: &File, len: usize, prot: u64) -> Option<u64> {
    let base = memory::mmap(0, len as u64, prot, MAP_SHARED, file.as_raw_fd() as i64, 0);
    (base != 0 && base as i64 > 0).then_some(base)
}

/// A futex word in a mapped file is compared, not refused, though its page is
/// still only in the file.
fn a_futex_word_is_read_from_its_file() -> bool {
    let Some(map) = Mapped::new("mmap-futex", &[7u8; 2 * PAGE], 2, PROT_READ) else {
        return false;
    };
    let futex = |page: usize, op: u64| {
        // SAFETY: both words lie in the live mapping; the timeout, or count of
        // waiters to move, is 0.
        unsafe {
            slopos_slibc::pal::raw::syscall6(
                SYSCALL_FUTEX,
                map.base + (page * PAGE) as u64,
                op | FUTEX_PRIVATE_FLAG,
                1,
                0,
                map.base,
                1,
            )
        }
    };
    let got = (
        futex(0, FUTEX_WAIT) as i64,
        futex(1, FUTEX_CMP_REQUEUE) as i64,
    );
    let differs = i64::from(Errno::EAGAIN.raw());
    if got != (differs, differs) {
        println!("MMAP: a futex word not yet read in answered {got:?}");
        return false;
    }
    true
}

/// What a mapping stored stays through a change of the file's length that
/// keeps it, whichever way the length goes.
fn a_truncate_keeps_the_stores_it_does_not_cut() -> bool {
    let keeps = |tag, pages: u64| {
        let mut map = Mapped::new(tag, &[b'o'; 2 * PAGE], 2, PROT_READ | PROT_WRITE)?;
        store_through(map.base, b"STORED");
        map.file.as_ref()?.set_len(pages * PAGE as u64).ok()?;
        if pages > 2 {
            // Growing cuts nothing off: the mapping still writes the file.
            store_through(map.base + PAGE as u64, b"LATER");
        }
        map.unmap();
        let now = fs::read(&map.path).ok()?;
        let later = pages <= 2 || now.get(PAGE..PAGE + 5) == Some(b"LATER");
        Some(now.len() == pages as usize * PAGE && now.starts_with(b"STORED") && later)
    };
    let kept = (keeps("mmap-grow", 3), keeps("mmap-shrink", 1));
    if kept != (Some(true), Some(true)) {
        println!("MMAP: stores kept over (a longer, a shorter) length: {kept:?}");
        return false;
    }
    true
}

/// A file with no name and no descriptor left is still its mapping's: a page
/// nobody had touched can be read, and the number is nobody else's meanwhile.
fn a_mapping_keeps_an_unlinked_file() -> bool {
    let mut body = vec![b'1'; 40 * PAGE];
    body[39 * PAGE..].fill(b'2');
    let Some(mut map) = Mapped::new("mmap-unlinked", &body, 40, PROT_READ) else {
        return false;
    };
    let first = read_mapping(map.base, 1);
    let removed = fs::remove_file(&map.path);
    map.file = None;
    let other = unique_probe_path("mmap-unlinked-next");
    let taken = fs::write(&other, vec![b'X'; 40 * PAGE]);
    let last = read_mapping(map.base + 39 * PAGE as u64, PAGE);
    let _ = fs::remove_file(&other);
    let ok = removed.is_ok() && taken.is_ok() && first == [b'1'] && last == body[39 * PAGE..];
    if !ok {
        println!("MMAP: an unlinked file's mapping lost its bytes");
    }
    ok
}

/// The pages of a deleted file, mapped after its name was gone, are not what
/// the file that gets its inode number holds.
fn a_deleted_files_pages_answer_for_no_other() -> bool {
    for _ in 0..8 {
        let path = unique_probe_path("mmap-deleted");
        let made = fs::write(&path, [b'D'; PAGE]).and_then(|()| File::open(&path));
        let Ok(file) = made else { return false };
        let _ = fs::remove_file(&path);
        let Some(base) = map_file(&file, PAGE, PROT_READ) else {
            return false;
        };
        let _ = read_mapping(base, 1);
        let _ = memory::munmap(base, PAGE as u64);
        drop(file);
        // The free is the flusher's; the next file takes the lowest number.
        let _ = fs_syscall::sync();
        std::thread::sleep(std::time::Duration::from_millis(5));

        let next = unique_probe_path("mmap-next");
        let sparse = File::create(&next).and_then(|f| f.write_at(b"x", PAGE as u64));
        let now = fs::read(&next).unwrap_or_default();
        let _ = fs::remove_file(&next);
        if sparse.is_err() || now.len() != PAGE + 1 {
            return false;
        }
        if now[..PAGE].iter().any(|&b| b != 0) {
            println!("MMAP: a new file's hole read as a deleted file's bytes");
            return false;
        }
    }
    true
}

/// What a mapping stores past the end of its file is no part of it, also once
/// a write has made the file longer.
fn a_store_past_the_end_stays_out_of_the_file() -> bool {
    let Some(map) = Mapped::new("mmap-tail", b"short", 1, PROT_READ | PROT_WRITE) else {
        return false;
    };
    store_through(map.base + 20, b"BEYOND");
    let grown = map.file.as_ref().map(|f| f.write_at(b"end", 100));
    let now = fs::read(&map.path).unwrap_or_default();
    let ok = matches!(grown, Some(Ok(3)))
        && now.len() == 103
        && now.starts_with(b"short")
        && now[5..100].iter().all(|&b| b == 0);
    if !ok {
        println!("MMAP: a store past the end came into the file with a later write");
    }
    ok
}

/// A `write(2)` that has returned is what everyone reads, though another
/// thread faulted the page in while it ran.
fn a_write_is_not_hidden_by_a_fault_beside_it() -> bool {
    let path = unique_probe_path("mmap-race");
    let made = fs::write(&path, [0u8; PAGE])
        .and_then(|()| File::options().read(true).write(true).open(&path));
    let Ok(file) = made else { return false };
    let stop = AtomicBool::new(false);
    let lost = std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(base) = map_file(&file, PAGE, PROT_READ) {
                        let _ = read_mapping(base, 1);
                        let _ = memory::munmap(base, PAGE as u64);
                    }
                }
            });
        }
        let until = Instant::now() + Duration::from_millis(150);
        let mut lost = None;
        for n in 1u64.. {
            let mut seen = [0u8; 8];
            let wrote = file.write_at(&n.to_le_bytes(), 0);
            let read = file.read_at(&mut seen, 0);
            if wrote.is_err() || read.is_err() || u64::from_le_bytes(seen) != n {
                lost = Some(n);
            }
            if lost.is_some() || Instant::now() > until {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        lost
    });
    let _ = fs::remove_file(&path);
    if let Some(n) = lost {
        println!("MMAP: write {n} was hidden by a page read before it");
    }
    lost.is_none()
}

/// A file mapped through a descriptor that outlived its mount answers nothing
/// for the filesystem mounted next.
fn a_gone_mounts_pages_answer_for_no_other() -> bool {
    let dir = unique_probe_path("mmap-mount");
    let file = format!("{dir}/file");
    let target = format!("{dir}\0");
    let mounted = || fs_syscall::mount(b"", dir.as_bytes(), b"ramfs", 0).is_ok();
    let unmounted = || fs_syscall::umount2(target.as_ptr() as *const c_char, MNT_DETACH).is_ok();
    if fs::create_dir(&dir).is_err() || !mounted() {
        println!("MMAP: could not mount a scratch filesystem");
        return false;
    }
    let old = fs::write(&file, [b'O'; PAGE]).and_then(|()| File::open(&file));
    let mut ok = unmounted();
    if let Ok(old) = old {
        if let Some(base) = map_file(&old, PAGE, PROT_READ) {
            ok &= read_mapping(base, 1) == [b'O'];
            let _ = memory::munmap(base, PAGE as u64);
        } else {
            ok = false;
        }
    } else {
        ok = false;
    }
    if !ok || !mounted() {
        println!("MMAP: could not map a file of a mount that is gone");
        let _ = fs::remove_dir(&dir);
        return false;
    }
    let made = File::create(&file).and_then(|f| f.write_at(b"x", PAGE as u64));
    let now = fs::read(&file).unwrap_or_default();
    let _ = unmounted();
    let _ = fs::remove_dir(&dir);
    let clean = made.is_ok() && now.len() == PAGE + 1 && now[..PAGE].iter().all(|&b| b == 0);
    if !clean {
        println!("MMAP: a new mount's file read as one of the mount before it");
    }
    clean
}

fn read_mapping(base: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let p = (base + i as u64) as *const u8;
        out.push(unsafe { p.read_volatile() });
    }
    out
}

fn store_through(base: u64, data: &[u8]) {
    for (i, byte) in data.iter().enumerate() {
        let p = (base + i as u64) as *mut u8;
        unsafe { p.write_volatile(*byte) };
    }
}

const FILL_ARG: &str = "--fill-until-refused";
const SEAL_ARG: &[u8] = b"--seal\0";

/// The unprivileged half: fill the volume at `path` until `ENOSPC` and exit 0
/// with the filler still on disk, so the parent can ask whether anything was
/// held back. Something must have been written first, and the refusal must be
/// `ENOSPC`, or a refusal for an unrelated reason reads as the reserve
/// working. Bounded by the volume, so a write that is never refused ends this
/// process rather than the run.
fn fill_until_refused(path: &str) -> i32 {
    let volume = match fs_syscall::statfs_path(b"/\0".as_ptr() as *const c_char) {
        Ok(stats) => stats.f_blocks * stats.f_bsize as u64,
        Err(e) => {
            println!("RESERVE(child): statfs(\"/\") failed: {e}");
            return 6;
        }
    };
    let Ok(mut f) = File::create(path) else {
        println!("RESERVE(child): create {path} failed");
        return 2;
    };
    let chunk = [0xABu8; 64 * 1024];
    let mut written = 0u64;
    let mut refused = None;
    while written < volume {
        match f.write_all(&chunk) {
            Ok(()) => written += chunk.len() as u64,
            Err(e) => {
                refused = Some(e);
                break;
            }
        }
    }
    drop(f);
    match refused {
        None => {
            println!("RESERVE(child): wrote {written} bytes and was never refused");
            3
        }
        Some(_) if written == 0 => {
            println!("RESERVE(child): refused before writing anything");
            4
        }
        Some(e) if e.kind() != ErrorKind::StorageFull => {
            println!("RESERVE(child): refused after {written} bytes, not for space: {e}");
            5
        }
        Some(_) => 0,
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some(FILL_ARG), Some(path)) => std::process::exit(fill_until_refused(&path)),
        (Some("--seal"), Some(path)) => std::process::exit(seal_refused(&path)),
        _ => {}
    }
    slopos_slibc::test_harness::run(&[
        ("the_root_is_the_disk", the_root_is_the_disk),
        ("persist_roundtrip", persist_roundtrip),
        ("sync_all_mounts", sync_all_mounts),
        (
            "fsync_commits_the_written_file",
            fsync_commits_the_written_file,
        ),
        ("o_sync_write_needs_no_fsync", o_sync_write_needs_no_fsync),
        ("etc_is_writable", etc_is_writable),
        ("statfs_agrees_with_fstatfs", statfs_agrees_with_fstatfs),
        ("inode_flags_follow_chattr", inode_flags_follow_chattr),
        (
            "the_disk_reserve_refuses_an_unprivileged_filler",
            the_disk_reserve_refuses_an_unprivileged_filler,
        ),
        (
            "mmap_shared_file_is_coherent_with_read",
            mmap_shared_file_is_coherent_with_read,
        ),
        (
            "mmap_private_file_keeps_its_store_private",
            mmap_private_file_keeps_its_store_private,
        ),
        (
            "mmap_survives_losing_one_of_two_names",
            mmap_survives_losing_one_of_two_names,
        ),
        (
            "mmap_shared_write_needs_a_writable_descriptor",
            mmap_shared_write_needs_a_writable_descriptor,
        ),
        (
            "truncate_under_a_mapping_stays_truncated",
            truncate_under_a_mapping_stays_truncated,
        ),
        (
            "a_futex_word_is_read_from_its_file",
            a_futex_word_is_read_from_its_file,
        ),
        (
            "a_truncate_keeps_the_stores_it_does_not_cut",
            a_truncate_keeps_the_stores_it_does_not_cut,
        ),
        (
            "a_mapping_keeps_an_unlinked_file",
            a_mapping_keeps_an_unlinked_file,
        ),
        (
            "a_deleted_files_pages_answer_for_no_other",
            a_deleted_files_pages_answer_for_no_other,
        ),
        (
            "a_store_past_the_end_stays_out_of_the_file",
            a_store_past_the_end_stays_out_of_the_file,
        ),
        (
            "a_write_is_not_hidden_by_a_fault_beside_it",
            a_write_is_not_hidden_by_a_fault_beside_it,
        ),
        (
            "a_gone_mounts_pages_answer_for_no_other",
            a_gone_mounts_pages_answer_for_no_other,
        ),
    ]);
}
