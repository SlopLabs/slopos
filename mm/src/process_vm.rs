use core::ops::ControlFlow;
use slopos_ostd::lock_class;

use slopos_abi::Errno;
use slopos_abi::quota::CommitPagesAxis;
use slopos_ostd::KVec;
use slopos_ostd::handle::{Handle, HandleError, PROCESS_VM_SLOT_BITS};
use slopos_ostd::mm::KArc;
use slopos_ostd::mm::frame::{AnonymousMeta, FrameReturnBatch, RingMeta};
use slopos_ostd::mm::page_property::PageProperty;
use slopos_ostd::mm::uframe::{AnyUFrameMeta, UFrame};
use slopos_ostd::mm::vm_space::{LeafAge, MapError, VmSpace};
use slopos_ostd::panic::AbortOnUnwind;
use slopos_ostd::process::quota::Reservation;
use slopos_ostd::process::{AccountId, Process, ProcessId, Program};

use slopos_abi::addr::{PhysAddr, VirtAddr};
use slopos_ostd::sync::{LOCK_LEVEL_RESOURCE, SpinLock};
use slopos_ostd::{klog_debug, klog_info};

pub mod lock_profile;

use crate::aslr;
use crate::elf::{ElfError, ElfValidator, PF_R, PF_W, PF_X, SegmentBudget, ValidatedSegment};
use crate::hhdm::PhysAddrHhdm;
use crate::memory_layout_defs::DEFAULT_PROCESS_LAYOUT;
use crate::memory_layout_defs::MAX_PROCESSES;
use crate::paging_defs::PAGE_SIZE_4KB;
use crate::tlb;
use crate::tlb::TlbProcessKey;
use crate::user_mappings::{
    cow_marked, is_cow, map_4kb_user_fresh, map_4kb_user_shared, map_each_4kb_user,
    protect_range_4kb, unmap_4kb_user, unmap_present_4kb, visit_mark_cow_4kb,
};
use crate::vma_region::{
    Commit, FileMapRef, ProtectError, Protection, RegionBacking, RegionPurpose, Unmapped, VmaMap,
    VmaRegion,
};
use lock_profile::VmLock;
use slopos_abi::task::INVALID_PROCESS_ID;

/// Per-process VM slot, protected by the per-slot lock in `PROCESS_VMS`.
///
/// Exposed as an opaque marker so other crates can name [`Handle<ProcessVm>`].
pub struct ProcessVm {
    /// Owning, so a bound slot keeps its process resolvable; `None` exactly
    /// when the slot is free.
    process: Option<KArc<Process>>,
    /// Display copy of the process id, a plain scalar so the lock-free slot
    /// peek can read it. Never an identity — the generation decides that.
    process_id: u32,
    /// Generation half of the slot's [`Handle`], copied from the bound
    /// process so a handle minted for a previous occupant fails to resolve.
    generation: u64,
    /// `None` only between `reset()` and the next `create_process_vm`
    /// re-init; every live process has one.
    vm_space: Option<KArc<VmSpace>>,
    vma_map: VmaMap,
    code_start: u64,
    data_start: u64,
    heap_start: u64,
    /// Mapped heap extent end: always `heap_break` rounded up to a page.
    heap_end: u64,
    /// Byte-granular program break, in Linux `brk` semantics.
    heap_break: u64,
    stack_start: u64,
    stack_end: u64,
    flags: u32,
    /// The generation whose address space was unbound here and whose frames
    /// the unbinding caller is still returning. Outlives the binding, so the
    /// killer can tell a victim still being returned from one that is gone.
    releasing: Option<u64>,
}

impl ProcessVm {
    const fn new() -> Self {
        Self {
            process: None,
            process_id: INVALID_PROCESS_ID,
            generation: 0,
            vm_space: None,
            vma_map: VmaMap::new(),
            code_start: 0,
            data_start: 0,
            heap_start: 0,
            heap_end: 0,
            heap_break: 0,
            stack_start: 0,
            stack_end: 0,
            flags: 0,
            releasing: None,
        }
    }

    fn reset(&mut self) {
        self.process = None;
        self.process_id = INVALID_PROCESS_ID;
        self.generation = 0;
        self.vm_space = None;
        self.vma_map.clear();
        self.code_start = 0;
        self.data_start = 0;
        self.heap_start = 0;
        self.heap_end = 0;
        self.heap_break = 0;
        self.stack_start = 0;
        self.stack_end = 0;
        self.flags = 0;
    }

    /// Reflect the address space's own count of present user leaves into the
    /// `ResidentPages` ledger: one relaxed load, and a charge adjustment only
    /// when it moved.
    fn sync_resident_charge(&mut self) {
        let (resident, of_files) = self
            .vm_space
            .as_ref()
            .map_or((0, 0), |vs| (vs.resident_pages(), vs.revocable_pages()));
        self.vma_map.sync_resident(resident, of_files);
    }
}

/// The slot index is not allocated here — it *is* the process's registry slot,
/// so `Handle<ProcessVm>` and `Handle<Process>` agree by construction.
struct VmReservation {
    slot: usize,
    process_id: u32,
    generation: u64,
    process: KArc<Process>,
}

impl VmReservation {
    /// `None` when the process carries no handle or its slot is already bound;
    /// the latter is a caller bug — a process gets exactly one address space.
    fn claim(process: KArc<Process>) -> Option<Self> {
        let handle = process.handle()?;
        let slot = handle.slot() as usize;
        if slot >= MAX_PROCESSES {
            return None;
        }
        {
            let guard = PROCESS_VMS[slot].lock();
            if guard.process_id != INVALID_PROCESS_ID {
                klog_info!(
                    "process_vm: slot {} is already bound to process {}",
                    slot,
                    guard.process_id
                );
                return None;
            }
        }
        Some(Self {
            slot,
            process_id: process.id(),
            generation: handle.generation(),
            process,
        })
    }
}

fn count_bound_slots() -> u32 {
    (0..MAX_PROCESSES)
        .filter(|&i| slot_pid_lock_free(PROCESS_VMS[i].raw()) != INVALID_PROCESS_ID)
        .count() as u32
}

/// A live process address space, named both ways: `process_id` is what the
/// rest of the kernel keys on; `handle` resolves it without a pid scan.
#[derive(Clone, Copy)]
pub struct ProcessVmRef {
    pub process_id: u32,
    pub handle: Handle<ProcessVm>,
}

/// Independently lockable, so unrelated processes never contend.
static PROCESS_VMS: [VmLock; MAX_PROCESSES] = [const {
    VmLock::new(SpinLock::new(
        ProcessVm::new(),
        lock_class!("PROCESS_VMS", LOCK_LEVEL_RESOURCE),
    ))
}; MAX_PROCESSES];

fn vma_range_valid(start: u64, end: u64) -> bool {
    start < end && (start & (PAGE_SIZE_4KB - 1)) == 0 && (end & (PAGE_SIZE_4KB - 1)) == 0
}

/// Maps `[start_addr, end_addr)` with fresh pages, answering how many. On
/// failure the range is rolled back, so `None` always means nothing was left
/// mapped.
fn map_user_range(
    vm_space: &mut KArc<VmSpace>,
    start_addr: u64,
    end_addr: u64,
    prop: PageProperty,
) -> Option<u32> {
    if (start_addr & (PAGE_SIZE_4KB - 1)) != 0
        || (end_addr & (PAGE_SIZE_4KB - 1)) != 0
        || end_addr <= start_addr
    {
        klog_info!("map_user_range: Unaligned or invalid range");
        return None;
    }

    let mut current = start_addr;
    let mut mapped: u32 = 0;

    while current < end_addr {
        if let Err(err) = map_4kb_user_fresh(vm_space, VirtAddr::new(current), prop) {
            klog_info!("map_user_range: OSTD cursor map failed: {:?}", err);
            if let Err(rollback_err) = rollback_range(vm_space, current, start_addr, &mut mapped) {
                klog_info!("map_user_range: rollback failed: {:?}", rollback_err);
            }
            return None;
        }
        mapped += 1;
        current += PAGE_SIZE_4KB;
    }

    Some(mapped)
}

/// Caller contract: `virt` is a fresh resolution of a 4 KiB user-mapped
/// frame's physical address, and the user-space `VmSpace` cursor pins the
/// underlying page for the duration of the call.
#[inline]
fn hhdm_write_bytes(virt: VirtAddr, offset: usize, src: &[u8]) -> bool {
    slopos_ostd::mm::hhdm_bytes::write_bytes(virt, offset, src)
}

/// Same caller contract as [`hhdm_write_bytes`].
#[inline]
fn hhdm_read_bytes(virt: VirtAddr, offset: usize, dst: &mut [u8]) -> bool {
    slopos_ostd::mm::hhdm_bytes::read_bytes(virt, offset, dst)
}

/// Same caller contract as [`hhdm_write_bytes`].
#[inline]
fn hhdm_fill_bytes(virt: VirtAddr, offset: usize, len: usize, value: u8) -> bool {
    slopos_ostd::mm::hhdm_bytes::fill_bytes(virt, offset, len, value)
}

fn rollback_range(
    vm_space: &mut KArc<VmSpace>,
    mut current: u64,
    start_addr: u64,
    mapped: &mut u32,
) -> Result<(), MapError> {
    while *mapped > 0 {
        current -= PAGE_SIZE_4KB;
        unmap_4kb_user(vm_space, VirtAddr::new(current))?;
        *mapped -= 1;
    }
    let _ = start_addr;
    Ok(())
}

/// The field must be naturally aligned, per `SpinLock::read_atomic_field`.
#[inline]
fn slot_read_lock_free<R>(slot: &SpinLock<ProcessVm>, f: impl FnOnce(&ProcessVm) -> R) -> R {
    slot.read_atomic_field(f)
}

#[inline]
fn slot_pid_lock_free(slot: &SpinLock<ProcessVm>) -> u32 {
    slot_read_lock_free(slot, |inner| inner.process_id)
}

fn find_slot_for_pid(process: ProcessId) -> Option<usize> {
    slot_for_handle(process.handle())
}

/// The slot `handle` names, or `None` if it has been rebound since — never a
/// stranger's address space.
fn slot_for_handle(handle: Handle<Process>) -> Option<usize> {
    let slot = handle.slot() as usize;
    if slot >= MAX_PROCESSES {
        return None;
    }
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id == INVALID_PROCESS_ID || guard.generation != handle.generation() {
        return None;
    }
    Some(slot)
}

/// Every slot index comes from the table, so the conversion cannot fail.
#[inline]
fn slot_tlb_key(slot: usize) -> TlbProcessKey {
    TlbProcessKey::from_slot(slot as u32).expect("a VM slot index is a valid shootdown key")
}

/// The generation-checked handle for `process`'s VM slot, if bound.
pub fn process_vm_handle(process: ProcessId) -> Option<Handle<ProcessVm>> {
    let slot = find_slot_for_pid(process)?;
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return None;
    }
    Some(Handle::from_parts(slot as u32, guard.generation))
}

/// A rebound slot resolves to [`HandleError::Stale`]; an unbound slot to
/// [`HandleError::NoEntry`]; an out-of-range slot to
/// [`HandleError::OutOfBounds`].
#[track_caller]
pub fn process_vm_with_handle<R>(
    handle: Handle<ProcessVm>,
    f: impl FnOnce(&mut ProcessVm) -> R,
) -> Result<R, HandleError> {
    let slot = handle.slot() as usize;
    if slot >= MAX_PROCESSES {
        return Err(HandleError::OutOfBounds);
    }
    let mut guard = PROCESS_VMS[slot].lock();
    if guard.process_id == INVALID_PROCESS_ID {
        return Err(HandleError::NoEntry);
    }
    if guard.generation != handle.generation() {
        return Err(HandleError::Stale);
    }
    let out = f(&mut guard);
    guard.sync_resident_charge();
    Ok(out)
}

/// The address-space handle for `process`, if its slot is still bound to it.
/// Both handles name the same slot at the same generation.
pub fn process_vm_handle_for(process: Handle<Process>) -> Option<Handle<ProcessVm>> {
    let slot = slot_for_handle(process)?;
    Some(Handle::from_parts(slot as u32, process.generation()))
}

/// Pack a process-VM handle into the single word a task carries. The slot is
/// stored **biased by one**, so slot 0 at generation 0 does not collide with
/// "no address space". Matches `slopos_ostd::process::pack_process_handle`.
pub fn pack_process_vm_handle(handle: Handle<ProcessVm>) -> u64 {
    Handle::<ProcessVm>::from_parts(handle.slot() + 1, handle.generation())
        .pack(PROCESS_VM_SLOT_BITS) as u64
}

/// Inverse of [`pack_process_vm_handle`]. Zero is "no address space".
pub fn unpack_process_vm_handle(packed: u64) -> Option<Handle<ProcessVm>> {
    if packed == 0 {
        return None;
    }
    let biased = Handle::<ProcessVm>::unpack(packed as usize, PROCESS_VM_SLOT_BITS);
    // A packed word whose slot field is 0 did not come from the packer, which
    // biases every real slot; refuse it rather than unbias to `u32::MAX`.
    let slot = biased.slot().checked_sub(1)?;
    Some(Handle::from_parts(slot, biased.generation()))
}

/// Install the address space named by `handle` as the current CPU's CR3.
/// `Ok(false)` means the slot holds no address space; the caller falls back
/// to the kernel master.
pub fn process_vm_activate_by_handle(handle: Handle<ProcessVm>) -> Result<bool, HandleError> {
    process_vm_with_handle(handle, |proc| {
        let Some(vm_space) = proc.vm_space.as_ref() else {
            return false;
        };
        vm_space.activate_at_context_switch();
        true
    })
}

/// The PML4 physical address of the address space named by `handle`, or
/// `Ok(0)` if the slot holds none.
pub fn process_vm_get_cr3_phys_by_handle(handle: Handle<ProcessVm>) -> Result<u64, HandleError> {
    process_vm_with_handle(handle, |proc| {
        proc.vm_space
            .as_ref()
            .map_or(0, |vm_space| vm_space.pml4_paddr().as_u64())
    })
}

/// Runs `f` under the per-process lock; a rebound slot resolves to
/// [`HandleError::Stale`] rather than to its current occupant.
#[track_caller]
pub fn process_vm_with_vm_space_by_handle<R>(
    handle: Handle<ProcessVm>,
    f: impl FnOnce(&mut KArc<VmSpace>) -> R,
) -> Result<R, HandleError> {
    process_vm_with_handle(handle, |proc| proc.vm_space.as_mut().map(f))?
        .ok_or(HandleError::NoEntry)
}

/// Like [`process_vm_with_vm_space_by_handle`] but also resolves the
/// covering [`VmaRegion`] for `fault_addr` under the same lock, so the
/// demand-fault path decides and acts in one acquisition.
#[track_caller]
pub fn process_vm_with_vm_space_and_region_by_handle<R>(
    handle: Handle<ProcessVm>,
    fault_addr: u64,
    f: impl FnOnce(&mut KArc<VmSpace>, VmaRegion) -> R,
) -> Result<R, HandleError> {
    process_vm_with_handle(handle, |proc| {
        let region = {
            let (_rs, _re, region_ref) = proc.vma_map.find_containing(fault_addr)?;
            region_ref.clone()
        };
        let vm_space = proc.vm_space.as_mut()?;
        Some(f(vm_space, region))
    })?
    .ok_or(HandleError::NoEntry)
}

