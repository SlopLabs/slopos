use slopos_hermetic::{BootCtx, BspInit};
use slopos_ostd::klog_info;

use crate::early_init::boot_init_priority;
use slopos_core::exec;
use slopos_sched::scheduler::{
    boot_step_idle_task, boot_step_scheduler_init, boot_step_task_manager_init,
};

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use slopos_boot_core::{Guid, layout};
use slopos_drivers::block::LocateError;
use slopos_drivers::{block, crash};
use slopos_fs::blockdev::BlockDevice;
use slopos_fs::devfs::{
    DEV_NAME_MAX, devfs_name_root, devfs_register_crash_store, devfs_resolve_block_source,
};
use slopos_fs::ext4::ReadOnlyReason;
use slopos_fs::ext4_vfs::Ext4Mount;
use slopos_fs::verity::VerityStatus;
use slopos_fs::vfs::{
    MOUNT_RDONLY, VfsError, mount, unmount, vfs_claim_block_source, vfs_ext4_pool_claim,
    vfs_ext4_pool_release, vfs_register_block_layer,
};
use slopos_fs::{RootBacking, vfs_init_builtin_filesystems_with};
use slopos_ostd::KBox;
use slopos_ostd::sync::{InitFlag, OnceLock};

/// Selected root-filesystem backing, set from the `root=` cmdline knob by
/// `early_init::boot_step_boot_config_fn` (default [`ROOT_AUTO`]).
pub const ROOT_AUTO: u8 = 0;
pub const ROOT_INITRAMFS: u8 = 1;
pub const ROOT_DISK: u8 = 2;

static ROOT_MODE: AtomicU8 = AtomicU8::new(ROOT_AUTO);

/// `root=<device>`: kept as spelled, since the disks it may name are probed
/// only after the command line is read. Unset is the first disk probed that
/// is not removable.
static ROOT_DEVICE: OnceLock<&'static str> = OnceLock::new();

/// Naming a device does not force the disk root the way `root=disk` does —
/// an absent device or partition degrades to the initramfs as no disk does —
/// so this sets no [`ROOT_MODE`].
pub fn set_root_block_device(spec: &'static str) {
    ROOT_DEVICE.call_once(|| spec);
}

/// `verity=require`: a disk that is attached must come up verified, or the
/// boot step fails. No disk at all is the initramfs-only case and passes. A
/// check that can switch itself off without saying so is not a check; this is
/// how a boot asserts it is running one.
static VERITY_REQUIRED: AtomicBool = AtomicBool::new(false);

pub fn set_verity_required(required: bool) {
    VERITY_REQUIRED.store(required, Ordering::Relaxed);
}

/// Set once the initramfs is unpacked, so [`boot_step_fs_init`] demotes the ext4
/// disk to a `/mnt` secondary instead of replacing `/`.
static ROOTFS_IS_RAMFS: AtomicBool = AtomicBool::new(false);
/// The boot module's base is indexed for a disk root, which `fs init` mounts
/// it over once the disk is `/`.
static BASE_OVER_DISK: AtomicBool = AtomicBool::new(false);

pub fn set_root_mode(mode: u8) {
    ROOT_MODE.store(mode, Ordering::Relaxed);
}

static FS_HOOKS_INIT: InitFlag = InitFlag::new();

/// Idempotent: either the initramfs or the disk path may reach the VFS first.
fn register_fs_hooks() {
    if !FS_HOOKS_INIT.init_once() {
        return;
    }
    slopos_fs::fileio_register_tty_ops(&slopos_drivers::tty_file_ops::TTY_FILE_OPS);
    slopos_fs::fileio_register_socket_ops(&slopos_net::socket_file_ops::SOCKET_FILE_OPS);
    slopos_mm::filemap_hook::filemap_register_ops(slopos_fs::filemap::filemap_ops());
    slopos_fs::filemap::reclaim::start();
}

/// The block layer goes in during the *drivers* phase, not with the other FS
/// hooks: the kernel test step runs there, and a test that mounts a named
/// block device needs it before then.
fn boot_step_block_claim_fn(_ctx: &mut BootCtx<'_, BspInit>) {
    vfs_register_block_layer(&block::VFS_OPS);
}