/// The demand-fault hold: the address space, the covering [`VmaRegion`] and
/// the map it is charged through, under one acquisition.
#[track_caller]
pub fn process_vm_with_fault_context_by_handle<R>(
    handle: Handle<ProcessVm>,
    fault_addr: u64,
    f: impl FnOnce(&mut KArc<VmSpace>, &mut VmaMap, (u64, u64), VmaRegion) -> R,
) -> Result<R, HandleError> {
    process_vm_with_handle(handle, |proc| {
        let (start, end, region) = proc.vma_map.find_containing(fault_addr)?;
        let (bounds, region) = ((start, end), region.clone());
        let vm_space = proc.vm_space.as_mut()?;
        Some(f(vm_space, &mut proc.vma_map, bounds, region))
    })?
    .ok_or(HandleError::NoEntry)
}

/// [`process_vm_with_vm_space_and_region_by_handle`] with the covering VMA's
/// extent too, which is what turns `fault_addr` into a file page index.
#[track_caller]
pub fn process_vm_with_vm_space_and_area_by_handle<R>(
    handle: Handle<ProcessVm>,
    fault_addr: u64,
    f: impl FnOnce(&mut KArc<VmSpace>, u64, u64, &VmaRegion) -> R,
) -> Result<R, HandleError> {
    process_vm_with_handle(handle, |proc| {
        let (start, end, region) = {
            let (start, end, region_ref) = proc.vma_map.find_containing(fault_addr)?;
            (start, end, region_ref.clone())
        };
        let vm_space = proc.vm_space.as_mut()?;
        Some(f(vm_space, start, end, &region))
    })?
    .ok_or(HandleError::NoEntry)
}

/// Translate a user virtual address to its backing physical address for
/// `process`. Returns 0 if the slot is unbound, `vm_space` is missing, or no
/// 4 KiB leaf is mapped; the returned paddr includes `va`'s page offset.
pub fn process_vm_user_va_to_paddr(process: ProcessId, va: u64) -> u64 {
    let Some(slot) = find_slot_for_pid(process) else {
        return 0;
    };
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return 0;
    }
    let Some(vm_space) = guard.vm_space.as_ref() else {
        return 0;
    };
    crate::user_mappings::virt_to_phys_4kb(vm_space, slopos_abi::addr::VirtAddr::new(va)).as_u64()
}

/// A clone rather than a borrow through the per-slot lock, so `user_copy`'s
/// walk runs with that lock released — otherwise it orders against the
/// page-fault recovery path. `None` if the slot is unbound.
pub fn process_vm_get_vm_space(
    process: ProcessId,
) -> Option<slopos_ostd::KArc<slopos_ostd::mm::vm_space::VmSpace>> {
    let slot = find_slot_for_pid(process)?;
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return None;
    }
    guard.vm_space.as_ref().cloned()
}

/// 0 without an address space.
pub fn process_vm_resident_pages(process: ProcessId) -> u32 {
    let Some(slot) = find_slot_for_pid(process) else {
        return 0;
    };
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return 0;
    }
    guard
        .vm_space
        .as_ref()
        .map_or(0, |vm_space| vm_space.resident_pages())
}

/// The most pages the process has had resident at once, `ru_maxrss`'s source.
pub fn process_vm_peak_resident_pages(process: ProcessId) -> u32 {
    let Some(slot) = find_slot_for_pid(process) else {
        return 0;
    };
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return 0;
    }
    guard.vma_map.peak_resident_pages()
}

/// Is `va` mapped AND user-accessible in `process`'s address space?
/// Kernel-half pages return `false`.
pub fn process_vm_user_va_is_user_accessible(process: ProcessId, va: u64) -> bool {
    let Some(slot) = find_slot_for_pid(process) else {
        return false;
    };
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return false;
    }
    let Some(vm_space) = guard.vm_space.as_ref() else {
        return false;
    };
    crate::user_mappings::is_user_accessible_4kb(vm_space, slopos_abi::addr::VirtAddr::new(va))
}

/// Read the `VmSpace`'s PML4 paddr for `process`; 0 means "no VM". Once
/// [`VmSpace::activate`] has written CR3 this matches the hardware CR3, which
/// is what the user-fault dispatcher compares against.
pub fn process_vm_get_ostd_pml4_paddr(process: ProcessId) -> u64 {
    let Some(slot) = find_slot_for_pid(process) else {
        return 0;
    };
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return 0;
    }
    let Some(vm_space) = guard.vm_space.as_ref() else {
        return 0;
    };
    vm_space.pml4_paddr().as_u64()
}

/// Install `process`'s `VmSpace` as the current CPU's CR3. `false` if the slot
/// is unbound or has no `vm_space` — the caller falls back to
/// `kernel_vm_space().lock().activate()`.
///
/// The scheduler upholds `VmSpace::activate`'s context-switch contract (IRQs
/// disabled, on this CPU, kernel half preserved).
pub fn process_vm_activate(process: ProcessId) -> bool {
    let Some(slot) = find_slot_for_pid(process) else {
        return false;
    };
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return false;
    }
    let Some(vm_space) = guard.vm_space.as_ref() else {
        return false;
    };
    vm_space.activate_at_context_switch();
    true
}

/// Run `f` under the per-process lock with mutable access to `process`'s
/// `KArc<VmSpace>`. `None` if the slot is unbound or has no `vm_space`.
/// The closure runs with the lock held — keep the body fast.
#[track_caller]
pub fn process_vm_with_vm_space<R>(
    process: ProcessId,
    f: impl FnOnce(&mut KArc<VmSpace>) -> R,
) -> Option<R> {
    let slot = find_slot_for_pid(process)?;
    let mut guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return None;
    }
    let vm_space = guard.vm_space.as_mut()?;
    let out = f(vm_space);
    guard.sync_resident_charge();
    Some(out)
}

/// Like [`process_vm_with_vm_space`] but also hands out the map and the
/// [`VmaRegion`] covering `fault_addr`, under the same lock: dropping and
/// re-acquiring it would deadlock the recursive demand-fault path.
#[track_caller]
pub fn process_vm_with_fault_context<R>(
    process: ProcessId,
    fault_addr: u64,
    f: impl FnOnce(&mut KArc<VmSpace>, &mut VmaMap, VmaRegion) -> R,
) -> Option<R> {
    let slot = find_slot_for_pid(process)?;
    let mut guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return None;
    }
    let region = guard.vma_map.find_containing(fault_addr)?.2.clone();
    let inner = &mut *guard;
    let vm_space = inner.vm_space.as_mut()?;
    let out = f(vm_space, &mut inner.vma_map, region);
    guard.sync_resident_charge();
    Some(out)
}

/// [`process_vm_with_fault_context`] with the covering VMA's extent too.
/// Test-only: the fault path resolves by handle, so the by-handle twin is the
/// production one.
#[cfg(feature = "test-hooks")]
#[track_caller]
pub fn process_vm_with_vm_space_and_area<R>(
    process: ProcessId,
    fault_addr: u64,
    f: impl FnOnce(&mut KArc<VmSpace>, u64, u64, &VmaRegion) -> R,
) -> Option<R> {
    let slot = find_slot_for_pid(process)?;
    let mut guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return None;
    }
    let (start, end, region) = {
        let (start, end, region_ref) = guard.vma_map.find_containing(fault_addr)?;
        (start, end, region_ref.clone())
    };
    let vm_space = guard.vm_space.as_mut()?;
    let out = f(vm_space, start, end, &region);
    guard.sync_resident_charge();
    Some(out)
}

/// Drive [`map_user_range`] directly. Test-only: the invariant under test — a
/// `None` leaves nothing mapped — is not observable from any production caller.
#[cfg(feature = "test-hooks")]
pub fn process_vm_map_range_for_test(
    process: ProcessId,
    start: u64,
    end: u64,
    prop: PageProperty,
) -> Option<u32> {
    let slot = find_slot_for_pid(process)?;
    let mut guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return None;
    }
    map_user_range(guard.vm_space.as_mut()?, start, end, prop)
}

/// The stable 64-bit `MmContextId` for this process, or
/// `MmContextId::INVALID` if the slot is freed or has no address space. The
/// scheduler keys the per-CPU ASID cache on it, so PCID reuse survives id
/// recycling.
pub fn process_vm_get_mm_ctx_id(process: ProcessId) -> crate::mmu::MmContextId {
    let Some(slot) = find_slot_for_pid(process) else {
        return crate::mmu::MmContextId::INVALID;
    };
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return crate::mmu::MmContextId::INVALID;
    }
    let Some(vm_space) = guard.vm_space.as_ref() else {
        return crate::mmu::MmContextId::INVALID;
    };
    crate::mmu::MmContextId::from_raw(vm_space.mm_ctx_handle())
}

/// Caller guarantees the range does not overlap an existing VMA — for
/// non-MAP_FIXED mmaps the gap finder provides that by construction.
fn add_vma_to_inner(inner: &mut ProcessVm, start: u64, end: u64, region: VmaRegion) -> bool {
    vma_range_valid(start, end) && inner.vma_map.insert(start, end, region).is_ok()
}

fn protection_from(prot: u64) -> Protection {
    use slopos_abi::syscall::{PROT_EXEC, PROT_READ, PROT_WRITE};
    Protection {
        read: prot & PROT_READ != 0,
        write: prot & PROT_WRITE != 0,
        exec: prot & PROT_EXEC != 0,
    }
}

fn prot_to_region(prot: u64) -> VmaRegion {
    VmaRegion::new(
        protection_from(prot),
        RegionBacking::Anonymous,
        true,
        RegionPurpose::General,
    )
}

/// Unmap the private leaves of `[start, end)` region by region, giving back
/// the per-page commit each region's class held on them.
fn unmap_and_free_range_inner(
    inner: &mut ProcessVm,
    start: u64,
    end: u64,
) -> Result<Unmapped, MapError> {
    let mut total = Unmapped::default();
    if !vma_range_valid(start, end) {
        return Ok(total);
    }
    let vm_space = inner
        .vm_space
        .as_mut()
        .expect("unmap_and_free_range_inner: vm_space present for live process");
    let mut cursor = start;
    while let Some((from, to, commit)) = inner.vma_map.first_overlapping_class(cursor, end) {
        let unmapped = unmap_present_leaves::<AnonymousMeta>(vm_space, from, to);
        let done = match &unmapped {
            Ok(done) => *done,
            Err(err) => err.unmapped,
        };
        inner.vma_map.refund_frames(done.owed_under(commit));
        total.present += done.present;
        total.private += done.private;
        unmapped.map_err(|e| e.err)?;
        cursor = to;
    }
    Ok(total)
}

/// Unmap each present 4 KiB leaf of `[start, end)`, stepping over empty
/// subtrees, and count the frames it released.
fn unmap_present_leaves<M: AnyUFrameMeta>(
    vm_space: &mut KArc<VmSpace>,
    start: u64,
    end: u64,
) -> Result<Unmapped, UnmapRegionError> {
    let mut unmapped = Unmapped::default();
    let mut returns = FrameReturnBatch::new();
    unmap_present_4kb::<M>(
        vm_space,
        VirtAddr::new(start),
        VirtAddr::new(end),
        |_, prop, frame| {
            unmapped.present += 1;
            if !is_cow(&prop) {
                unmapped.private += 1;
            }
            returns.drop_frame(frame);
        },
    )
    .map_err(|(err, at)| unmap_region_error(err, at.as_u64(), unmapped))?;
    Ok(unmapped)
}

/// Pages an exec places before its caller regains control: the image's
/// segments, the interpreter's and the fresh stack. Charged before the old
/// image is released, so a program that cannot fit is the caller's `ENOMEM`.
pub fn exec_commit_pages(
    header: &[u8],
    file_len: u64,
    interpreter: Option<(&[u8], u64)>,
) -> Result<u32, ElfError> {
    let mut pages = image_pages(
        header,
        file_len,
        crate::memory_layout_defs::PROCESS_CODE_START_VA,
    )?;
    if let Some((header, len)) = interpreter {
        // Any page-aligned base places the same number of pages.
        pages = pages.saturating_add(image_pages(
            header,
            len,
            crate::memory_layout_defs::PROCESS_MMAP_START_VA,
        )?);
    }
    let stack = (crate::memory_layout_defs::PROCESS_STACK_SIZE_BYTES / PAGE_SIZE_4KB) as u32;
    Ok(pages.saturating_add(stack))
}

fn image_pages(header: &[u8], file_len: u64, load_base: u64) -> Result<u32, ElfError> {
    let validator = ElfValidator::new(header, file_len)?.with_load_base(load_base);
    let mut segments = KVec::<ValidatedSegment>::zeroed(crate::elf::MAX_LOAD_SEGMENTS)
        .map_err(|_| ElfError::OutOfMemory)?;
    let count = validator.validate_load_segments_into(segments.as_mut_slice())?;
    Ok(segments.as_slice()[..count]
        .iter()
        .map(segment_pages)
        .fold(0u32, u32::saturating_add))
}

/// Advance `funds` to the loader: the frames the next image places draw on
/// it before they draw on the ceiling.
pub fn process_vm_prepay_commit(process: ProcessId, funds: Reservation<CommitPagesAxis>) {
    let Some(slot) = find_slot_for_pid(process) else {
        return;
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id == process.id() {
        proc.vma_map.prepay(funds);
    }
}

/// Return what the loader did not draw.
pub fn process_vm_end_prepay(process: ProcessId) {
    let Some(slot) = find_slot_for_pid(process) else {
        return;
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id == process.id() {
        proc.vma_map.end_prepay();
    }
}

/// Sever every user mapping the old program image left behind, then re-seed
/// the address space as if it were freshly created.
///
/// `exec` replaces the program, so nothing the old image mapped may survive
/// into the new one: not the heap, not the mmap arena, not a shared memfd, not
/// a SlopRing. Unmapping only the code window leaves all of those addressable
/// by a binary that never mapped them.
///
/// Runs before the new image is loaded, so a failure here is still
/// recoverable — the caller has not yet destroyed anything the old program
/// needs. Once the old image goes, so does the program it attested.
pub fn process_vm_reset_for_exec(process: ProcessId) -> bool {
    reset_for_exec(process, true)
}

/// [`process_vm_reset_for_exec`] for init re-executing itself, whose program
/// instance stands until the new image is attested in its place.
pub fn process_vm_reset_for_reexec(process: ProcessId) -> bool {
    reset_for_exec(process, false)
}

fn reset_for_exec(process: ProcessId, forfeit: bool) -> bool {
    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return false,
    };

    // Stack and heap are re-randomised; `code_start` is **not**:
    // `process_vm_map_elf_image` loads every image at the fixed
    // `PROCESS_CODE_START_VA`.
    let mut layout = aslr::randomize_process_layout(&DEFAULT_PROCESS_LAYOUT);
    layout.code_start = DEFAULT_PROCESS_LAYOUT.code_start;
    layout.data_start = DEFAULT_PROCESS_LAYOUT.data_start;

    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return false;
    }

    let key = slot_tlb_key(slot);
    let inner = &mut *proc;

    let regions =
        match collect_overlapping_vmas(inner, 0, crate::memory_layout_defs::USER_SPACE_END_VA) {
            Ok(v) => v,
            Err(_) => return false,
        };

    let abort_guard = AbortOnUnwind::new();
    let mut vm_space_taken = match inner.vm_space.take() {
        Some(v) => v,
        None => {
            abort_guard.disarm();
            return false;
        }
    };
    // A re-executing init keeps its program only past a reset that
    // completes: one that fails leaves no image to keep it for.
    let lapse = |inner: &ProcessVm| {
        if let Some(owner) = inner.process.as_deref() {
            owner.forfeit_program();
        }
    };
    if forfeit {
        lapse(inner);
    }

    // Each backing releases what it owns: anonymous frames go back to the
    // buddy allocator, a shared memfd drops its mapcount, a ring drops its
    // per-PTE reference.
    for (start, end, region) in regions.iter() {
        if let Err(err) = unmap_region_range_dir(&mut vm_space_taken, key, *start, *end, region) {
            klog_info!("process_vm_reset_for_exec: unmap failed: {:?}", err.err);
            inner.vm_space = Some(vm_space_taken);
            lapse(inner);
            abort_guard.disarm();
            return false;
        }
    }

    let mut released_page_set = false;
    inner.vma_map.drain(|start, end, region| {
        released_page_set |= dec_removed_shared_mapcount(start, end, region);
    });
    tlb::flush_all_for_process(key);

    inner.vm_space = Some(vm_space_taken);

    inner.code_start = layout.code_start;
    inner.data_start = layout.data_start;
    inner.heap_start = layout.heap_start;
    inner.heap_end = layout.heap_start;
    inner.heap_break = layout.heap_start;
    inner.stack_start = layout.stack_top - layout.stack_size;
    inner.stack_end = layout.stack_top;

    // The stack's pages are not mapped here: `do_exec` calls
    // `process_vm_reset_stack` straight after loading the image, which maps
    // the whole extent against a settled address space.
    let seeded = seed_fresh_layout(inner);
    if !seeded {
        lapse(inner);
    }
    abort_guard.disarm();
    drop(proc);
    // The per-process lock is gone, so the writeback the releases queued can
    // be completed here rather than at the next `acquire`.
    if released_page_set {
        crate::filemap_hook::filemap_drain();
    }
    seeded
}

fn stack_region() -> VmaRegion {
    VmaRegion::new(
        Protection::RW,
        RegionBacking::Anonymous,
        false,
        RegionPurpose::Stack,
    )
}

/// A new image's stack VMAs; nothing is mapped. The image's own segments get
/// theirs from the loader, since only its headers say where they end.
fn seed_fresh_layout(inner: &mut ProcessVm) -> bool {
    let stack_s = inner.stack_start;
    let stack_e = inner.stack_end;

    if !add_vma_to_inner(inner, stack_s, stack_e, stack_region()) {
        return false;
    }

    // The stack grows by faulting, not by a handler that widens a VMA: the
    // whole maximum extent is one lazy region below the mapped part, so a stack
    // past the ceiling finds no VMA at all. Relative to `stack_e`, which ASLR
    // randomises, rather than to `PROCESS_STACK_LOW_VA`.
    let growth_low = stack_e.saturating_sub(crate::memory_layout_defs::PROCESS_STACK_MAX_BYTES);
    if growth_low < stack_s {
        let growth_region = VmaRegion::new(
            Protection::RW,
            RegionBacking::Anonymous,
            true,
            RegionPurpose::Stack,
        );
        if !add_vma_to_inner(inner, growth_low, stack_s, growth_region) {
            return false;
        }
    }

    true
}

/// The caller drops the slot's `KArc<VmSpace>`; the shootdown issued here is
/// what makes the frames that drop releases safe to reuse.
fn teardown_inner_mappings(inner: &mut ProcessVm, key: TlbProcessKey) {
    tlb::flush_all_for_process(key);
    inner.vma_map.drain(|start, end, region| {
        let _ = dec_removed_shared_mapcount(start, end, region);
    });
    inner.vma_map.sync_resident(0, 0);
    inner.heap_end = inner.heap_start;
    inner.heap_break = inner.heap_start;
}

/// Unmap a range; each unmapped `UFrame` returns its buddy frame on drop.
/// Returns what the range had present.
fn unmap_and_free_range_dir(
    vm_space: &mut KArc<VmSpace>,
    start: u64,
    end: u64,
) -> Result<Unmapped, UnmapRegionError> {
    if !vma_range_valid(start, end) {
        return Ok(Unmapped::default());
    }
    unmap_present_leaves::<AnonymousMeta>(vm_space, start, end)
}

/// Unmap a SlopRing mapping range. Each page's PTE holds its own ref on the
/// `RingMeta` frame, so dropping it here leaves the frame alive for as long as
/// the ring object still holds its own — neither a free nor a nofree unmap.
fn unmap_ring_range_dir(
    vm_space: &mut KArc<VmSpace>,
    key: TlbProcessKey,
    start: u64,
    end: u64,
) -> Result<Unmapped, UnmapRegionError> {
    if !vma_range_valid(start, end) {
        return Ok(Unmapped::default());
    }
    // The cursor-unmap issues only a local INVLPG, and a ring region is
    // routinely re-created at the same VA, so a migrated task could read the
    // prior ring's stale translation without a process-wide shootdown.
    flushed_after(key, unmap_present_leaves::<RingMeta>(vm_space, start, end))
}

fn flushed_after(
    key: TlbProcessKey,
    unmapped: Result<Unmapped, UnmapRegionError>,
) -> Result<Unmapped, UnmapRegionError> {
    let any = match &unmapped {
        Ok(n) => n.present,
        Err(e) => e.unmapped.present,
    };
    if any > 0 {
        tlb::flush_all_for_process(key);
    }
    unmapped
}

/// Unmap shared-memfd pages. Each unmap drops only this mapping's MetaSlot
/// ref; the memfd object holds its own, so the page returns to the buddy
/// exactly once — when the last of {memfd ref, every mapping} drops.
fn unmap_range_nofree_dir(
    vm_space: &mut KArc<VmSpace>,
    key: TlbProcessKey,
    start: u64,
    end: u64,
) -> Result<Unmapped, UnmapRegionError> {
    if !vma_range_valid(start, end) {
        return Ok(Unmapped::default());
    }
    flushed_after(
        key,
        unmap_present_leaves::<AnonymousMeta>(vm_space, start, end),
    )
}

type VmaOverlap = (u64, u64, VmaRegion);

/// A failed range unmap, and the address it got to; the caller drops VMA
/// metadata for exactly the prefix `processed_end` names.
struct UnmapRegionError {
    err: MapError,
    processed_end: u64,
    /// Leaves already gone when the error struck.
    unmapped: Unmapped,
}

fn unmap_region_error(err: MapError, processed_end: u64, unmapped: Unmapped) -> UnmapRegionError {
    UnmapRegionError {
        err,
        processed_end,
        unmapped,
    }
}

fn vma_page_count(start: u64, end: u64) -> u32 {
    ((end - start) / PAGE_SIZE_4KB) as u32
}

/// Returns whether a file page set was released: `filemap_release` runs under
/// the per-process lock (and a preempt guard on task exit), so the writeback
/// it queues must be drained by the caller.
fn dec_removed_shared_mapcount(start: u64, end: u64, region: &VmaRegion) -> bool {
    if let Some(handle) = region.memfd_handle() {
        crate::memfd::memfd_dec_mapcount_by(handle, vma_page_count(start, end));
    }
    match region.filemap_ref() {
        Some(map) => {
            crate::filemap_hook::filemap_release(map, vma_page_count(start, end));
            true
        }
        None => false,
    }
}

fn collect_overlapping_vmas(
    inner: &ProcessVm,
    start: u64,
    end: u64,
) -> Result<KVec<VmaOverlap>, ()> {
    KVec::from_iter_fallible(
        inner
            .vma_map
            .iter()
            .filter(move |(s, e, _)| *s < end && *e > start)
            .map(move |(s, e, region)| (s.max(start), e.min(end), region.clone())),
    )
    .map_err(|_| ())
}

/// Returns what the range had present.
fn unmap_region_range_dir(
    vm_space: &mut KArc<VmSpace>,
    key: TlbProcessKey,
    start: u64,
    end: u64,
    region: &VmaRegion,
) -> Result<Unmapped, UnmapRegionError> {
    if region.is_ring() {
        unmap_ring_range_dir(vm_space, key, start, end)
    } else if region.is_shared() {
        unmap_range_nofree_dir(vm_space, key, start, end)
    } else {
        unmap_and_free_range_dir(vm_space, start, end)
    }
}

/// Validate an ELF from its header window and map every `PT_LOAD` page, zeroed.
///
/// `header` needs only the ELF header and the program-header table, and
/// segment extents are checked against `file_len`. **Nothing here reads the
/// file**: the mapping runs under the per-process lock, where a filesystem read
/// cannot happen. The caller streams the contents in afterwards through
/// [`process_vm_write_user_bytes`], using the first `n` of `segments_out`.
///
/// Each segment's `original_vaddr` is its user address: an image whose lowest
/// segment is not at `PROCESS_CODE_START_VA` is refused rather than shifted,
/// since shifting an `ET_EXEC` file needs relocations.
pub fn process_vm_map_elf_image(
    process: ProcessId,
    header: &[u8],
    file_len: u64,
    segments_out: &mut [crate::elf::ValidatedSegment],
    entry_out: &mut u64,
) -> Result<(crate::elf::ElfExecInfo, usize), ElfError> {
    let code_base = crate::memory_layout_defs::PROCESS_CODE_START_VA;

    let validator = ElfValidator::new(header, file_len)?.with_load_base(code_base);

    let segment_count = validator.validate_load_segments_into(segments_out)?;

    let slot = find_slot_for_pid(process).ok_or(ElfError::NullPointer)?;

    let info = load_segments_and_tls(
        &validator,
        code_base,
        slot,
        process,
        &segments_out[..segment_count],
    )?;
    *entry_out = info.entry;
    Ok((info, segment_count))
}

/// Where the `PT_INTERP` interpreter landed, and how much of `segments_out`
/// the caller must stream file bytes into.
#[derive(Debug, Clone, Copy)]
pub struct InterpreterImage {
    pub base: u64,
    pub entry: u64,
    pub segment_count: usize,
}

/// Place an `ET_DYN` interpreter at a free address and map its `PT_LOAD`
/// pages, zeroed.
///
/// The base comes from the mmap arena's gap finder rather than a constant, so
/// the interpreter cannot collide with the executable at
/// `PROCESS_CODE_START_VA` and a later `mmap` cannot land on top of it: the
/// per-segment VMAs installed here are what the finder skips.
///
/// Like [`process_vm_map_elf_image`] this reads nothing — the caller streams
/// the file into the first `segment_count` of `segments_out` afterwards.
pub fn process_vm_map_interpreter(
    process: ProcessId,
    header: &[u8],
    file_len: u64,
    budget: SegmentBudget,
    segments_out: &mut [crate::elf::ValidatedSegment],
) -> Result<InterpreterImage, ElfError> {
    let probe = ElfValidator::new(header, file_len)?.with_budget(budget);
    if !probe.header().is_pie() {
        return Err(ElfError::UnsupportedLoadBase);
    }
    if probe.interpreter_extent()?.is_some() {
        return Err(ElfError::InterpreterInvalid);
    }

    let count = probe.validate_load_segments_into(segments_out)?;
    let (low, high) = segment_extent(&segments_out[..count]);
    let span = high - low;
    if span > budget.mapped {
        return Err(ElfError::TotalSizeExceeded);
    }
    let align = probe.max_load_align()?;

    let slot = find_slot_for_pid(process).ok_or(ElfError::NullPointer)?;
    place_interpreter(
        slot,
        process,
        Placement {
            header,
            file_len,
            budget,
            low,
            span,
            align,
        },
        segments_out,
    )
}

/// What [`place_interpreter`] needs to know, gathered so the locked function
/// takes one argument rather than seven.
struct Placement<'a> {
    header: &'a [u8],
    file_len: u64,
    budget: SegmentBudget,
    low: u64,
    span: u64,
    align: u64,
}

/// Out of line so the second validator and the locked slot stay off
/// [`process_vm_map_interpreter`]'s frame, measured against the 2 KiB gate.
#[inline(never)]
fn place_interpreter(
    slot: usize,
    process: ProcessId,
    plan: Placement<'_>,
    segments_out: &mut [crate::elf::ValidatedSegment],
) -> Result<InterpreterImage, ElfError> {
    let mut guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() || guard.vm_space.is_none() {
        return Err(ElfError::NullPointer);
    }

    let inner = &mut *guard;
    // Over-asked by the alignment slack, so the rounding below stays inside
    // what the gap search found free.
    let reserve = plan
        .span
        .checked_add(plan.align - PAGE_SIZE_4KB)
        .ok_or(ElfError::TotalSizeExceeded)?;
    let gap = inner
        .vma_map
        .find_gap(
            crate::memory_layout_defs::PROCESS_MMAP_START_VA,
            crate::memory_layout_defs::PROCESS_MMAP_END_VA,
            reserve,
        )
        .ok_or(ElfError::AddressOutOfBounds)?;
    // The gABI's relation is `runtime_addr == p_vaddr (mod p_align)`, so the
    // *bias* is what must be a multiple of the strictest declared alignment.
    // Rounding the base instead is the same thing only when the image's
    // lowest segment sits at zero, which is what a linker emits and not what
    // a crafted image has to.
    let bias = (gap.saturating_sub(plan.low) + plan.align - 1) & !(plan.align - 1);
    let base = bias + plan.low;
    let validator = ElfValidator::new(plan.header, plan.file_len)?
        .with_load_base(bias)
        .with_budget(plan.budget);
    let count = validator.validate_load_segments_into(segments_out)?;
    let entry = validator.validate_entry_point(&segments_out[..count])?;

    install_segments(inner, &segments_out[..count])?;

    drop(guard);

    Ok(InterpreterImage {
        base,
        entry,
        segment_count: count,
    })
}