crate::boot_init!(
    BOOT_STEP_BLOCK_CLAIM,
    drivers,
    b"block device claim\0",
    boot_step_block_claim_fn,
    flags = boot_init_priority(88)
);

/// Armed once the disks are probed, so a panic in anything after has
/// somewhere to go.
fn boot_step_crash_store_fn(_ctx: &mut BootCtx<'_, BspInit>) {
    let limine = (
        crate::limine_protocol::kernel_disk_guid(),
        crate::limine_protocol::kernel_path(),
    );
    let (Some(disk), Some(kernel)) = limine else {
        klog_info!("CRASH: the kernel came from no GPT disk; a panic leaves no record");
        return;
    };
    let booted = crash::Booted {
        kernel,
        cmdline: crate::limine_protocol::kernel_cmdline_str().unwrap_or(""),
        build: slopos_core::syscall::core_handlers::BUILD_TAG.unwrap_or("-"),
    };
    let store = match crash::arm(disk, &booted) {
        Ok(store) => store,
        Err(e) => {
            klog_info!("CRASH: no crash store on the boot disk: {:?}", e);
            return;
        }
    };
    devfs_register_crash_store(&crash::DEVFS_OPS);
    let held = (0..store.slots())
        .filter(|&slot| store.record(slot).is_some())
        .count();
    klog_info!(
        "CRASH: records go to {} ({} slots, {} held)",
        store.partition(),
        store.slots(),
        held
    );
}

crate::boot_init!(
    BOOT_STEP_CRASH_STORE,
    drivers,
    b"crash store\0",
    boot_step_crash_store_fn,
    flags = boot_init_priority(88)
);

/// Bring up the RAM-resident root from a Limine-loaded initramfs (cpio) module.
///
/// Runs before [`boot_step_fs_init`]; a no-op on the disk path, where that
/// step mounts the ext4 disk at `/` instead.
fn boot_step_rootfs_init(_ctx: &mut BootCtx<'_, BspInit>) -> i32 {
    if let crate::base::Choice::Refused { current, previous } = crate::base::choice() {
        klog_info!(
            "ROOTFS: this kernel serves base interfaces {}-{}; current is {} and previous {}",
            crate::base::SERVED.start(),
            crate::base::SERVED.end(),
            current,
            previous
        );
        return -1;
    }
    let archive = crate::base::booted();
    // Before the decision, not after: `root=auto` picks the disk, so the
    // outcome of attaching it is the input to the choice.
    let disk = attach_root_once();

    let mounted = matches!(disk, DiskAttachOutcome::Mounted(_));
    let writable_disk = matches!(disk, DiskAttachOutcome::Mounted(info) if !info.read_only);
    let use_initramfs = match ROOT_MODE.load(Ordering::Relaxed) {
        ROOT_INITRAMFS => true,
        ROOT_DISK => false,
        // A read-only disk falls back to the initramfs as a no-disk boot does:
        // nothing written to such a root survives, so preferring it buys no
        // persistence and costs a writable `/`. With no initramfs to fall back
        // to, a read-only disk is still a root.
        _ => !writable_disk && archive.is_some(),
    };
    if !use_initramfs {
        if !mounted {
            klog_info!("ROOTFS: no initramfs module and no mountable disk — no root to install");
            return -1;
        }
        klog_info!(
            "ROOTFS: root=disk — / is the ext4 disk{}",
            if writable_disk {
                ", and what it holds persists"
            } else {
                " (read-only)"
            }
        );
        if let Some(archive) = archive
            && writable_disk
        {
            if !install_base(archive) {
                return -1;
            }
            BASE_OVER_DISK.store(true, Ordering::Relaxed);
        }
        return 0;
    }

    let archive = match archive {
        Some(bytes) => bytes,
        None => {
            klog_info!("ROOTFS: root=initramfs requested but no initramfs module present");
            return -1;
        }
    };

    register_fs_hooks();

    // Explicitly ramfs: a writable disk may be initialised by now, and the
    // unpack must never land on it.
    if vfs_init_builtin_filesystems_with(RootBacking::Ramfs).is_err() {
        klog_info!("ROOTFS: failed to mount builtin filesystems");
        return -1;
    }

    match slopos_fs::unpack_cpio_into_root(archive) {
        Ok(entries) => {
            klog_info!(
                "ROOTFS: unpacked {} initramfs entries into RAM root",
                entries
            );
        }
        Err(e) => {
            klog_info!("ROOTFS: initramfs unpack failed: {:?}", e);
            return -1;
        }
    }
    if !install_base(archive) || mount_base() != 0 {
        return -1;
    }

    ROOTFS_IS_RAMFS.store(true, Ordering::Relaxed);
    0
}