/// Give every segment of a validated image its VMA and its pages, in table
/// order.
fn install_segments(inner: &mut ProcessVm, mapped: &[ValidatedSegment]) -> Result<(), ElfError> {
    let mut linked = 0u64;
    for segment in mapped.iter() {
        // Two segments share a page whenever one ends mid-page, and the VMA
        // tree rejects an overlap. The validator requires the segments
        // ascending and disjoint, so clamping the start to the last VMA's
        // end can only ever drop a range another VMA already covers -- never
        // leave a mapped page outside the tree.
        let start = segment.vaddr_start.max(linked);
        if start > segment.vaddr_start {
            // The leaf is mapped with the union of both segments' `p_flags`,
            // so the VMA describing it takes the same union — this segment's
            // flags alone would record a page as non-executable that the leaf
            // still executes.
            let mut merged = segment_region(segment.flags).protection;
            if let Some((_, _, existing)) = inner.vma_map.find_containing(segment.vaddr_start) {
                merged.read |= existing.protection.read;
                merged.write |= existing.protection.write;
                merged.exec |= existing.protection.exec;
            }
            if inner
                .vma_map
                .protect_range(segment.vaddr_start, start, merged)
                .is_err()
            {
                return Err(ElfError::NullPointer);
            }
        }
        if start < segment.vaddr_end {
            if !add_vma_to_inner(
                inner,
                start,
                segment.vaddr_end,
                segment_region(segment.flags),
            ) {
                return Err(ElfError::NullPointer);
            }
            linked = segment.vaddr_end;
        }

        let pages = segment_pages(segment);
        inner
            .vma_map
            .charge_frames(pages)
            .map_err(|_| ElfError::OutOfMemory)?;
        let vm_space_ref = inner
            .vm_space
            .as_mut()
            .expect("install_segments: vm_space present per segment");
        let fresh = map_segment_pages(vm_space_ref, segment, mapped)?;
        inner.vma_map.refund_frames(pages.saturating_sub(fresh));
    }
    Ok(())
}

fn segment_region(flags: u32) -> VmaRegion {
    let write = (flags & PF_W) != 0;
    VmaRegion::new(
        Protection {
            read: (flags & PF_R) != 0,
            write,
            exec: (flags & PF_X) != 0,
        },
        RegionBacking::Anonymous,
        false,
        if write {
            RegionPurpose::Data
        } else {
            RegionPurpose::Code
        },
    )
}

fn segment_extent(segments: &[ValidatedSegment]) -> (u64, u64) {
    let low = segments
        .iter()
        .map(|s| s.vaddr_start)
        .min()
        .unwrap_or_default();
    let high = segments
        .iter()
        .map(|s| s.vaddr_end)
        .max()
        .unwrap_or_default();
    (low, high)
}

/// Out of line so its locked slot and nine-field return value stay out of the
/// caller's frame, measured against the 2 KiB stack gate.
#[inline(never)]
fn load_segments_and_tls(
    validator: &ElfValidator<'_>,
    code_base: u64,
    slot: usize,
    process: ProcessId,
    segments: &[crate::elf::ValidatedSegment],
) -> Result<crate::elf::ElfExecInfo, ElfError> {
    let header = validator.header();

    // TLS geometry is recorded for diagnostics only: libc discovers PT_TLS via
    // AT_PHDR and owns all TLS construction, main thread and spawned alike.
    let tls_segment = validator.find_tls_segment()?;
    let (tls_vaddr, tls_filesz, tls_memsz, tls_align) = match tls_segment {
        Some((vaddr, filesz, memsz, align)) => (vaddr, filesz, memsz, align),
        None => (0, 0, 0, 0),
    };

    let min_vaddr = lowest_segment_vaddr(segments);
    // Shifting an `ET_EXEC` file means applying its relocations, which is a
    // linker's job; refused rather than loaded where its code does not expect.
    if min_vaddr != code_base {
        return Err(ElfError::UnsupportedLoadBase);
    }

    // Before the lock and before a page is mapped: a refusal here still
    // costs the caller the address space `process_vm_reset_for_exec` took,
    // but it costs nothing else.
    let user_entry = validator.validate_entry_point(segments)?;

    let mut guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return Err(ElfError::NullPointer);
    }
    if guard.vm_space.is_none() {
        return Err(ElfError::NullPointer);
    }

    let inner = &mut *guard;
    install_segments(inner, segments)?;
    // `brk` grows from `heap_start`, so it sits above the image by the offset
    // ASLR chose, however large the image; a segment past the heap's reach
    // does not move it.
    let heap_max = DEFAULT_PROCESS_LAYOUT.heap_max;
    let image_below_heap_max = segments
        .iter()
        .filter(|segment| segment.vaddr_start < heap_max)
        .map(|segment| segment.vaddr_end)
        .max()
        .unwrap_or_default();
    let heap_floor = image_below_heap_max
        .saturating_add(
            inner
                .heap_start
                .saturating_sub(DEFAULT_PROCESS_LAYOUT.heap_start),
        )
        .next_multiple_of(PAGE_SIZE_4KB)
        .min(heap_max);
    if heap_floor > inner.heap_start {
        inner.heap_start = heap_floor;
        inner.heap_end = heap_floor;
        inner.heap_break = heap_floor;
    }

    let tls_tp = 0u64;

    let phdr_user_addr = compute_phdr_user_addr(header, segments);
    // Zero means the linker left the phdrs out of every PT_LOAD. libc walks
    // AT_PHDR to find PT_TLS, so refuse the exec rather than ship a process
    // that faults on its first thread-local access.
    if phdr_user_addr == 0 {
        return Err(ElfError::InvalidPhdrOffset);
    }

    drop(guard);

    Ok(crate::elf::ElfExecInfo {
        entry: user_entry,
        phdr_addr: phdr_user_addr,
        phent_size: header.e_phentsize,
        phnum: header.e_phnum,
        tls_filesz,
        tls_memsz,
        tls_align,
        tls_vaddr,
        interp_base: 0,
        interp_entry: 0,
        tls_tp,
    })
}

/// Out of line so the loader body does not carry its loop locals.
#[inline(never)]
fn compute_phdr_user_addr(
    header: &crate::elf::Elf64Header,
    segments: &[crate::elf::ValidatedSegment],
) -> u64 {
    let phoff = header.e_phoff;
    let phdr_end = phoff + (header.e_phnum as u64) * (header.e_phentsize as u64);
    for seg in segments.iter() {
        let seg_file_end = seg.file_offset + seg.file_size;
        if phoff >= seg.file_offset && phdr_end <= seg_file_end {
            return seg.original_vaddr + (phoff - seg.file_offset);
        }
    }
    0
}

fn lowest_segment_vaddr(segments: &[ValidatedSegment]) -> u64 {
    segments.iter().map(|s| s.original_vaddr).min().unwrap_or(0)
}

/// `None` if the page is unmapped.
pub fn process_vm_read_user_u8(vm_space: &KArc<VmSpace>, addr: u64) -> Option<u8> {
    let mut buf = [0u8; 1];
    process_vm_read_user_bytes(vm_space, addr, &mut buf).ok()?;
    Some(buf[0])
}

/// Little-endian. `None` if any byte of the range is unmapped.
pub fn process_vm_read_user_u64(vm_space: &KArc<VmSpace>, addr: u64) -> Option<u64> {
    let mut buf = [0u8; 8];
    process_vm_read_user_bytes(vm_space, addr, &mut buf).ok()?;
    Some(u64::from_le_bytes(buf))
}

pub fn process_vm_read_user_bytes(
    vm_space: &KArc<VmSpace>,
    addr: u64,
    dst: &mut [u8],
) -> Result<(), ElfError> {
    let mut read = 0usize;
    while read < dst.len() {
        let va = addr
            .checked_add(read as u64)
            .ok_or(ElfError::SegmentSizeOverflow)?;
        let page_va = va & !(PAGE_SIZE_4KB - 1);
        let page_off = (va & (PAGE_SIZE_4KB - 1)) as usize;
        let chunk = core::cmp::min(dst.len() - read, PAGE_SIZE_4KB as usize - page_off);

        let phys = crate::user_mappings::virt_to_phys_4kb(vm_space, VirtAddr::new(page_va));
        if phys.is_null() {
            return Err(ElfError::NullPointer);
        }
        let virt = phys.to_virt();
        if !hhdm_read_bytes(virt, page_off, &mut dst[read..read + chunk]) {
            return Err(ElfError::NullPointer);
        }
        read += chunk;
    }
    Ok(())
}

/// `Err(ElfError::NullPointer)` if any user page in the range is not mapped.
pub fn process_vm_write_user_bytes(
    vm_space: &KArc<VmSpace>,
    dst_addr: u64,
    data: &[u8],
) -> Result<(), ElfError> {
    write_user_bytes(vm_space, dst_addr, data)
}

fn write_user_bytes(vm_space: &KArc<VmSpace>, dst_addr: u64, data: &[u8]) -> Result<(), ElfError> {
    let mut written = 0usize;
    while written < data.len() {
        let va = dst_addr
            .checked_add(written as u64)
            .ok_or(ElfError::SegmentSizeOverflow)?;
        let page_va = va & !(PAGE_SIZE_4KB - 1);
        let page_off = (va & (PAGE_SIZE_4KB - 1)) as usize;
        let chunk = core::cmp::min(data.len() - written, PAGE_SIZE_4KB as usize - page_off);

        let phys = crate::user_mappings::virt_to_phys_4kb(vm_space, VirtAddr::new(page_va));
        if phys.is_null() {
            return Err(ElfError::NullPointer);
        }
        let virt = phys.to_virt();
        if !hhdm_write_bytes(virt, page_off, &data[written..written + chunk]) {
            return Err(ElfError::NullPointer);
        }
        written += chunk;
    }
    Ok(())
}

/// Map every page of `segment`, zeroed. The file's bytes are streamed in
/// afterwards by the caller of [`process_vm_map_elf_image`], because a
/// filesystem read cannot happen here, under the per-process lock.
/// The `p_flags` a page of `segment` must be mapped with. A neighbour whose
/// page extent reaches this one contributes its own: the two segments share
/// the page, so it carries the union of what each asks for.
///
/// Resolved before the first map rather than by re-protecting afterwards. A
/// `protect` on a live leaf issues a TLB shootdown and waits for every peer to
/// acknowledge it, which is cross-CPU work inside `exec`'s mapping loop for an
/// address space no CPU is running yet.
fn shared_page_flags(
    segment: &ValidatedSegment,
    neighbours: &[ValidatedSegment],
    page: u64,
) -> u32 {
    let mut flags = segment.flags;
    for other in neighbours {
        if core::ptr::eq(other, segment) {
            continue;
        }
        if page >= other.vaddr_start && page < other.vaddr_end {
            flags |= other.flags;
        }
    }
    flags
}

fn segment_pages(segment: &ValidatedSegment) -> u32 {
    u32::try_from(
        segment
            .vaddr_end
            .saturating_sub(segment.vaddr_start)
            .div_ceil(PAGE_SIZE_4KB),
    )
    .unwrap_or(u32::MAX)
}

/// Returns how many of the segment's pages were fresh frames.
fn map_segment_pages(
    vm_space: &mut KArc<VmSpace>,
    segment: &ValidatedSegment,
    neighbours: &[ValidatedSegment],
) -> Result<u32, ElfError> {
    let mut fresh_pages = 0u32;
    let mut dst = segment.vaddr_start;
    while dst < segment.vaddr_end {
        // From the segment's own `p_flags`, so a `PT_LOAD` that does not ask
        // to be executed is not: the VMA the interpreter loader installs says
        // so, and a leaf that disagreed would make that statement false.
        let prop = segment_region(shared_page_flags(segment, neighbours, dst)).page_property();

        // Two ELF segments can overlap within a page, so an existing mapping
        // here is expected, and must keep the earlier segment's bytes — which
        // is why only a fresh page is zeroed. Its permissions are already the
        // union, because the segment that mapped it resolved the same one.
        let existing_phys = crate::user_mappings::virt_to_phys_4kb(vm_space, VirtAddr::new(dst));
        let (phys, fresh) = if !existing_phys.is_null() {
            (existing_phys, false)
        } else {
            match map_4kb_user_fresh(vm_space, VirtAddr::new(dst), prop) {
                Ok(pa) => (pa, true),
                Err(err) => {
                    klog_info!("map_segment_pages: OSTD map failed: {:?}", err);
                    return Err(ElfError::NullPointer);
                }
            }
        };

        let dest_virt = phys.to_virt();
        if dest_virt.is_null() {
            // Mapped by now either way, so the leaf owns it and the exec's
            // address-space reset reclaims the range.
            return Err(ElfError::NullPointer);
        }

        // The frame allocator does not zero, so the ELF's `.bss` and every hole
        // between segments would leak the last owner's bytes to userland.
        if fresh {
            let _ = hhdm_fill_bytes(dest_virt, 0, PAGE_SIZE_4KB as usize, 0);
            fresh_pages += 1;
        }

        dst += PAGE_SIZE_4KB;
    }

    Ok(fresh_pages)
}

pub fn create_process_vm() -> u32 {
    create_process_vm_ref().map_or(INVALID_PROCESS_ID, |p| p.process_id)
}

/// Register a process and give it an address space, for callers that have no
/// process object of their own — tests and boot paths. A real spawn goes
/// through the scheduler's lease, so its accounting edge names its spawner.
pub fn create_process_vm_ref() -> Option<ProcessVmRef> {
    let process = slopos_ostd::process::process_spawn_root().ok()?;
    let vm = create_process_vm_for(process.clone());
    if vm.is_none() {
        if let Some(handle) = process.handle() {
            slopos_ostd::process::process_retire(handle);
        }
    }
    vm
}

/// Give `process` an address space, in the slot its registry handle names.
pub fn create_process_vm_for(process: KArc<Process>) -> Option<ProcessVmRef> {
    let layout = aslr::randomize_process_layout(&DEFAULT_PROCESS_LAYOUT);

    let Some(reservation) = VmReservation::claim(process) else {
        klog_info!("create_process_vm: could not claim the process's VM slot");
        return None;
    };
    let slot = reservation.slot;
    let process_id = reservation.process_id;
    let generation = reservation.generation;

    // Physical resources are allocated with no slot lock held.
    let mm_ctx_id = crate::mmu::alloc_mm_context_id();
    let vm_space = match VmSpace::new() {
        Ok(s) => s,
        Err(_) => {
            klog_info!(
                "create_process_vm: VmSpace::new failed (kernel-master / FrameAlloc not registered?)"
            );
            drop(reservation);
            return None;
        }
    };
    // The `CursorUnmapHook` callbacks route LUF policy by this
    // handle, and read 0 as "not a per-process space".
    vm_space.set_mm_ctx_handle(mm_ctx_id.raw());
    let vm_space_arc = match KArc::try_new(vm_space) {
        Ok(a) => a,
        Err(_) => {
            klog_info!("create_process_vm: KArc<VmSpace> heap alloc failed");
            drop(reservation);
            return None;
        }
    };

    {
        let mut proc = PROCESS_VMS[slot].lock();
        proc.process = Some(reservation.process.clone());
        proc.process_id = process_id;
        proc.generation = generation;
        proc.vm_space = Some(vm_space_arc);
        proc.vma_map.clear();
        // Bound before the first mapping, so every page is charged to its
        // owner rather than to nobody.
        proc.vma_map.bind_account(reservation.process.account());
        proc.code_start = layout.code_start;
        proc.data_start = layout.data_start;
        proc.heap_start = layout.heap_start;
        proc.heap_end = layout.heap_start;
        proc.heap_break = layout.heap_start;
        proc.stack_start = layout.stack_top - layout.stack_size;
        proc.stack_end = layout.stack_top;
        proc.flags = 0;

        let code_s = proc.code_start;
        let data_s = proc.data_start;
        let heap_s = proc.heap_start;
        let stack_s = proc.stack_start;
        let stack_e = proc.stack_end;
        // Code and data regions for a process that never execs, which an exec
        // swaps for its image's segments; no stack growth extent, because a
        // lazy region is charged too.
        let code_region = VmaRegion::new(
            Protection::RX,
            RegionBacking::Anonymous,
            false,
            RegionPurpose::Code,
        );
        let data_region = VmaRegion::new(
            Protection::RW,
            RegionBacking::Anonymous,
            false,
            RegionPurpose::Data,
        );

        if !add_vma_to_inner(&mut proc, code_s, data_s, code_region)
            || !add_vma_to_inner(&mut proc, data_s, heap_s, data_region)
            || !add_vma_to_inner(&mut proc, stack_s, stack_e, stack_region())
        {
            klog_info!("create_process_vm: Failed to seed initial VMAs");
            teardown_inner_mappings(&mut proc, slot_tlb_key(slot));
            proc.vm_space = None;
            // Unbind fully: a slot that kept its process reference would still
            // answer the generation check, so the next `claim` would refuse a
            // slot nothing uses.
            proc.process = None;
            proc.process_id = INVALID_PROCESS_ID;
            proc.generation = 0;
            drop(proc);
            drop(reservation);
            return None;
        }

        let stack_start = proc.stack_start;
        let stack_end = proc.stack_end;
        let stack_pages = ((stack_end - stack_start) / PAGE_SIZE_4KB) as u32;
        let stack_mapped = proc.vma_map.charge_frames(stack_pages).is_ok()
            && map_user_range(
                proc.vm_space
                    .as_mut()
                    .expect("create_process_vm: vm_space present before stack map"),
                stack_start,
                stack_end,
                stack_region().page_property(),
            )
            .is_some();
        if !stack_mapped {
            klog_info!("create_process_vm: Failed to map process stack");
            teardown_inner_mappings(&mut proc, slot_tlb_key(slot));
            proc.vm_space = None;
            proc.process = None;
            proc.process_id = INVALID_PROCESS_ID;
            proc.generation = 0;
            drop(proc);
            drop(reservation);
            return None;
        }

        klog_debug!("Created process VM space for PID {}", process_id);
    }
    tlb::register_process_tlb(slot_tlb_key(slot));
    Some(ProcessVmRef {
        process_id,
        handle: Handle::from_parts(slot as u32, generation),
    })
}

pub fn destroy_process_vm(process: ProcessId) {
    if let Some(unbound) = unbind_process_vm(process) {
        drop(unbound);
        klog_debug!("destroy_process_vm({}): page table cleanup done", process);
    }
}

/// An address space unbound from its slot whose frames are not back yet.
/// Dropping it returns them, then tells the killer they are.
pub(crate) struct Unbound {
    slot: usize,
    generation: u64,
    space: Option<KArc<VmSpace>>,
    process: Option<KArc<Process>>,
}

impl Drop for Unbound {
    fn drop(&mut self) {
        // Off the slot lock, which masks interrupts: the last reference frees
        // every frame and page table, and a compiler's are a gigabyte.
        drop(self.space.take());
        {
            let mut proc = PROCESS_VMS[self.slot].lock();
            if proc.releasing == Some(self.generation) {
                proc.releasing = None;
            }
        }
        crate::oom::note_released();

        // Retired after the unbind, so the id outlives every translation to the
        // address space it named.
        if let Some(process) = self.process.as_ref() {
            // No task of the process is left to size another, and its account
            // is still live, so the hand-over reaches a row.
            crate::memfd::memfd_bequeath(process.account());
            if let Some(handle) = process.handle() {
                slopos_ostd::process::process_retire(handle);
            }
        }
    }
}

/// Tear down `process`'s mappings and unbind its slot, leaving the frames to
/// the returned [`Unbound`]. `None` when the slot is not bound to it.
pub(crate) fn unbind_process_vm(process: ProcessId) -> Option<Unbound> {
    let slot = find_slot_for_pid(process)?;
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return None;
    }
    klog_debug!("destroy_process_vm({}): teardown_process_mappings", process);
    teardown_inner_mappings(&mut proc, slot_tlb_key(slot));
    // Cleared while the slot is still bound, after the shootdown above has
    // landed: otherwise the next occupant inherits this one's CPU set and
    // shoots down CPUs that never mapped it.
    tlb::unregister_process_tlb(slot_tlb_key(slot));
    let generation = proc.generation;
    let space = proc.vm_space.take();
    proc.releasing = Some(generation);
    proc.process_id = INVALID_PROCESS_ID;
    proc.generation = 0;
    proc.flags = 0;
    // Released off the slot lock by the `Unbound`: this can be the last
    // reference, and `Process::drop` returns the id to an allocator no lock
    // here covers.
    let process = proc.process.take();
    Some(Unbound {
        slot,
        generation,
        space,
        process,
    })
}

pub fn process_vm_alloc(process: ProcessId, size: u64, writable: bool) -> u64 {
    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return 0,
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return 0;
    }
    let size_aligned = (size + PAGE_SIZE_4KB - 1) & !(PAGE_SIZE_4KB - 1);
    if size_aligned == 0 {
        return 0;
    }
    let start_addr = proc.heap_end;
    let end_addr = start_addr + size_aligned;
    if end_addr > DEFAULT_PROCESS_LAYOUT.heap_max {
        klog_info!("process_vm_alloc: Heap overflow");
        return 0;
    }

    let heap_region = VmaRegion::new(
        Protection {
            read: true,
            write: writable,
            exec: false,
        },
        RegionBacking::Anonymous,
        true,
        RegionPurpose::Heap,
    );

    if !add_vma_to_inner(&mut proc, start_addr, end_addr, heap_region) {
        klog_info!("process_vm_alloc: Failed to record VMA");
        return 0;
    }

    proc.heap_end = end_addr;
    proc.heap_break = end_addr;
    start_addr
}

/// Tear down every bound address space.
pub fn init_process_vm() {
    slopos_ostd::process::quota::register_pages_reconciler(reconcile_page_charges);
    for i in 0..MAX_PROCESSES {
        // The slot's own process, so the teardown names the object rather than
        // a number that may already have been reissued.
        let bound = PROCESS_VMS[i].lock().process.clone();
        if let Some(process) = bound
            && let Some(id) = ProcessId::of(&process)
        {
            destroy_process_vm(id);
        }
    }

    for i in 0..MAX_PROCESSES {
        PROCESS_VMS[i].lock().reset();
    }
    klog_info!("Process VM manager initialized");
}

/// Report every bound address space's mapped-versus-charged page counts.
/// `try_lock` rather than `lock`: blocking would order the diagnostic console
/// behind every address-space operation.
fn reconcile_page_charges(report: &mut dyn FnMut(slopos_ostd::process::AccountId, u32, u32)) {
    for slot in PROCESS_VMS.iter() {
        let Some(guard) = slot.raw().try_lock() else {
            continue;
        };
        if guard.process.is_none() {
            continue;
        }
        let (walked, tracked, charged) = guard.vma_map.audit();
        // `walked` is recomputed from the tree, `tracked` the incrementally
        // maintained span; reporting the recomputed one makes drift visible.
        debug_assert_eq!(
            walked, tracked,
            "VmaMap span drifted from the tree it summarises"
        );
        report(guard.vma_map.account(), walked, charged);
    }
}

/// Process-address-space slot occupancy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessVmStats {
    pub total_processes: u32,
    pub active_processes: u32,
}

pub fn get_process_vm_stats() -> ProcessVmStats {
    ProcessVmStats {
        total_processes: MAX_PROCESSES as u32,
        active_processes: count_bound_slots(),
    }
}

/// Visit every bound address space with its process, its resident charge
/// brought up to date first: a hold that mapped or unmapped without syncing
/// would otherwise leave the ledger's frames stale until the next one. `f`
/// runs off the slot lock, so it may take locks the address-space operations
/// are ordered after.
pub(crate) fn for_each_bound(mut f: impl FnMut(Handle<ProcessVm>, &KArc<Process>)) {
    for (slot, vm) in PROCESS_VMS.iter().enumerate() {
        let seen = {
            let mut guard = vm.lock();
            match (&guard.process, &guard.vm_space) {
                (Some(process), Some(_)) => {
                    let seen = (
                        Handle::from_parts(slot as u32, guard.generation),
                        process.clone(),
                    );
                    guard.sync_resident_charge();
                    Some(seen)
                }
                _ => None,
            }
        };
        if let Some((handle, process)) = seen {
            f(handle, &process);
        }
    }
}

/// One page of a file a process maps, as [`trim_file_pages`] found it.
#[derive(Clone, Copy)]
pub struct AgedPage {
    pub map: FileMapRef,
    pub page: u64,
    /// Used since the last look.
    pub used: bool,
}

/// Where the next [`trim_file_pages`] goes on: an address in one slot.
#[derive(Clone, Copy, Default)]
pub struct TrimCursor {
    slot: usize,
    addr: u64,
    passed_over: bool,
}

impl TrimCursor {
    /// Whether a process was left alone because it was in use.
    pub fn passed_over(&self) -> bool {
        self.passed_over
    }
}

/// Pages of address space one [`trim_file_pages`] looks at, with interrupts off.
pub const TRIM_SPAN_PAGES: usize = 128;

/// Look at the file pages in the next span of some process: rest the ones used
/// since the last look, and take the others from the process. Every page looked
/// at goes to `seen`; the frames taken go to `taken`, to be dropped once this
/// has let the process go. Both have room for [`TRIM_SPAN_PAGES`] and are
/// empty.
///
/// `false` once every process has been passed over. Waits for nobody: a process
/// whose lock or address space is in use is left for the next round.
pub fn trim_file_pages(
    at: &mut TrimCursor,
    seen: &mut KVec<AgedPage>,
    taken: &mut KVec<UFrame<AnonymousMeta>>,
) -> bool {
    while let Some(vm) = PROCESS_VMS.get(at.slot) {
        let more = match vm.raw().try_lock() {
            Some(mut guard) => trim_span(&mut guard, at, seen, taken),
            None => {
                at.passed_over = true;
                false
            }
        };
        if more {
            return true;
        }
        at.slot += 1;
        at.addr = 0;
    }
    false
}

/// [`trim_file_pages`] in one process, from the cursor on. `false` when it has no
/// file page left there.
fn trim_span(
    vm: &mut ProcessVm,
    at: &mut TrimCursor,
    seen: &mut KVec<AgedPage>,
    taken: &mut KVec<UFrame<AnonymousMeta>>,
) -> bool {
    let ProcessVm {
        vm_space, vma_map, ..
    } = vm;
    let Some(vm_space) = vm_space.as_mut() else {
        return false;
    };
    if !crate::user_mappings::vm_space_is_exclusive(vm_space) {
        at.passed_over = true;
        return false;
    }
    let Some((from, end, region)) = next_file_leaf(vma_map, vm_space, at.addr) else {
        return false;
    };
    let to = end.min(from.saturating_add(TRIM_SPAN_PAGES as u64 * PAGE_SIZE_4KB));
    let page_of = |va: u64| region.1.file_page_at((va - region.0) / PAGE_SIZE_4KB);
    let _ = crate::user_mappings::age_set_pages_4kb(
        vm_space,
        VirtAddr::new(from),
        VirtAddr::new(to),
        |va, _, used| match page_of(va.as_u64()) {
            Some((map, page, _)) if seen.push(AgedPage { map, page, used }).is_ok() => {
                if used {
                    LeafAge::Rest
                } else {
                    LeafAge::Take
                }
            }
            _ => LeafAge::Keep,
        },
        |_, _, frame| {
            // Room for the span was made, so nothing is dropped in here.
            let _ = taken.push(frame);
        },
    );
    at.addr = to;
    vm.sync_resident_charge();
    true
}

/// The first page at or past `from` that is mapped from a file through a region
/// the process may not store to: its address, its region's end, and the
/// region's start with the region.
fn next_file_leaf<'m>(
    map: &'m VmaMap,
    vm_space: &KArc<VmSpace>,
    from: u64,
) -> Option<(u64, u64, (u64, &'m VmaRegion))> {
    map.iter_from(from).find_map(|(start, end, region)| {
        region.filemap_ref()?;
        if region.is_shared() && region.protection.write {
            return None;
        }
        let (va, _, _) = crate::user_mappings::next_leaf_4kb(
            vm_space,
            VirtAddr::new(start.max(from)),
            VirtAddr::new(end),
        )
        .ok()??;
        Some((va.as_u64(), end, (start, region)))
    })
}

/// Whether the address space `handle` named has been torn down, and with it
/// every frame and every promise it held.
pub(crate) fn process_vm_released(handle: Handle<ProcessVm>) -> bool {
    let Some(vm) = PROCESS_VMS.get(handle.slot() as usize) else {
        return true;
    };
    let guard = vm.lock();
    if guard.process_id != INVALID_PROCESS_ID && guard.generation == handle.generation() {
        return guard.vm_space.is_none();
    }
    guard.releasing != Some(handle.generation())
}

pub fn process_vm_get_region(process: ProcessId, addr: u64) -> Option<VmaRegion> {
    let slot = find_slot_for_pid(process)?;
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return None;
    }

    let aligned_addr = addr & !(PAGE_SIZE_4KB - 1);
    let (_start, _end, region) = guard.vma_map.find_containing(aligned_addr)?;
    Some(region.clone())
}

/// Where a futex word in a shared mapping lives: the backing object's
/// identity and the word's byte offset into it. Every address space mapping
/// the object derives the same pair, whatever address it mapped it at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SharedFutexWord {
    pub object: u64,
    pub offset: u64,
}

/// Tags keeping a memfd identity and a file page-set identity apart.
const FUTEX_OBJECT_MEMFD: u64 = 1 << 63;
const FUTEX_OBJECT_FILE: u64 = 1 << 62;

/// The shared object a non-private futex word at `va` lives in.
///
/// `Ok(None)` when `va` is mapped but not over a shared object — private
/// anonymous memory, a private file mapping — so the word is the address
/// space's own. `Err` when nothing maps `va`.
pub fn process_vm_shared_futex_word(
    process: ProcessId,
    va: u64,
) -> Result<Option<SharedFutexWord>, ()> {
    let slot = find_slot_for_pid(process).ok_or(())?;
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return Err(());
    }
    let page = va & !(PAGE_SIZE_4KB - 1);
    let (start, _end, region) = guard.vma_map.find_containing(page).ok_or(())?;
    match &region.backing {
        RegionBacking::SharedMemfd { handle } => {
            // Through the page table rather than the region's start: a split
            // region keeps the handle but not where in the object it begins.
            let vm_space = guard.vm_space.as_ref().ok_or(())?;
            let pa = crate::user_mappings::virt_to_phys_4kb(vm_space, VirtAddr::new(va)).as_u64();
            let (identity, base, size) = crate::memfd::memfd_futex_object(*handle);
            let offset = pa.checked_sub(base.as_u64()).ok_or(())?;
            if pa == 0 || base.is_null() || offset >= size as u64 {
                return Err(());
            }
            Ok(Some(SharedFutexWord {
                object: FUTEX_OBJECT_MEMFD | (identity & (FUTEX_OBJECT_FILE - 1)),
                offset,
            }))
        }
        RegionBacking::File {
            map,
            first_page,
            private: false,
        } => {
            let page_index = first_page.saturating_add((page - start) / PAGE_SIZE_4KB);
            Ok(Some(SharedFutexWord {
                object: FUTEX_OBJECT_FILE | ((map.slot as u64) << 32) | map.generation as u64,
                offset: page_index
                    .saturating_mul(PAGE_SIZE_4KB)
                    .saturating_add(va & (PAGE_SIZE_4KB - 1)),
            }))
        }
        _ => Ok(None),
    }
}