fn install_base(archive: &'static [u8]) -> bool {
    match slopos_fs::basefs::BASE_FS.install(archive, &[]) {
        Ok(entries) => {
            klog_info!(
                "ROOTFS: the boot module's base holds {} entries ({} bytes)",
                entries,
                archive.len()
            );
            true
        }
        Err(e) => {
            klog_info!("ROOTFS: the boot module is no base: {:?}", e);
            false
        }
    }
}

/// Hold the directories the kernel keeps where they are, on whatever volume
/// the root and `mount=` left at their paths. One that cannot be held,
/// behind a link or on a read-only volume, is left as it is: what reads it
/// holds it to being a directory.
fn keep_dirs() {
    for dir in slopos_abi::fs::KEPT_DIRS {
        if let Err(e) = slopos_fs::vfs::init::vfs_keep_dir(dir.as_bytes()) {
            klog_info!("VFS: {} is not kept where it is: {:?}", dir, e);
        }
    }
}

fn mount_base() -> i32 {
    for dir in slopos_abi::fs::BASE_DIRS {
        match slopos_fs::vfs::init::vfs_mount_base_dir(dir.as_bytes()) {
            Ok(()) | Err(slopos_fs::vfs::VfsError::NotFound) => {}
            Err(e) => {
                klog_info!("VFS: failed to mount the base at {}: {:?}", dir, e);
                return -1;
            }
        }
    }
    klog_info!(
        "VFS: the base from the boot module is at {:?}",
        slopos_abi::fs::BASE_DIRS
    );
    0
}

/// Mount flags for the ext4 disk: read-only when the filesystem or its device
/// refuses writes, so the refusal reaches userland as `EROFS` at the VFS.
fn ext4_mount_flags(fs: &'static Ext4Mount) -> u32 {
    if fs.is_read_only() { MOUNT_RDONLY } else { 0 }
}

/// Why the root disk did not come up verified. Under `verity=require` every
/// arm is a failed boot step, not just the one that reached the trailer
/// parse.
#[derive(Debug, Clone, Copy)]
enum DiskAttachOutcome {
    NoDisk,
    Unclaimable,
    NoMemory,
    MountFailed,
    Mounted(slopos_fs::Ext4MountInfo),
}

/// The attach verdict, computed once: two boot steps need it, and
/// [`attach_root`] claims the device's exclusive write capability, which a
/// second call could not take.
static ROOT_ATTACH: OnceLock<DiskAttachOutcome> = OnceLock::new();

/// `root=initramfs` attaches no root disk: on a machine whose disks hold
/// another system, the live system mounts nothing it was not asked to.
fn attach_root_once() -> DiskAttachOutcome {
    if ROOT_MODE.load(Ordering::Relaxed) == ROOT_INITRAMFS {
        return DiskAttachOutcome::NoDisk;
    }
    ROOT_ATTACH.call_once(attach_root);
    ROOT_ATTACH
        .get()
        .copied()
        .unwrap_or(DiskAttachOutcome::NoDisk)
}

/// The pooled ext4 instance the root disk is attached to. Named here because
/// two boot steps mount it and `mount(2)` must not be able to claim it.
static ROOT_EXT4: OnceLock<&'static Ext4Mount> = OnceLock::new();

/// The instance `/` (or `/mnt`) is backed by, once [`attach_root`] has run.
fn root_ext4() -> Option<&'static Ext4Mount> {
    ROOT_EXT4.get().copied()
}

/// A device a boot step names that is not there yet may be a USB disk the
/// bus has still to enumerate: wait for it to settle, at most
/// `usb.settle_ms`.
fn await_usb(spec: &str) {
    let mut name = [0u8; DEV_NAME_MAX];
    if devfs_resolve_block_source(spec.as_bytes(), &mut name) == Err(VfsError::NotFound) {
        settle_usb(&format_args!("{} absent", spec));
    }
}