pub fn process_vm_get_stack_top(process: ProcessId) -> u64 {
    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return 0,
    };
    let guard = PROCESS_VMS[slot].lock();
    if guard.process_id != process.id() {
        return 0;
    }
    guard.stack_end
}

/// Take every present stack frame out of the page table into `gathered`.
fn gather_stack_frames(
    vm_space: &mut KArc<VmSpace>,
    start: u64,
    end: u64,
    gathered: &mut KVec<UFrame<AnonymousMeta>>,
) -> Result<(), ()> {
    let mut addr = start;
    while addr < end {
        match crate::user_mappings::unmap_4kb_user_take(vm_space, VirtAddr::new(addr)) {
            Ok(Some(frame)) => gathered.push(frame).map_err(|_| ())?,
            Ok(None) => {}
            Err(err) => {
                klog_info!("process_vm_reset_stack: unmap failed: {:?}", err);
                return Err(());
            }
        }
        addr += PAGE_SIZE_4KB;
    }
    Ok(())
}

pub fn process_vm_reset_stack(process: ProcessId) -> bool {
    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return false,
    };

    // Read the extent before taking the slot lock: allocating under that
    // IRQs-off lock can itself trigger a cross-CPU drain, and deadlock.
    let (stack_start, stack_end) = slot_read_lock_free(PROCESS_VMS[slot].raw(), |inner| {
        (inner.stack_start, inner.stack_end)
    });
    if stack_end <= stack_start {
        return false;
    }
    let page_count = ((stack_end - stack_start) / PAGE_SIZE_4KB) as usize;

    // Gathering the frames tears the whole stack down as one operation, so the
    // replacement mapping is installed against a settled address space.
    let mut gathered: KVec<UFrame<AnonymousMeta>> = match KVec::with_capacity(page_count) {
        Ok(v) => v,
        Err(_) => return false,
    };

    let result = {
        let mut guard = PROCESS_VMS[slot].lock();
        if guard.process_id != process.id() {
            false
        } else if guard.vma_map.charge_frames(page_count as u32).is_err() {
            false
        } else {
            let inner = &mut *guard;
            let remapped = match inner.vm_space.as_mut() {
                Some(vm_space_ref) => {
                    gather_stack_frames(vm_space_ref, stack_start, stack_end, &mut gathered).is_ok()
                        && map_user_range(
                            vm_space_ref,
                            stack_start,
                            stack_end,
                            stack_region().page_property(),
                        )
                        .is_some()
                }
                None => false,
            };
            if remapped {
                inner.vma_map.refund_frames(gathered.len() as u32);
                true
            } else {
                inner
                    .vma_map
                    .refund_frames((page_count as u32).saturating_add(gathered.len() as u32));
                false
            }
        }
    };

    // Shootdown of the old mappings, off the slot lock with interrupts
    // enabled.
    tlb::flush_all_for_process(slot_tlb_key(slot));

    // The old frames are now safe to release.
    drop(gathered);

    result
}

/// Set the process program break (Linux `brk` semantics).
///
/// Returns exactly `new_brk` on success; a query (`new_brk == 0`) or an
/// out-of-range request returns the current break unchanged; a mapping
/// failure returns 0. Userland allocators rely on that exact-equality
/// handshake, so never page-round the returned value. Page granularity is
/// internal: the mapped extent tracks `round_up_4k(heap_break)` in `heap_end`.
pub fn process_vm_brk(process: ProcessId, new_brk: u64) -> u64 {
    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return 0,
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return 0;
    }

    if new_brk == 0 {
        return proc.heap_break;
    }

    if new_brk < proc.heap_start || new_brk > DEFAULT_PROCESS_LAYOUT.heap_max {
        return proc.heap_break;
    }

    let new_end = match new_brk.checked_add(PAGE_SIZE_4KB - 1) {
        Some(v) => v & !(PAGE_SIZE_4KB - 1),
        None => return proc.heap_break,
    };

    if new_end > proc.heap_end {
        let start_addr = proc.heap_end;
        let end_addr = new_end;
        // Lazy: a compiler's `brk` grows in hundreds of megabytes and touches a
        // fraction of it, and mapping the whole extent under this IRQs-off lock
        // is both the allocation cost and the latency.
        let heap_region = VmaRegion::new(
            Protection::RW,
            RegionBacking::Anonymous,
            true,
            RegionPurpose::Heap,
        );

        if !add_vma_to_inner(&mut proc, start_addr, end_addr, heap_region) {
            return 0;
        }
        proc.heap_end = new_end;
    } else if new_end < proc.heap_end {
        let start_addr = new_end;
        let end_addr = proc.heap_end;

        match unmap_and_free_range_inner(&mut *proc, start_addr, end_addr) {
            Ok(_) => {}
            Err(err) => {
                klog_info!("process_vm_brk: shrink unmap failed: {:?}", err);
                return 0;
            }
        };
        proc.vma_map
            .remove_range(start_addr, end_addr, |_, _, _| {});

        proc.heap_end = new_end;
    }

    proc.heap_break = new_brk;
    proc.heap_break
}

fn find_mmap_gap_inner(inner: &ProcessVm, size: u64) -> u64 {
    use crate::memory_layout_defs::{PROCESS_MMAP_END_VA, PROCESS_MMAP_START_VA};

    if size == 0 {
        return 0;
    }

    inner
        .vma_map
        .find_gap(PROCESS_MMAP_START_VA, PROCESS_MMAP_END_VA, size)
        .unwrap_or(0)
}

pub fn process_vm_mmap(
    process: ProcessId,
    addr_hint: u64,
    length: u64,
    prot: u64,
    flags_val: u64,
    fd: i64,
    offset: u64,
) -> u64 {
    process_vm_mmap_inner(
        process, addr_hint, length, prot, flags_val, fd, offset, None,
    )
}

/// Extended mmap for shared mappings. `memfd_raw` is the packed memfd handle
/// from the fd's `OpenFile.handle` (resolved by the syscall handler).
pub fn process_vm_mmap_shared(
    process: ProcessId,
    addr_hint: u64,
    length: u64,
    prot: u64,
    flags_val: u64,
    offset: u64,
    memfd_raw: usize,
) -> u64 {
    process_vm_mmap_inner(
        process,
        addr_hint,
        length,
        prot,
        flags_val,
        -1,
        offset,
        Some(crate::memfd::handle_from_raw(memfd_raw)),
    )
}

/// Map a SlopRing region into `process`. `paddrs` lists the `RingMeta` frame
/// physical addresses, one per 4 KiB page in region order.
/// Each PTE takes an independent ref on its frame, so a mapping that outlives
/// the ring fd cannot UAF. Returns the user virtual base address, or `0` on
/// failure — partial maps are rolled back.
pub fn process_vm_map_ring(process: ProcessId, paddrs: &[PhysAddr]) -> u64 {
    use crate::user_mappings::{map_ring_4kb_user, unmap_ring_4kb_user};

    if paddrs.is_empty() {
        return 0;
    }
    let size = (paddrs.len() as u64) * PAGE_SIZE_4KB;

    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return 0,
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return 0;
    }

    let start_addr = find_mmap_gap_inner(&proc, size);
    if start_addr == 0 {
        klog_info!("process_vm_map_ring: no free region for {} bytes", size);
        return 0;
    }
    let end_addr = start_addr + size;

    let region = VmaRegion::new(
        Protection::RW,
        RegionBacking::Ring,
        false,
        RegionPurpose::General,
    );

    let inner = &mut *proc;
    // Charged before a single PTE is written, so a refusal costs no rollback.
    let ring_pages = match inner.vma_map.reserve_pages(start_addr, end_addr) {
        Ok(r) => r,
        Err(_) => {
            klog_info!("process_vm_map_ring: address space is at its page ceiling");
            return 0;
        }
    };
    let vm_space = inner
        .vm_space
        .as_mut()
        .expect("process_vm_map_ring: vm_space present for live pid");

    let prop = region.page_property();

    for (i, pa) in paddrs.iter().enumerate() {
        let vaddr = start_addr + (i as u64) * PAGE_SIZE_4KB;
        if let Err(err) = map_ring_4kb_user(vm_space, VirtAddr::new(vaddr), *pa, prop) {
            klog_info!("process_vm_map_ring: cursor map failed: {:?}", err);
            for j in 0..i {
                let rv = start_addr + (j as u64) * PAGE_SIZE_4KB;
                if let Err(rollback_err) = unmap_ring_4kb_user(vm_space, VirtAddr::new(rv)) {
                    klog_info!(
                        "process_vm_map_ring: rollback unmap failed: {:?}",
                        rollback_err
                    );
                    return 0;
                }
            }
            return 0;
        }
    }

    inner
        .vma_map
        .insert_unreserved(start_addr, end_addr, region, ring_pages);

    start_addr
}

/// Base address an mmap lands at: `MAP_FIXED` clears the requested range,
/// anything else takes a gap. `0` if the request cannot be satisfied.
///
/// Out of line because the `MAP_FIXED` arm's frame is what the 2 KiB stack
/// gate measures against every mmap caller.
#[inline(never)]
fn resolve_mmap_base(
    inner: &mut ProcessVm,
    slot: usize,
    addr_hint: u64,
    size: u64,
    is_fixed: bool,
) -> u64 {
    use crate::memory_layout_defs::{PROCESS_MMAP_END_VA, PROCESS_MMAP_START_VA};

    if !is_fixed {
        let chosen = find_mmap_gap_inner(inner, size);
        if chosen == 0 {
            klog_info!("process_vm_mmap: No free region found for {} bytes", size);
        }
        return chosen;
    }

    if (addr_hint & (PAGE_SIZE_4KB - 1)) != 0 {
        klog_info!("process_vm_mmap: MAP_FIXED address not page-aligned");
        return 0;
    }
    if addr_hint < PROCESS_MMAP_START_VA
        || addr_hint
            .checked_add(size)
            .is_none_or(|end| end > PROCESS_MMAP_END_VA)
    {
        klog_info!("process_vm_mmap: MAP_FIXED address out of mmap region");
        return 0;
    }
    let end_addr = addr_hint + size;
    let overlaps = match collect_overlapping_vmas(inner, addr_hint, end_addr) {
        Ok(overlaps) => overlaps,
        Err(_) => {
            klog_info!("process_vm_mmap MAP_FIXED: overlap allocation failed");
            return 0;
        }
    };
    // Force a panic fatal while `vm_space` is out of `inner`; unwinding
    // through the half-mutated global would leave it torn for later
    // syscalls.
    let abort_guard = AbortOnUnwind::new();
    let mut vm_space_taken = inner
        .vm_space
        .take()
        .expect("process_vm_mmap MAP_FIXED: vm_space present for live pid");

    for (overlap_start, overlap_end, region) in overlaps.iter() {
        match unmap_region_range_dir(
            &mut vm_space_taken,
            slot_tlb_key(slot),
            *overlap_start,
            *overlap_end,
            region,
        ) {
            Ok(unmapped) => {
                inner
                    .vma_map
                    .refund_frames(unmapped.owed_under(region.commit));
            }
            Err(err) => {
                inner
                    .vma_map
                    .refund_frames(err.unmapped.owed_under(region.commit));
                if err.processed_end > addr_hint {
                    inner.vma_map.remove_range(
                        addr_hint,
                        err.processed_end,
                        |removed_start, removed_end, region| {
                            let _ = dec_removed_shared_mapcount(removed_start, removed_end, region);
                        },
                    );
                }
                klog_info!(
                    "process_vm_mmap MAP_FIXED: overlap unmap failed: {:?}",
                    err.err
                );
                inner.vm_space = Some(vm_space_taken);
                abort_guard.disarm();
                return 0;
            }
        }
    }

    inner
        .vma_map
        .remove_range(addr_hint, end_addr, |removed_start, removed_end, region| {
            let _ = dec_removed_shared_mapcount(removed_start, removed_end, region);
        });

    inner.vm_space = Some(vm_space_taken);
    abort_guard.disarm();

    addr_hint
}

fn process_vm_mmap_inner(
    process: ProcessId,
    addr_hint: u64,
    length: u64,
    prot: u64,
    flags_val: u64,
    fd: i64,
    offset: u64,
    memfd_handle: Option<crate::memfd::MemfdHandle>,
) -> u64 {
    use slopos_abi::syscall::{MAP_ANONYMOUS, MAP_FIXED, MAP_NORESERVE, MAP_PRIVATE, MAP_SHARED};

    let is_shared = flags_val & MAP_SHARED != 0;
    let is_anonymous = flags_val & MAP_ANONYMOUS != 0;
    let is_private = flags_val & MAP_PRIVATE != 0;

    if is_shared && is_private {
        return 0;
    }
    if is_shared {
        if memfd_handle.is_none() || offset != 0 {
            klog_info!("process_vm_mmap: MAP_SHARED requires memfd_handle and offset=0");
            return 0;
        }
    } else {
        if !is_anonymous || !is_private {
            klog_info!("process_vm_mmap: requires MAP_ANONYMOUS|MAP_PRIVATE or MAP_SHARED");
            return 0;
        }
        if fd != -1 || offset != 0 {
            klog_info!("process_vm_mmap: fd must be -1 and offset 0 for anonymous");
            return 0;
        }
    }

    if length == 0 {
        return 0;
    }

    let size = match length.checked_add(PAGE_SIZE_4KB - 1) {
        Some(v) => v & !(PAGE_SIZE_4KB - 1),
        None => return 0,
    };

    let shared_info = if is_shared {
        let Some((phys, memfd_size, pages)) = memfd_handle.and_then(crate::memfd::memfd_get_info)
        else {
            klog_info!("process_vm_mmap: invalid or unsized memfd_handle");
            return 0;
        };
        if size > memfd_size as u64 {
            klog_info!(
                "process_vm_mmap: requested size {} > memfd size {}",
                size,
                memfd_size
            );
            return 0;
        }
        Some((phys, pages))
    } else {
        None
    };

    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return 0,
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return 0;
    }

    let start_addr =
        resolve_mmap_base(&mut proc, slot, addr_hint, size, flags_val & MAP_FIXED != 0);
    if start_addr == 0 {
        return 0;
    }

    let end_addr = start_addr + size;

    if let Some((phys, _pages)) = shared_info {
        // `shared_info` is Some only on the MAP_SHARED path, whose validation
        // above proved a memfd handle is present.
        let memfd_handle = memfd_handle.expect("shared mapping requires a memfd handle");

        let shared_region = VmaRegion::new(
            protection_from(prot),
            RegionBacking::SharedMemfd {
                handle: memfd_handle,
            },
            false,
            RegionPurpose::General,
        );

        let inner = &mut *proc;
        let shared_pages = match inner.vma_map.reserve_pages(start_addr, end_addr) {
            Ok(r) => r,
            Err(_) => {
                klog_info!("process_vm_mmap shared: address space is at its page ceiling");
                return 0;
            }
        };
        let vm_space_for_shared = inner
            .vm_space
            .as_mut()
            .expect("process_vm_mmap shared: vm_space present for live pid");
        let page_count = (size / PAGE_SIZE_4KB) as u32;

        let prop = shared_region.page_property();

        for i in 0..page_count {
            let vaddr = start_addr + (i as u64) * PAGE_SIZE_4KB;
            let paddr = PhysAddr::new(phys.as_u64() + (i as u64) * PAGE_SIZE_4KB);
            if let Err(err) =
                map_4kb_user_shared(vm_space_for_shared, VirtAddr::new(vaddr), paddr, prop)
            {
                klog_info!("process_vm_mmap shared: OSTD cursor map failed: {:?}", err);
                for j in 0..i {
                    let rv = start_addr + (j as u64) * PAGE_SIZE_4KB;
                    if let Err(rollback_err) =
                        unmap_4kb_user(vm_space_for_shared, VirtAddr::new(rv))
                    {
                        klog_info!(
                            "process_vm_mmap shared: rollback unmap failed: {:?}",
                            rollback_err
                        );
                        return 0;
                    }
                }
                return 0;
            }
        }

        inner
            .vma_map
            .insert_unreserved(start_addr, end_addr, shared_region, shared_pages);

        crate::memfd::memfd_inc_mapcount_by(memfd_handle, page_count);

        start_addr
    } else {
        let region = if flags_val & MAP_NORESERVE != 0 {
            prot_to_region(prot).noreserve()
        } else {
            prot_to_region(prot)
        };

        if !add_vma_to_inner(&mut proc, start_addr, end_addr, region) {
            klog_info!("process_vm_mmap: Failed to insert VMA");
            return 0;
        }

        start_addr
    }
}

/// The VMA a file mapping installs. Always `lazy`: the pages arrive from the
/// device on the fault that touches them.
fn file_region(prot: u64, backing: RegionBacking) -> VmaRegion {
    VmaRegion::new(protection_from(prot), backing, true, RegionPurpose::General)
}

fn file_mmap_extent(length: u64) -> Option<u64> {
    if length == 0 {
        return None;
    }
    Some(length.checked_add(PAGE_SIZE_4KB - 1)? & !(PAGE_SIZE_4KB - 1))
}

/// Map a file lazily. `map` names the filesystem's page set for the inode and
/// `first_page` the file page index at the mapping's start; `private` selects
/// MAP_PRIVATE, whose faults copy the set's page into a page of their own.
///
/// Nothing is populated, which is what lets a mapping be larger than memory —
/// but the whole extent is reserved against the set up front, because that
/// reservation is what keeps it alive for the faults.
///
/// Returns the user base address, or `0`.
pub fn process_vm_mmap_file(
    process: ProcessId,
    addr_hint: u64,
    length: u64,
    prot: u64,
    flags_val: u64,
    map: FileMapRef,
    first_page: u64,
    private: bool,
) -> u64 {
    use slopos_abi::syscall::MAP_FIXED;

    let Some(size) = file_mmap_extent(length) else {
        return 0;
    };

    let Some(slot) = find_slot_for_pid(process) else {
        return 0;
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return 0;
    }

    let start_addr =
        resolve_mmap_base(&mut proc, slot, addr_hint, size, flags_val & MAP_FIXED != 0);
    if start_addr == 0 {
        return 0;
    }
    let end_addr = start_addr + size;
    let page_count = (size / PAGE_SIZE_4KB) as u32;

    // Only a shared writable mapping arms writeback: a private one never
    // publishes its stores, and a read-only one must not cause an unmodified
    // file to be rewritten.
    let writable = !private && prot & slopos_abi::syscall::PROT_WRITE != 0;
    if !crate::filemap_hook::filemap_retain(map, page_count, writable, proc.vma_map.account()) {
        klog_info!("process_vm_mmap file: the page set handle is stale");
        return 0;
    }

    let inner = &mut *proc;
    let region = file_region(
        prot,
        RegionBacking::File {
            map,
            first_page,
            private,
        },
    );
    if inner.vma_map.insert(start_addr, end_addr, region).is_err() {
        klog_info!("process_vm_mmap file: address space is at its page ceiling");
        crate::filemap_hook::filemap_release(map, page_count);
        return 0;
    }

    start_addr
}

/// The distinct file page sets `[addr, end)` maps, for `msync(2)`.
///
/// `None` if the range has a hole — `msync`'s `ENOMEM`. Empty means the range
/// is mapped but nothing in it is file-backed, which `msync` calls success.
pub fn process_vm_collect_filemaps(
    process: ProcessId,
    addr: u64,
    end: u64,
) -> Option<KVec<FileMapRef>> {
    let slot = find_slot_for_pid(process)?;
    let proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return None;
    }

    let mut maps: KVec<FileMapRef> = KVec::new();
    let mut covered = addr;
    for (vma_start, vma_end, region) in proc.vma_map.iter() {
        if vma_end <= covered {
            continue;
        }
        if vma_start > covered {
            return None;
        }
        if let Some(map) = region.filemap_ref()
            && !maps.iter().any(|m| *m == map)
            && maps.push(map).is_err()
        {
            return None;
        }
        covered = vma_end;
        if covered >= end {
            break;
        }
    }
    if covered < end {
        return None;
    }
    Some(maps)
}

/// Unmap `[addr, addr + length)`, rounded up to whole pages.
///
/// # Errors
///
/// `EINVAL` for an unaligned, empty or out-of-range span or a process with no
/// address space, `EPERM` when the span covers executable code, `ENOMEM` when
/// the bookkeeping cannot be allocated or the unmap fails part-way.
pub fn process_vm_munmap(process: ProcessId, addr: u64, length: u64) -> Result<(), Errno> {
    if length == 0 || (addr & (PAGE_SIZE_4KB - 1)) != 0 {
        return Err(Errno::EINVAL);
    }

    let size = match length.checked_add(PAGE_SIZE_4KB - 1) {
        Some(v) => v & !(PAGE_SIZE_4KB - 1),
        None => return Err(Errno::EINVAL),
    };

    let end = match addr.checked_add(size) {
        Some(v) => v,
        None => return Err(Errno::EINVAL),
    };

    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return Err(Errno::EINVAL),
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return Err(Errno::EINVAL);
    }

    if addr >= crate::memory_layout_defs::USER_SPACE_END_VA
        || end > crate::memory_layout_defs::USER_SPACE_END_VA
    {
        return Err(Errno::EINVAL);
    }

    let inner = &mut *proc;

    // munmap of an executable mapping is forbidden.
    for (s, e, r) in inner.vma_map.iter() {
        if s < end && e > addr && r.protection.exec {
            return Err(Errno::EPERM);
        }
    }

    // Unmap first, then remove VMA metadata only after OSTD accepted every page.
    let overlaps = match collect_overlapping_vmas(inner, addr, end) {
        Ok(overlaps) => overlaps,
        Err(_) => {
            klog_info!("process_vm_munmap: overlap allocation failed");
            return Err(Errno::ENOMEM);
        }
    };
    let abort_guard = AbortOnUnwind::new();
    let mut vm_space_taken = inner
        .vm_space
        .take()
        .expect("process_vm_munmap: vm_space present for live pid");

    for (overlap_start, overlap_end, region) in overlaps.iter() {
        match unmap_region_range_dir(
            &mut vm_space_taken,
            slot_tlb_key(slot),
            *overlap_start,
            *overlap_end,
            region,
        ) {
            Ok(unmapped) => {
                inner
                    .vma_map
                    .refund_frames(unmapped.owed_under(region.commit));
            }
            Err(err) => {
                inner
                    .vma_map
                    .refund_frames(err.unmapped.owed_under(region.commit));
                if err.processed_end > addr {
                    inner.vma_map.remove_range(
                        addr,
                        err.processed_end,
                        |removed_start, removed_end, region| {
                            let _ = dec_removed_shared_mapcount(removed_start, removed_end, region);
                        },
                    );
                }
                klog_info!("process_vm_munmap: unmap failed: {:?}", err.err);
                inner.vm_space = Some(vm_space_taken);
                abort_guard.disarm();
                return Err(Errno::ENOMEM);
            }
        }
    }

    let mut released_page_set = false;
    inner
        .vma_map
        .remove_range(addr, end, |removed_start, removed_end, region| {
            released_page_set |= dec_removed_shared_mapcount(removed_start, removed_end, region);
        });

    inner.vm_space = Some(vm_space_taken);

    abort_guard.disarm();
    drop(proc);
    // The per-process lock is gone; complete the writeback the release queued
    // rather than leaving it to the next `acquire` or the ext4 flusher.
    if released_page_set {
        crate::filemap_hook::filemap_drain();
    }
    Ok(())
}

/// Making a page executable that was not forfeits the process's program,
/// under the lock that applies it, so no other thread can make the page
/// writable between the test and the change.
///
/// # Errors
///
/// An empty span succeeds, as on Linux. `EINVAL` for an unaligned address or
/// a process with no address space, `ENOMEM` for a span that is not wholly
/// mapped user space, a commit the ledger refuses or page tables refused
/// part-way, `EACCES` for making a shared file mapping writable.
pub fn process_vm_mprotect(
    process: ProcessId,
    addr: u64,
    length: u64,
    prot: u64,
) -> Result<(), Errno> {
    if (addr & (PAGE_SIZE_4KB - 1)) != 0 {
        return Err(Errno::EINVAL);
    }
    if length == 0 {
        return Ok(());
    }

    let end = length
        .checked_add(PAGE_SIZE_4KB - 1)
        .map(|v| v & !(PAGE_SIZE_4KB - 1))
        .and_then(|size| addr.checked_add(size))
        .ok_or(Errno::ENOMEM)?;

    let slot = match find_slot_for_pid(process) {
        Some(s) => s,
        None => return Err(Errno::EINVAL),
    };
    let mut proc = PROCESS_VMS[slot].lock();
    if proc.process_id != process.id() {
        return Err(Errno::EINVAL);
    }

    if end > crate::memory_layout_defs::USER_SPACE_END_VA {
        return Err(Errno::ENOMEM);
    }

    let new_prot = prot_to_region(prot);
    let mut makes_code = false;

    // Widening a shared file mapping is write access to the file, and the
    // descriptor that authorised it — with the seal and the mount's read-only
    // flag — is not reachable from here. A private mapping publishes nothing.
    let mut cursor = addr;
    while cursor < end {
        let Some((_, vma_end, region)) = proc.vma_map.find_containing(cursor) else {
            klog_info!("process_vm_mprotect: Range not covered by VMA");
            return Err(Errno::ENOMEM);
        };
        if region.is_shared()
            && region.filemap_ref().is_some()
            && new_prot.protection.write
            && !region.protection.write
        {
            return Err(Errno::EACCES);
        }
        makes_code |= new_prot.protection.exec && !region.protection.exec;
        cursor = vma_end;
    }
    if makes_code && let Some(owner) = proc.process.as_deref() {
        owner.forfeit_program();
    }

    // Splits at both ends, so a sub-range does not rewrite the protection of
    // every page of its enclosing VMA.
    match proc.vma_map.protect_range(addr, end, new_prot.protection) {
        Ok(()) => {}
        Err(ProtectError::Hole(hole)) => {
            klog_info!(
                "process_vm_mprotect: no VMA covers 0x{:x} in the requested range",
                hole
            );
            return Err(Errno::ENOMEM);
        }
        Err(ProtectError::Commit(_)) => return Err(Errno::ENOMEM),
    }
    if let Some(vm_space) = proc.vm_space.as_mut() {
        if let Err(err) = protect_range_4kb(
            vm_space,
            VirtAddr::new(addr),
            VirtAddr::new(end),
            new_prot.page_property(),
        ) {
            klog_info!("process_vm_mprotect: OSTD protect failed: {:?}", err);
            // The partial walk already narrowed some entries, so the peers must
            // drop them even here. The VMA records now say what was asked for
            // rather than what landed; a half-applied `mprotect` has no correct
            // rollback to offer, and the next fault reconciles them.
            tlb::flush_all_for_process(slot_tlb_key(slot));
            return Err(Errno::ENOMEM);
        }
        // The cursor issues only a local INVLPG. Without this, a peer CPU
        // keeps the old wider translation and a page just made read-only
        // stays writable there for as long as its entry survives.
        tlb::flush_all_for_process(slot_tlb_key(slot));
    }

    Ok(())
}

/// `(vaddr, a reference on the page's frame, the leaf's property)`, captured
/// under the parent's per-process lock. The reference is what the child maps:
/// taken once the lock is dropped, a sibling thread's `munmap` could free the
/// frame first, and its write could find the page unshared and land in the
/// child.
type ClonePageSnapshot = (u64, UFrame<AnonymousMeta>, PageProperty);

/// Snapshot entries per chunk. The walk is O(resident pages), so a single
/// `KVec` passes the slab's 1 MiB ceiling once the parent holds ~40 MiB;
/// chunking makes that an `ENOMEM` fork rather than a kernel panic.
const CLONE_CHUNK_PAGES: usize = 2048;

/// One VMA's page snapshots.
type ClonePageChunks = KVec<KVec<ClonePageSnapshot>>;

/// Captured parent-VMA + snapshot tuple, owned so the clone body never holds
/// the parent lock across a stack-allocated snapshot.
type CloneVmaEntry = (u64, u64, VmaRegion, ClonePageChunks, ForkedBacking);

/// The references a child's mapping needs on the file or memfd behind it, taken
/// under the parent's per-process lock: once that goes, a sibling thread's
/// `munmap` can let go of the last one. Given back on drop, unless the child's
/// region took them over.
struct ForkedBacking {
    file: Option<FileMapRef>,
    memfd: Option<crate::memfd::MemfdHandle>,
    pages: u32,
}

impl ForkedBacking {
    const NONE: Self = Self {
        file: None,
        memfd: None,
        pages: 0,
    };

    /// `None` for a file whose set is gone.
    fn take(region: &VmaRegion, pages: u32, holder: AccountId) -> Option<Self> {
        let mut taken = Self {
            pages,
            ..Self::NONE
        };
        if let Some(memfd) = region.memfd_handle() {
            crate::memfd::memfd_inc_mapcount_by(memfd, pages);
            taken.memfd = Some(memfd);
        }
        if let Some(map) = region.filemap_ref() {
            // `is_shared()` and not just the write bit: arming writeback for a
            // `MAP_PRIVATE` mapping rewrites a file nothing modified.
            let writable = region.is_shared() && region.protection.write;
            if !crate::filemap_hook::filemap_retain(map, pages, writable, holder) {
                return None;
            }
            taken.file = Some(map);
        }
        Some(taken)
    }

    /// The child's region answers for them from here on.
    fn hand_over(mut self) {
        self.file = None;
        self.memfd = None;
    }
}

impl Drop for ForkedBacking {
    fn drop(&mut self) {
        if let Some(memfd) = self.memfd.take() {
            crate::memfd::memfd_dec_mapcount_by(memfd, self.pages);
        }
        if let Some(map) = self.file.take() {
            crate::filemap_hook::filemap_release(map, self.pages);
        }
    }
}