/// Wait for USB to settle, at most `usb.settle_ms`, for what `waiting` says.
fn settle_usb(waiting: &dyn core::fmt::Display) {
    let bound = slopos_drivers::usb::settle_ms();
    match slopos_drivers::usb::wait_settled(bound) {
        slopos_drivers::usb::Settle::Settled => {}
        slopos_drivers::usb::Settle::Unsettled => {
            klog_info!(
                "USB: {}; the bus still settling after {} ms",
                waiting,
                bound
            )
        }
        slopos_drivers::usb::Settle::OneCpu => {
            klog_info!("USB: {}; with one CPU the bus is not waited for", waiting)
        }
    }
}

/// The device `root=` names, else the machine's first fixed disk, claimed
/// for writing: the window and the name of the node it claimed.
fn claim_root(
    name: &mut [u8; DEV_NAME_MAX],
) -> Result<(KBox<dyn BlockDevice + Send + Sync>, usize), DiskAttachOutcome> {
    let fixed = block::first_fixed_disk();
    let (source, named) = match (ROOT_DEVICE.get(), &fixed) {
        (Some(spec), _) => {
            await_usb(spec);
            (spec.as_bytes(), true)
        }
        (None, Some(fixed)) => (fixed.as_bytes(), false),
        (None, None) => return Err(DiskAttachOutcome::NoDisk),
    };
    let shown = core::str::from_utf8(source).unwrap_or("?");
    vfs_claim_block_source(source, name).map_err(|e| match e {
        VfsError::NoSpace => DiskAttachOutcome::NoMemory,
        VfsError::NotFound | VfsError::InvalidArgument => {
            if named {
                klog_info!("FS: root={} names no usable block device ({:?})", shown, e);
            }
            DiskAttachOutcome::NoDisk
        }
        e => {
            klog_info!("FS: could not claim {}: {:?}", shown, e);
            DiskAttachOutcome::Unclaimable
        }
    })
}

/// Whether the root's disk takes writes, or would once it is repaired: not one
/// that is protected against them, or holds what this kernel does not write.
fn repair_may_help(info: &slopos_fs::Ext4MountInfo) -> bool {
    match info.read_only_reason {
        None
        | Some(
            ReadOnlyReason::ErrorsRecorded
            | ReadOnlyReason::NotCleanlyUnmounted
            | ReadOnlyReason::NeedsRecovery,
        ) => true,
        // Found past the superblock, on a volume whose attestation still counts:
        // a repair writes beneath it.
        Some(ReadOnlyReason::JournalUnusable | ReadOnlyReason::ErrorsRemountRo) => {
            matches!(info.verity, VerityStatus::Absent)
        }
        Some(
            ReadOnlyReason::Requested
            | ReadOnlyReason::DeviceWriteProtected
            | ReadOnlyReason::UnsupportedFeature,
        ) => false,
    }
}

fn attach_root() -> DiskAttachOutcome {
    let mut buf = [0u8; DEV_NAME_MAX];
    let (window, len) = match claim_root(&mut buf) {
        Ok(claimed) => claimed,
        Err(outcome) => return outcome,
    };
    let name = core::str::from_utf8(&buf[..len]).unwrap_or("?");
    let Some(fs) = vfs_ext4_pool_claim() else {
        klog_info!("FS: no ext4 instance left for the root disk");
        return DiskAttachOutcome::NoMemory;
    };
    match fs.attach(window, false) {
        Ok(info) => {
            klog_info!("FS: the root disk is {}", name);
            if repair_may_help(&info) {
                devfs_name_root(&buf[..len]);
            }
            ROOT_EXT4.call_once(|| fs);
            DiskAttachOutcome::Mounted(info)
        }
        Err(e) => {
            klog_info!("FS: {} found but ext4 init failed: {:?}", name, e);
            // One nobody named may be anybody's.
            if ROOT_DEVICE.get().is_some() {
                devfs_name_root(&buf[..len]);
            }
            vfs_ext4_pool_release(fs, false);
            DiskAttachOutcome::MountFailed
        }
    }
}

fn boot_step_fs_init(_ctx: &mut BootCtx<'_, BspInit>) -> i32 {
    register_fs_hooks();

    let outcome = attach_root_once();
    if let DiskAttachOutcome::Mounted(info) = outcome {
        klog_info!(
            "FS: ext4 initialized from the root disk ({}, verity {})",
            if info.read_only {
                "read-only"
            } else {
                "read-write"
            },
            match info.verity {
                VerityStatus::Absent => "absent",
                VerityStatus::Verified { .. } => "enabled",
                VerityStatus::VerifiedWritable { .. } => "enabled (writable)",
            },
        );
        if info.orphans_drained > 0 {
            klog_info!(
                "FS: reclaimed {} inode(s) the previous boot left unlinked-but-open",
                info.orphans_drained
            );
        }
        if info.check_overdue {
            klog_info!(
                "FS: the image is due a full check by its own mount-count or check-interval \
                 rule — run `e2fsck -f` on the host"
            );
        }
    }
    // Absence is not an error: on real hardware the root came from the
    // initramfs. A disk that is there, though, must come up verified when the
    // boot said so — and a disk that is there but could not be mounted is
    // exactly the case the knob exists to catch.
    if VERITY_REQUIRED.load(Ordering::Relaxed) {
        let verified = matches!(
            outcome,
            DiskAttachOutcome::NoDisk
                | DiskAttachOutcome::Mounted(slopos_fs::Ext4MountInfo {
                    verity: VerityStatus::Verified { .. },
                    ..
                })
                | DiskAttachOutcome::Mounted(slopos_fs::Ext4MountInfo {
                    verity: VerityStatus::VerifiedWritable { .. },
                    ..
                })
        );
        if !verified {
            klog_info!(
                "FS: verity=require but the root disk is not verified: {:?}",
                outcome
            );
            return -1;
        }
    }

    if ROOTFS_IS_RAMFS.load(Ordering::Relaxed) {
        if let Some(fs) = root_ext4() {
            let flags = ext4_mount_flags(fs);
            match mount(b"/mnt", fs, flags) {
                Ok(_) => klog_info!(
                    "VFS: mounted ext4 at /mnt (secondary, {})",
                    if flags & MOUNT_RDONLY != 0 {
                        "read-only"
                    } else {
                        "read-write"
                    },
                ),
                Err(e) => klog_info!("VFS: failed to mount ext4 at /mnt: {:?}", e),
            }
        }
        return 0;
    }

    let root = root_ext4().map_or(RootBacking::Ramfs, RootBacking::Ext4);
    if vfs_init_builtin_filesystems_with(root).is_ok() {
        if let Some(fs) = root_ext4() {
            // The kernel-test phase may already have mounted RamFs at `/` and
            // tripped the one-shot init flag, so the call above returned without
            // mounting ext4.
            let _ = unmount(b"/");
            let flags = ext4_mount_flags(fs);
            match mount(b"/", fs, flags) {
                Ok(_) => {
                    if flags & MOUNT_RDONLY == 0 {
                        slopos_ostd::boot_flags::set_flag(
                            slopos_ostd::boot_flags::BOOT_FLAG_ROOT_PERSISTENT,
                        );
                    }
                    klog_info!(
                        "VFS: mounted / (ext4, {}), /tmp and /run (ramfs), /dev (devfs), /dev/shm (ramfs)",
                        if flags & MOUNT_RDONLY != 0 {
                            "read-only"
                        } else {
                            "read-write"
                        },
                    );
                    if BASE_OVER_DISK.load(Ordering::Relaxed) && mount_base() != 0 {
                        return -1;
                    }
                }
                Err(e) => {
                    klog_info!("VFS: failed to install ext4 root: {:?}", e);
                    return -1;
                }
            }
        } else {
            klog_info!("VFS: mounted /tmp and /run (ramfs), /dev (devfs), /dev/shm (ramfs)");
        }
    } else {
        klog_info!("VFS: failed to mount builtin filesystems");
        return -1;
    }

    0
}