fn push_clone_snapshot(chunks: &mut ClonePageChunks, entry: ClonePageSnapshot) -> Result<(), ()> {
    if chunks
        .last()
        .is_none_or(|chunk| chunk.len() >= CLONE_CHUNK_PAGES)
    {
        let chunk = KVec::with_capacity(CLONE_CHUNK_PAGES).map_err(|_| ())?;
        chunks.push(chunk).map_err(|_| ())?;
    }
    chunks.last_mut().ok_or(())?.push(entry).map_err(|_| ())
}

/// Under the parent's per-process lock: snapshot its scalars and VMAs, and
/// COW-mark every user page of its private VMAs. `None` if the
/// parent slot has no address space, or if the snapshot cannot be held.
///
/// One hold for the whole walk and its shootdown: a parent whose other threads
/// could write between the COW mark and the child's mapping is not handing
/// over a snapshot.
#[inline(never)]
fn clone_cow_snapshot_parent(
    parent_slot: usize,
    parent_id: u32,
    holder: AccountId,
) -> Option<(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u32,
    Program,
    KVec<CloneVmaEntry>,
)> {
    let mut guard = PROCESS_VMS[parent_slot].lock();
    if guard.process_id != parent_id || guard.vm_space.is_none() {
        klog_info!("process_vm_clone_cow: Parent has no address space");
        return None;
    }

    let mut cow_backed = 0u32;
    let mut marked = 0u32;
    let vmas = snapshot_parent_vmas(&mut guard, holder, &mut cow_backed, &mut marked);
    // Before the lock goes: a CPU running a sibling thread still caches the
    // writable translations the walk narrowed, and once a fault elsewhere
    // copies a page, that sibling's writes land only in the frame the child
    // keeps.
    if marked > 0 {
        tlb::flush_all_for_process(slot_tlb_key(parent_slot));
    }
    // Given back however the fork ends: the marks stay, and a page of a
    // forked copy that is copy-on-write again is owed only by the write that
    // breaks it.
    guard.vma_map.refund_frames(cow_backed);
    let vmas = vmas?;

    Some((
        guard.code_start,
        guard.data_start,
        guard.heap_start,
        guard.heap_end,
        guard.heap_break,
        guard.stack_start,
        guard.stack_end,
        guard.flags,
        guard
            .process
            .as_deref()
            .map_or(Program::Other, Process::program),
        vmas,
    ))
}

/// The walk [`clone_cow_snapshot_parent`] makes, counting into `cow_backed`
/// the paid pages of the parent's own [`Commit::Forked`] regions it marks and
/// into `marked` every page it marks.
fn snapshot_parent_vmas(
    inner: &mut ProcessVm,
    holder: AccountId,
    cow_backed: &mut u32,
    marked: &mut u32,
) -> Option<KVec<CloneVmaEntry>> {
    let vmas_iter: KVec<(u64, u64, VmaRegion)> =
        KVec::from_iter_fallible(inner.vma_map.iter().map(|(s, e, r)| (s, e, r.clone()))).ok()?;

    let parent_vm_space_ref = inner.vm_space.as_mut()?;

    let mut vmas: KVec<CloneVmaEntry> = KVec::new();
    for (vma_start, vma_end, region) in vmas_iter.iter() {
        let vma_start = *vma_start;
        let vma_end = *vma_end;
        // SlopRing regions are not inherited: the SQ/CQ is SPSC, so a second
        // producer in the child is forbidden. Neither the snapshot here nor the
        // child-side walk touches one.
        if region.is_ring() {
            vmas.push((
                vma_start,
                vma_end,
                region.clone(),
                KVec::new(),
                ForkedBacking::NONE,
            ))
            .ok()?;
            continue;
        }
        let backing = ForkedBacking::take(region, vma_page_count(vma_start, vma_end), holder)?;
        let mut snapshot: ClonePageChunks = KVec::new();
        let is_shared = region.is_shared();
        let forked = region.commit == Commit::Forked;
        let walked = visit_mark_cow_4kb(
            parent_vm_space_ref,
            VirtAddr::new(vma_start),
            VirtAddr::new(vma_end),
            |vaddr, phys, prop| {
                if !is_shared && !prop.user {
                    return ControlFlow::Continue(false);
                }
                let Some(frame) = snapshot_frame(vaddr, phys) else {
                    return ControlFlow::Break(());
                };
                if push_clone_snapshot(&mut snapshot, (vaddr.as_u64(), frame, prop)).is_err() {
                    return ControlFlow::Break(());
                }
                // Read-only pages too: an `mprotect` that later widens the
                // range must not make a frame the child also maps writable
                // here.
                let mark = !is_shared && !is_cow(&prop);
                if mark {
                    *marked += 1;
                    if forked {
                        *cow_backed += 1;
                    }
                }
                ControlFlow::Continue(mark)
            },
        );
        match walked {
            Ok(true) => {}
            Ok(false) => return None,
            Err(err) => {
                klog_info!("process_vm_clone_cow: parent COW mark failed: {:?}", err);
                return None;
            }
        }
        vmas.push((vma_start, vma_end, region.clone(), snapshot, backing))
            .ok()?;
    }
    Some(vmas)
}

/// A reference on the frame the parent maps at `vaddr`, for the child to map.
fn snapshot_frame(vaddr: VirtAddr, phys: PhysAddr) -> Option<UFrame<AnonymousMeta>> {
    match UFrame::<AnonymousMeta>::alias_user_paddr(phys) {
        Ok(frame) => Some(frame),
        Err(err) => {
            klog_info!(
                "process_vm_clone_cow: parent page {:#x} has no live frame: {:?}",
                vaddr.as_u64(),
                err
            );
            None
        }
    }
}

/// Maps the parent's pages into the child verbatim: no COW marker, the child
/// shares the same memfd pages. `Err(())` on the first failure.
#[inline(never)]
fn clone_cow_walk_shared_vma(
    child_vm_space: &mut KArc<VmSpace>,
    start: u64,
    end: u64,
    snapshot: ClonePageChunks,
) -> Result<u32, ()> {
    let pages = snapshot
        .into_iter()
        .flatten()
        .map(|(addr, frame, prop)| (VirtAddr::new(addr), frame, prop));
    map_each_4kb_user(
        child_vm_space,
        VirtAddr::new(start),
        VirtAddr::new(end),
        pages,
    )
    .map(|n| n as u32)
    .map_err(|(err, _)| klog_info!("clone_cow shared: OSTD child map failed: {:?}", err))
}

/// Maps the captured parent pages into the child read-only and marked
/// copy-on-write; the parent side was marked during the snapshot phase.
/// `Err(())` on the first failure.
#[inline(never)]
fn clone_cow_walk_anon_vma(
    child_vm_space: &mut KArc<VmSpace>,
    start: u64,
    end: u64,
    snapshot: ClonePageChunks,
) -> Result<u32, ()> {
    let pages = snapshot
        .into_iter()
        .flatten()
        .filter(|(_, _, prop)| prop.user)
        .map(|(addr, frame, prop)| (VirtAddr::new(addr), frame, cow_marked(prop)));
    map_each_4kb_user(
        child_vm_space,
        VirtAddr::new(start),
        VirtAddr::new(end),
        pages,
    )
    .map(|n| n as u32)
    .map_err(|(err, _)| klog_info!("clone_cow anon: OSTD child map failed: {:?}", err))
}

/// Returns the child pid, or `INVALID_PROCESS_ID`.
pub fn process_vm_clone_cow(parent: ProcessId) -> u32 {
    process_vm_clone_cow_ref(parent).map_or(INVALID_PROCESS_ID, |p| p.process_id)
}

/// Registers a fresh process for the child. For callers with no process
/// object; a real fork goes through [`process_vm_clone_cow_for`] so the
/// child's accounting edge names its actual spawner.
pub fn process_vm_clone_cow_ref(parent: ProcessId) -> Option<ProcessVmRef> {
    let child = slopos_ostd::process::process_spawn_root().ok()?;
    let vm = process_vm_clone_cow_for(parent, child.clone());
    if vm.is_none() {
        if let Some(handle) = child.handle() {
            slopos_ostd::process::process_retire(handle);
        }
    }
    vm
}

/// Out of line and `#[cold]`: `format_args!` builds its argument array in the
/// caller's frame, which is measured against the 2 KiB stack gate.
#[cold]
#[inline(never)]
fn report_clone_page_ceiling(start: u64, end: u64) {
    klog_info!(
        "process_vm_clone_cow: child at its page ceiling mapping [{:#x},{:#x})",
        start,
        end
    );
}

/// Copy every inheritable VMA of `parent_vmas` into `child`, COW-marking the
/// anonymous ones. `Err` carries the count walked before the clone was
/// abandoned. Split out of `process_vm_clone_cow_for` for the 2 KiB stack gate.
#[inline(never)]
fn clone_cow_populate_child(
    child: &mut ProcessVm,
    parent_vmas: KVec<CloneVmaEntry>,
) -> Result<u32, u32> {
    let mut cow_pages = 0u32;
    for (vma_start, vma_end, parent_region, snapshot, backing) in parent_vmas {
        if parent_region.is_ring() {
            continue;
        }
        let is_shared_vma = parent_region.is_shared();

        // A forked copy owes no commit here: its pages are charged as the
        // child comes to hold them as its own.
        if child
            .vma_map
            .insert(vma_start, vma_end, parent_region.forked())
            .is_err()
        {
            report_clone_page_ceiling(vma_start, vma_end);
            return Err(cow_pages);
        }
        backing.hand_over();

        // The child slot lock held by the caller is the sole owner of the
        // `KArc`, so `as_mut` succeeds.
        let child_vm_space_for_vma = child
            .vm_space
            .as_mut()
            .expect("clone_cow: child vm_space populated above");

        let walked = if is_shared_vma {
            clone_cow_walk_shared_vma(child_vm_space_for_vma, vma_start, vma_end, snapshot)
        } else {
            clone_cow_walk_anon_vma(child_vm_space_for_vma, vma_start, vma_end, snapshot)
        };

        match walked {
            Ok(n) => cow_pages += n,
            Err(()) => return Err(cow_pages),
        }
    }
    Ok(cow_pages)
}

#[cfg(feature = "test-hooks")]
static CLONE_WINDOW_PARENT: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(INVALID_PROCESS_ID);
#[cfg(feature = "test-hooks")]
static CLONE_WINDOW_HOOK: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Runs the hook between a fork of `parent` and the child's first mapping:
/// the window a sibling thread of the parent runs in.
#[cfg(feature = "test-hooks")]
pub fn set_clone_window_hook(hook: Option<(u32, fn())>) {
    use core::sync::atomic::Ordering::Release;
    CLONE_WINDOW_PARENT.store(INVALID_PROCESS_ID, Release);
    CLONE_WINDOW_HOOK.store(
        hook.map_or(core::ptr::null_mut(), |(_, f)| {
            slopos_ostd::util::fn_ptr::encode(f)
        }),
        Release,
    );
    if let Some((parent, _)) = hook {
        CLONE_WINDOW_PARENT.store(parent, Release);
    }
}

/// Give `child` a copy-on-write copy of `parent`'s address space, and the
/// program that space attests as of the same snapshot.
pub fn process_vm_clone_cow_for(parent: ProcessId, child: KArc<Process>) -> Option<ProcessVmRef> {
    let parent_slot = match find_slot_for_pid(parent) {
        Some(s) => s,
        None => {
            klog_info!(
                "process_vm_clone_cow: Parent process {} not found",
                parent.id()
            );
            return None;
        }
    };

    let (
        parent_code_start,
        parent_data_start,
        parent_heap_start,
        parent_heap_end,
        parent_heap_break,
        parent_stack_start,
        parent_stack_end,
        parent_flags,
        parent_program,
        parent_vmas,
    ) = match clone_cow_snapshot_parent(parent_slot, parent.id(), child.account()) {
        Some(t) => t,
        None => return None,
    };
    child.set_program(parent_program);

    #[cfg(feature = "test-hooks")]
    if CLONE_WINDOW_PARENT.load(core::sync::atomic::Ordering::Acquire) == parent.id() {
        if let Some(hook) = slopos_ostd::util::fn_ptr::decode(
            CLONE_WINDOW_HOOK.load(core::sync::atomic::Ordering::Acquire),
        ) {
            hook();
        }
    }

    let Some(reservation) = VmReservation::claim(child) else {
        klog_info!("process_vm_clone_cow: could not claim the child's VM slot");
        return None;
    };
    let child_slot = reservation.slot;
    let child_id = reservation.process_id;
    let child_generation = reservation.generation;

    let child_mm_ctx_id = crate::mmu::alloc_mm_context_id();
    let child_vm_space = match VmSpace::new() {
        Ok(s) => s,
        Err(_) => {
            klog_info!(
                "process_vm_clone_cow: VmSpace::new failed for child PID {}",
                child_id
            );
            drop(reservation);
            return None;
        }
    };
    child_vm_space.set_mm_ctx_handle(child_mm_ctx_id.raw());
    let child_vm_space_arc = match KArc::try_new(child_vm_space) {
        Ok(a) => a,
        Err(_) => {
            klog_info!(
                "process_vm_clone_cow: KArc<VmSpace> heap alloc failed for child PID {}",
                child_id
            );
            drop(reservation);
            return None;
        }
    };

    // The parent cannot be destroyed while a fork is in progress — a
    // scheduler guarantee.
    let cow_pages: u32;
    let mut clone_failed = false;

    {
        let mut child = PROCESS_VMS[child_slot].lock();
        child.process = Some(reservation.process.clone());
        child.process_id = child_id;
        child.generation = child_generation;
        child.vm_space = Some(child_vm_space_arc);
        child.vma_map.clear();
        child.vma_map.bind_account(reservation.process.account());
        child.code_start = parent_code_start;
        child.data_start = parent_data_start;
        child.heap_start = parent_heap_start;
        child.heap_end = parent_heap_end;
        child.heap_break = parent_heap_break;
        child.stack_start = parent_stack_start;
        child.stack_end = parent_stack_end;
        child.flags = parent_flags;

        match clone_cow_populate_child(&mut child, parent_vmas) {
            Ok(n) => cow_pages = n,
            Err(n) => {
                cow_pages = n;
                clone_failed = true;
            }
        }
    }

    if clone_failed {
        klog_info!("process_vm_clone_cow: Clone failed, cleaning up");
        let partial = {
            // One acquisition: a slot still bound to `child_id` must never be
            // observable with its address space released. `reset` clears
            // `process`, which `teardown_inner_mappings` needs, so it is last.
            let mut child = PROCESS_VMS[child_slot].lock();
            let partial = child.vm_space.take();
            teardown_inner_mappings(&mut child, slot_tlb_key(child_slot));
            tlb::unregister_process_tlb(slot_tlb_key(child_slot));
            child.reset();
            partial
        };
        drop(partial);
        drop(reservation);
        return None;
    }

    klog_debug!(
        "process_vm_clone_cow: Cloned PID {} -> PID {} ({} COW pages)",
        parent.id(),
        child_id,
        cow_pages
    );

    tlb::register_process_tlb(slot_tlb_key(child_slot));

    Some(ProcessVmRef {
        process_id: child_id,
        handle: Handle::from_parts(child_slot as u32, child_generation),
    })
}