/// `mount=<source>:<path>`, repeatable and applied in cmdline order, so a later
/// entry may mount inside an earlier one. Each is an ext4 mount through the
/// same path `mount(2)` takes; a failure is one line and the boot goes on, as
/// an absent `root=` device does. The kept directories are held after them,
/// so a `/var` of its own holds the store.
fn boot_step_cmdline_mounts_fn(_ctx: &mut BootCtx<'_, BspInit>) {
    let cmdline = crate::early_init::boot_get_cmdline();
    for token in cmdline.iter().flat_map(|c| c.split_ascii_whitespace()) {
        if let Some(spec) = token.strip_prefix("mount=") {
            apply_cmdline_mount(spec);
        }
    }
    keep_dirs();
}

#[inline(never)]
fn apply_cmdline_mount(spec: &str) {
    let Some((source, path)) = crate::early_init::parse_mount_option(spec) else {
        klog_info!(
            "MOUNT: mount={} ignored (want <device>|LABEL=<label>:/<path>)",
            spec
        );
        return;
    };
    await_usb(source);
    match slopos_core::syscall::fs::mount_handlers::mount_apply_at(
        source.as_bytes(),
        path.as_bytes(),
        b"/",
        b"ext4",
        0,
        &slopos_fs::vfs::Subject::KERNEL,
    ) {
        Ok(()) => {
            let read_only = slopos_fs::vfs::canon::canonicalise(path.as_bytes())
                .ok()
                .and_then(|canon| slopos_fs::vfs::mount_at(canon.as_bytes()))
                .is_some_and(|m| m.read_only());
            klog_info!(
                "MOUNT: {} at {} (ext4, {})",
                source,
                path,
                if read_only { "read-only" } else { "read-write" }
            );
        }
        Err(e) => klog_info!("MOUNT: mount={} failed ({:?}); continuing", spec, e),
    }
}

/// Serve the install medium when the loader carried one: the `install`
/// module's archive, with the kernel and base it booted at
/// [`layout::MEDIUM_KERNEL`] and [`layout::MEDIUM_BASE`], read-only at
/// [`layout::MEDIUM_DIR`], then its payload. The loader keeps the archive,
/// kernel and base mapped, so nothing is copied.
fn boot_step_install_medium_fn(_ctx: &mut BootCtx<'_, BspInit>) {
    let Some(archive) = crate::limine_protocol::install_archive() else {
        return;
    };
    let (Some(kernel), Some(base)) = (crate::limine_protocol::kernel_file(), crate::base::booted())
    else {
        klog_info!("INSTALL: the medium came without a kernel file or a base; not served");
        return;
    };
    let medium = &slopos_fs::basefs::MEDIUM_FS;
    let files = [
        (layout::MEDIUM_KERNEL.as_bytes(), kernel),
        (layout::MEDIUM_BASE.as_bytes(), base),
    ];
    let entries = match medium.install(archive, &files) {
        Ok(entries) => entries,
        Err(e) => {
            klog_info!("INSTALL: the install module is no medium: {:?}", e);
            return;
        }
    };
    match slopos_fs::vfs::init::vfs_mount_readonly(layout::MEDIUM_DIR.as_bytes(), medium) {
        Ok(()) => {
            slopos_ostd::boot_flags::set_flag(slopos_ostd::boot_flags::BOOT_FLAG_MEDIUM);
            klog_info!(
                "INSTALL: the medium is at {} ({} entries, {} bytes)",
                layout::MEDIUM_DIR,
                entries,
                archive.len()
            );
        }
        Err(e) => {
            klog_info!(
                "INSTALL: the medium could not be mounted at {}: {:?}",
                layout::MEDIUM_DIR,
                e
            );
            return;
        }
    }
    mount_payload();
}

/// The medium's payload, read-only and pinned at [`layout::PAYLOAD_DIR`]: the
/// one partition of the payload type on the one disk whose GPT carries the
/// disk GUID the medium records. Its read claim, held for the boot, keeps any
/// table re-read off that disk.
#[inline(never)]
fn mount_payload() {
    let Some(disk) = slopos_fs::basefs::MEDIUM_FS
        .file(layout::MEDIUM_DISK_GUID.as_bytes())
        .ok()
        .and_then(|text| core::str::from_utf8(text).ok())
        .and_then(|text| Guid::parse(text.trim_ascii()))
    else {
        klog_info!("INSTALL: the medium records no GPT disk GUID; no payload");
        return;
    };
    // Settled even when a disk carries the GUID already, so a second one makes
    // the choice ambiguous rather than first come.
    settle_usb(&"looking for the install medium's payload");
    let located = match block::locate_partition(disk, layout::PAYLOAD_TYPE) {
        Ok(located) => located,
        Err(LocateError::NoDisk) => {
            klog_info!(
                "INSTALL: no disk carries the medium's GPT disk GUID {}; no payload",
                disk
            );
            return;
        }
        Err(LocateError::NoPartition) => {
            klog_info!("INSTALL: the medium's disk carries no payload");
            return;
        }
        Err(LocateError::Ambiguous) => {
            klog_info!(
                "INSTALL: the medium's GPT disk GUID {} names two disks, or its disk two payloads; none is mounted",
                disk
            );
            return;
        }
    };
    let device = match block::claim_read(located.partition.as_bytes()) {
        Ok(device) => device,
        Err(e) => {
            klog_info!(
                "INSTALL: the payload {} could not be claimed: {:?}",
                located.partition,
                e
            );
            return;
        }
    };
    if block::locate_partition(disk, layout::PAYLOAD_TYPE) != Ok(located) {
        klog_info!(
            "INSTALL: the payload {} moved while it was claimed",
            located.partition
        );
        return;
    }
    match slopos_fs::vfs::init::vfs_ext4_mount_readonly(layout::PAYLOAD_DIR.as_bytes(), device) {
        Ok(_) => klog_info!(
            "INSTALL: the payload {} is at {} ({} bytes)",
            located.partition,
            layout::PAYLOAD_DIR,
            located.len
        ),
        Err(e) => klog_info!(
            "INSTALL: the payload {} could not be mounted at {}: {:?}",
            located.partition,
            layout::PAYLOAD_DIR,
            e
        ),
    }
}

fn boot_step_init_launch(_ctx: &mut BootCtx<'_, BspInit>) -> i32 {
    match exec::launch_init() {
        Ok(task_id) => {
            klog_info!("USERLAND: launched /sbin/init as task {}", task_id);
            0
        }
        Err(err) => {
            klog_info!("USERLAND: failed to launch /sbin/init ({:?})", err);
            -1
        }
    }
}

crate::boot_init!(
    BOOT_STEP_TASK_MANAGER,
    services,
    b"task manager\0",
    boot_step_task_manager_init,
    fallible,
    flags = boot_init_priority(20)
);
crate::boot_init!(
    BOOT_STEP_SCHEDULER,
    services,
    b"scheduler\0",
    boot_step_scheduler_init,
    fallible,
    flags = boot_init_priority(30)
);
crate::boot_init!(
    BOOT_STEP_IDLE_TASK,
    services,
    b"idle task\0",
    boot_step_idle_task,
    fallible,
    flags = boot_init_priority(50)
);
crate::boot_init!(
    BOOT_STEP_ROOTFS_INIT,
    services,
    b"initramfs root\0",
    boot_step_rootfs_init,
    fallible,
    flags = boot_init_priority(54)
);
crate::boot_init!(
    BOOT_STEP_FS_INIT,
    services,
    b"fs init\0",
    boot_step_fs_init,
    fallible,
    flags = boot_init_priority(55)
);
crate::boot_init!(
    BOOT_STEP_CMDLINE_MOUNTS,
    services,
    b"cmdline mounts\0",
    boot_step_cmdline_mounts_fn,
    flags = boot_init_priority(56)
);
crate::boot_init!(
    BOOT_STEP_INSTALL_MEDIUM,
    services,
    b"install medium\0",
    boot_step_install_medium_fn,
    flags = boot_init_priority(57)
);
crate::boot_init!(
    BOOT_STEP_INIT_LAUNCH,
    services,
    b"launch /sbin/init\0",
    boot_step_init_launch,
    fallible,
    flags = boot_init_priority(58)
);

fn boot_step_mark_kernel_ready_fn(_ctx: &mut BootCtx<'_, BspInit>) {
    klog_info!("Kernel core services initialized.");
}

crate::boot_init!(
    BOOT_STEP_MARK_READY,
    services,
    b"mark ready\0",
    boot_step_mark_kernel_ready_fn,
    flags = boot_init_priority(60)
);
