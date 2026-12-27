use slopos_abi::addr::VirtAddr;
use slopos_abi::task::TaskFaultReason;
use slopos_ostd::handle::HandleError;
use slopos_ostd::mm::KArc;
use slopos_ostd::mm::frame::AnonymousMeta;
use slopos_ostd::mm::uframe::UFrame;
use slopos_ostd::mm::vm_space::VmSpace;
use slopos_ostd::sync::wait_queue::current_task_is_killed;
use slopos_ostd::sync::{LOCK_LEVEL_RESOURCE, WaitAbort, WaitQueue};
use slopos_ostd::{klog_info, klog_warn, lock_class};

use crate::error::MmError;
use crate::filemap_hook::{FilePageError, HowFaulted, Made, Room};
use crate::oom::{OomTrigger, OomVerdict};
use crate::paging_defs::PAGE_SIZE_4KB;
use crate::pressure::{self, waited_too_long};
use crate::process_vm::ProcessVm;
use crate::user_mappings::{is_cow, leaf_property_4kb};
use crate::{cow, demand, filemap_hook, oom, process_vm};
use slopos_ostd::handle::Handle;

/// What became of a user page fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultOutcome {
    /// Serviced; the faulting instruction can be retried.
    Resolved,
    /// Exclusive access was unavailable; nothing changed and the instruction re-faults.
    Retry,
    /// The task is being killed and stopped waiting for the file read; the
    /// instruction re-faults, if the task gets that far.
    Interrupted,
    /// A file-backed page that must be read from the device. The caller opens
    /// the blocking window and finishes through [`complete_file_fault`], by
    /// which point the deep plan phase has unwound off the trap frame.
    NeedsIo(demand::FileFaultPlan),
    /// The write found no page. The caller opens the blocking window and
    /// hands it to the OOM killer through [`out_of_memory_fault`].
    OutOfMemory(OomTrigger),
    /// Not serviceable; the task dies with this reason, which `waitpid` needs
    /// to tell an out-of-memory kill from a wild dereference.
    Fatal(TaskFaultReason),
}

/// The outcome a fault takes when servicing it found no page.
fn no_page(err: MmError) -> Option<FaultOutcome> {
    match err {
        MmError::CommitRefused => Some(FaultOutcome::OutOfMemory(OomTrigger::Commit)),
        MmError::NoMemory => Some(FaultOutcome::OutOfMemory(OomTrigger::Frames)),
        _ => None,
    }
}

/// Run the OOM killer for a write that found no page, then let the write
/// retry. **Blocks**, so the caller must have opened the window, as for
/// [`complete_file_fault`]. Fatal only when nothing is left to kill.
pub fn out_of_memory_fault(trigger: OomTrigger, fault_addr: u64) -> FaultOutcome {
    match oom::out_of_memory(trigger, fault_addr & !(PAGE_SIZE_4KB - 1)) {
        OomVerdict::Retry => FaultOutcome::Retry,
        OomVerdict::Unresolved => FaultOutcome::Fatal(TaskFaultReason::UserOom),
    }
}

pub(crate) const RETRY_WARN_MS: u64 = 50;

#[derive(Clone, Copy)]
pub(crate) struct RetryEpisode {
    task_id: u32,
    fault_addr: u64,
    since_ms: u64,
    warned: bool,
}

impl RetryEpisode {
    pub(crate) const IDLE: Self = Self {
        task_id: 0,
        fault_addr: 0,
        since_ms: 0,
        warned: false,
    };
}

slopos_ostd::cpu_local! {
    static RETRY_EPISODE: RetryEpisode = RetryEpisode::IDLE;
}

/// Keyed on the task, not the address: alternating addresses would reset the episode.
pub(crate) fn note_retry(
    ep: &mut RetryEpisode,
    task_id: u32,
    fault_addr: u64,
    now_ms: u64,
) -> bool {
    if ep.task_id != task_id {
        *ep = RetryEpisode {
            task_id,
            fault_addr,
            since_ms: now_ms,
            warned: false,
        };
        return false;
    }
    if ep.warned || now_ms.wrapping_sub(ep.since_ms) < RETRY_WARN_MS {
        return false;
    }
    ep.fault_addr = fault_addr;
    ep.warned = true;
    true
}

/// No escalation: any threshold here is user-reachable, and a stuck retry is a defect.
fn retry(task_id: u32, fault_addr: u64) -> FaultOutcome {
    let warn = {
        let mut episode = RETRY_EPISODE.get_mut();
        // The clock read is uncached MMIO taken with `IF` clear; skip it once warned.
        if episode.task_id == task_id && episode.warned {
            false
        } else {
            let now = slopos_kernel_services::clock::uptime_ms();
            note_retry(&mut episode, task_id, fault_addr, now)
        }
    };
    if warn {
        klog_warn!(
            "PF: task {} has been retrying at cr2=0x{:x} for {} ms — an address-space \
             reader is not draining",
            task_id,
            fault_addr,
            RETRY_WARN_MS
        );
    }
    FaultOutcome::Retry
}

enum Prefault {
    Spurious,
    Cow(Result<(), MmError>),
    /// A write to a COW-marked page of a region that does not permit it: the
    /// marker says the frame is shared, not that the process may store to it.
    Denied,
    /// Neither; the region walk decides.
    Unclaimed,
}

/// Whether the page tables already permit the access that faulted.
///
/// A sibling can resolve the page between the trap and this handler, and a
/// permission upgrade is published with a local invalidation only, so a peer
/// CPU's stale entry faults on an access its tables now allow. Both are the
/// architecture's spurious fault (SDM Vol. 3 §4.10.4.3), not a violation.
fn fault_is_spurious(error_code: u64, vm_space: &KArc<VmSpace>, fault_addr: u64) -> bool {
    let is_write = (error_code & 0x02) != 0;
    let is_ifetch = (error_code & 0x10) != 0;

    let Some(leaf) = leaf_property_4kb(vm_space, VirtAddr::new(fault_addr)) else {
        return false;
    };
    if !leaf.user {
        return false;
    }
    if is_write && !leaf.write {
        return false;
    }
    !(is_ifetch && !leaf.execute)
}

/// Try to service a user page fault in the address space named by
/// `process_vm_handle`, returning whether it was resolved.
///
/// Keyed by handle rather than by process id because ids recycle: a handle
/// names the address space the faulting task was built against and fails to
/// resolve once that slot is rebound, where a recycled id would service the
/// fault inside a stranger's page tables.
pub fn try_resolve_user_fault(
    fault_addr: u64,
    error_code: u64,
    process_vm_handle: u64,
    task_id: u32,
) -> FaultOutcome {
    let Some(handle) = process_vm::unpack_process_vm_handle(process_vm_handle) else {
        return FaultOutcome::Fatal(TaskFaultReason::UserPage);
    };

    // One hold of the per-process lock, not two: a sibling can resolve the page between.
    let prefault = process_vm::process_vm_with_fault_context_by_handle(
        handle,
        fault_addr,
        |vs, map, _bounds, region| {
            if cow::is_cow_fault(error_code, vs, fault_addr) {
                if !demand::can_satisfy_fault(error_code, &region) {
                    return Prefault::Denied;
                }
                return Prefault::Cow(cow::break_cow_in(vs, map, fault_addr, &region));
            }
            if fault_is_spurious(error_code, vs, fault_addr) {
                return Prefault::Spurious;
            }
            Prefault::Unclaimed
        },
    );

    match prefault {
        // Nothing to publish: only this CPU's cached translation is stale.
        Ok(Prefault::Spurious) => {
            crate::tlb::flush_page_local(VirtAddr::new(fault_addr & !(PAGE_SIZE_4KB - 1)));
            return FaultOutcome::Resolved;
        }
        Ok(Prefault::Cow(Ok(()))) => return FaultOutcome::Resolved,
        Ok(Prefault::Cow(Err(MmError::Retry))) => return retry(task_id, fault_addr),
        Ok(Prefault::Cow(Err(err))) => {
            if let Some(outcome) = no_page(err) {
                return outcome;
            }
            klog_info!(
                "PF: COW resolution FAILED for task {} at cr2=0x{:x}",
                task_id,
                fault_addr
            );
        }
        Ok(Prefault::Denied) => return FaultOutcome::Fatal(TaskFaultReason::UserPage),
        Ok(Prefault::Unclaimed) => {}
        Err(err) => {
            report_unresolvable_address_space(err, task_id, fault_addr);
            return FaultOutcome::Fatal(TaskFaultReason::UserPage);
        }
    }

    let demanded = process_vm::process_vm_with_fault_context_by_handle(
        handle,
        fault_addr,
        |vs, map, (vma_start, vma_end), region| {
            if !demand::is_demand_fault_in_region(error_code, &region) || !region.is_anonymous() {
                return None;
            }
            let placed = demand::handle_demand_fault(vs, map, fault_addr, error_code, &region);
            if placed.is_ok() {
                let page = fault_addr & !(PAGE_SIZE_4KB - 1);
                demand::fault_around_anon(vs, vma_start, vma_end, page, &region);
            }
            Some(placed)
        },
    );

    match demanded {
        Ok(Some(Ok(()))) => return FaultOutcome::Resolved,
        Ok(Some(Err(MmError::Retry))) => return retry(task_id, fault_addr),
        Ok(Some(Err(err))) => {
            return no_page(err).unwrap_or(FaultOutcome::Fatal(TaskFaultReason::UserPage));
        }
        Ok(None) => {}
        Err(err) => {
            report_unresolvable_address_space(err, task_id, fault_addr);
            return FaultOutcome::Fatal(TaskFaultReason::UserPage);
        }
    }

    plan_file_fault(handle, fault_addr, error_code, task_id)
}

/// Plan a file-backed fault under the per-process lock. Answers
/// [`FaultOutcome::NeedsIo`] rather than reading: this runs with interrupts off
/// on the trap's own stack, and the read must not.
fn plan_file_fault(
    handle: Handle<ProcessVm>,
    fault_addr: u64,
    error_code: u64,
    task_id: u32,
) -> FaultOutcome {
    let planned = process_vm::process_vm_with_vm_space_and_area_by_handle(
        handle,
        fault_addr,
        |vs, start, _end, region| {
            if !demand::is_demand_fault_in_region(error_code, region) {
                return None;
            }
            Some(demand::plan_file_fault(
                vs, start, fault_addr, error_code, region,
            ))
        },
    );

    match planned {
        Ok(Some(Ok(Some(plan)))) => FaultOutcome::NeedsIo(plan),
        // Someone else installed it while this fault was in flight.
        Ok(Some(Ok(None))) => FaultOutcome::Resolved,
        Ok(Some(Err(MmError::Retry))) => retry(task_id, fault_addr),
        Ok(Some(Err(_))) | Ok(None) => FaultOutcome::Fatal(TaskFaultReason::UserPage),
        Err(err) => {
            report_unresolvable_address_space(err, task_id, fault_addr);
            FaultOutcome::Fatal(TaskFaultReason::UserPage)
        }
    }
}

/// Read the planned page and install it. **Blocks**, so the caller must have
/// opened the window: interrupts on, interrupt-nesting left, the per-process
/// lock not held.
pub fn complete_file_fault(
    process_vm_handle: u64,
    plan: &demand::FileFaultPlan,
    fault_addr: u64,
    task_id: u32,
) -> FaultOutcome {
    let Some(handle) = process_vm::unpack_process_vm_handle(process_vm_handle) else {
        return FaultOutcome::Fatal(TaskFaultReason::UserPage);
    };

    let (cached, thrashing) = match read_file_page(plan, fault_addr, task_id) {
        Ok(page) => page,
        Err(outcome) => return outcome,
    };

    let mut around = [const { None }; demand::FAULT_AROUND_PAGES];
    let first = demand::fault_around_first(plan.page_index);
    filemap_hook::filemap_resident(plan.map, first, &mut around);

    let installed = process_vm::process_vm_with_fault_context_by_handle(
        handle,
        fault_addr,
        |vs, map, (start, end), region| {
            demand::install_file_page(vs, map, start, plan, cached, &region)?;
            // Or a trim before the access takes it for one nobody uses.
            let _ = crate::user_mappings::mark_used_4kb(vs, VirtAddr::new(plan.aligned_addr));
            demand::map_resident_around(vs, start, end, plan, first, &mut around, &region);
            Ok(())
        },
    );

    // Balances the reference the read took to hold the set across the install.
    filemap_hook::filemap_release(plan.map, 1);
    // Taken again and again, the page is here: what must change is who shares
    // the memory. With nobody to end, the task goes on, slowly.
    if thrashing {
        let _ = oom::out_of_memory(OomTrigger::Thrashing, plan.aligned_addr);
    }

    match installed {
        Ok(Ok(())) => FaultOutcome::Resolved,
        Ok(Err(MmError::Retry)) => retry(task_id, fault_addr),
        Ok(Err(err)) => no_page(err).unwrap_or(FaultOutcome::Fatal(TaskFaultReason::UserPage)),
        Err(err) => {
            report_unresolvable_address_space(err, task_id, fault_addr);
            FaultOutcome::Fatal(TaskFaultReason::UserPage)
        }
    }
}

/// How long one wait for room sleeps before the time lost is counted.
const ROOM_WAIT_MS: u64 = 250;

/// The planned page, held, and whether the machine does little but bring back
/// pages it had. While file pages fill their share the task waits for some to
/// go; one that waited its share takes the page over it, since a full share is
/// no shortage of frames.
fn read_file_page(
    plan: &demand::FileFaultPlan,
    fault_addr: u64,
    task_id: u32,
) -> Result<(UFrame<AnonymousMeta>, bool), FaultOutcome> {
    let now = slopos_kernel_services::clock::uptime_ms;
    let mut how = HowFaulted {
        read_around: plan.read_around,
        over_share: false,
    };
    let first = now();
    loop {
        let began = now();
        match filemap_hook::filemap_fault_page(plan.map, plan.page_index, how) {
            Ok(page) => {
                // A page the kernel can have by going over its share is no
                // reason to end anybody.
                let thrashing = page.went_round
                    && pressure::lost(task_id, began, now())
                    && !crate::page_alloc::has_spare_frames();
                return Ok((page.frame, thrashing));
            }
            Err(FilePageError::Interrupted) => return Err(FaultOutcome::Interrupted),
            Err(FilePageError::NoMemory) => {
                return Err(FaultOutcome::OutOfMemory(OomTrigger::Frames));
            }
            Err(FilePageError::Full) if !how.over_share => {
                let waited_its_share = pressure::refused(task_id, plan.aligned_addr, began)
                    || waited_too_long(first, began);
                let made = filemap_hook::filemap_make_room(Room::FilePages, ROOM_WAIT_MS);
                let thrashing = pressure::lost(task_id, began, now());
                match made {
                    Made::Killed => return Err(FaultOutcome::Interrupted),
                    Made::Nothing => how.over_share = true,
                    Made::Room | Made::Waiting => how.over_share = waited_its_share || thrashing,
                }
            }
            Err(refused) => {
                let errno = match refused {
                    FilePageError::Refused(errno) => errno,
                    _ => slopos_abi::Errno::ENOMEM,
                };
                klog_info!(
                    "PF: file page {} for task {} at cr2=0x{:x} refused: errno {}",
                    plan.page_index,
                    task_id,
                    fault_addr,
                    errno.raw()
                );
                return Err(FaultOutcome::Fatal(TaskFaultReason::UserPage));
            }
        }
    }
}

/// Whether a populate may block: to read a file-backed page in, to wait for
/// the OOM killer, or to nap while a peer holds the address space.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileIo {
    /// Leave a file-backed page absent, fail a write that found no page, and
    /// spin rather than nap.
    Refuse,
    /// Block as the user fault would: the caller holds no spinning lock and no
    /// lock the filesystem read takes.
    Read,
}

enum PopulateStep {
    Resolved,
    /// A peer holds the address space; the step may succeed once it lets go.
    Retry,
    GiveUp,
}

fn resolve_for_populate(
    page: u64,
    error_code: u64,
    process_vm_handle: u64,
    task_id: u32,
    io: FileIo,
) -> PopulateStep {
    let outcome = match try_resolve_user_fault(page, error_code, process_vm_handle, task_id) {
        FaultOutcome::NeedsIo(plan) if io == FileIo::Read => {
            complete_file_fault(process_vm_handle, &plan, page, task_id)
        }
        outcome => outcome,
    };
    match outcome {
        FaultOutcome::Resolved => PopulateStep::Resolved,
        FaultOutcome::Retry => PopulateStep::Retry,
        // The killer has already waited for memory, so the page is looked at
        // again at once, unless the wait ended in this task's own kill.
        FaultOutcome::OutOfMemory(trigger) if io == FileIo::Read => {
            match out_of_memory_fault(trigger, page) {
                FaultOutcome::Retry if !current_task_is_killed() => PopulateStep::Resolved,
                _ => PopulateStep::GiveUp,
            }
        }
        FaultOutcome::NeedsIo(_)
        | FaultOutcome::OutOfMemory(_)
        | FaultOutcome::Interrupted
        | FaultOutcome::Fatal(_) => PopulateStep::GiveUp,
    }
}

static POPULATE_NAP: WaitQueue = WaitQueue::new(lock_class!("POPULATE_NAP", LOCK_LEVEL_RESOURCE));

/// What one populate that may block naps in total.
const POPULATE_WAIT_MS: u64 = 5000;

/// Budget for one populate's retries. Sibling threads' copies take and drop
/// the address space back to back, and a spin can fall entirely inside one
/// that a descheduled vCPU stretches; a caller that may block naps instead.
struct RetryBudget {
    io: FileIo,
    spins: u32,
    napped_ms: u64,
}

impl RetryBudget {
    fn new(io: FileIo) -> Self {
        Self {
            io,
            spins: 0,
            napped_ms: 0,
        }
    }

    fn next_page(&mut self) {
        self.spins = 0;
    }

    fn step(&mut self, step: PopulateStep) -> bool {
        match step {
            PopulateStep::GiveUp => false,
            PopulateStep::Retry if self.io == FileIo::Read => {
                if self.napped_ms >= POPULATE_WAIT_MS {
                    return false;
                }
                let before = slopos_kernel_services::clock::uptime_ms();
                match POPULATE_NAP.wait_event_timeout(|| false, 1) {
                    Err(WaitAbort::Timeout) => {
                        let napped =
                            slopos_kernel_services::clock::uptime_ms().saturating_sub(before);
                        self.napped_ms += napped.max(1);
                        true
                    }
                    Err(WaitAbort::NoRuntime) => self.spin(),
                    _ => false,
                }
            }
            PopulateStep::Resolved | PopulateStep::Retry => self.spin(),
        }
    }

    fn spin(&mut self) -> bool {
        self.spins += 1;
        self.spins < POPULATE_SPINS
    }
}

/// x86-64 `#PF` error-code shapes a user write takes: against an absent page
/// (the demand-paging shape) and against a present one (the COW shape).
const USER_WRITE_ABSENT: u64 = 0x06;
/// The same shape for a user *read* against an absent page.
const USER_READ_ABSENT: u64 = 0x04;
const USER_WRITE_PRESENT: u64 = 0x07;

/// Attempts per page for a caller that cannot block. Exhausting it hands
/// userland a spurious `EFAULT`, so it is generous, but finite.
const POPULATE_SPINS: u32 = 4096;

#[derive(Clone, Copy)]
enum PageWriteState {
    Writable,
    /// Present but refused to a user write — the COW shape, or a read-only map.
    Present,
    Absent,
}

fn page_write_state(handle: Handle<ProcessVm>, page: u64) -> Option<PageWriteState> {
    let va = slopos_abi::addr::VirtAddr::new(page);
    process_vm::process_vm_with_vm_space_by_handle(handle, |vs| match leaf_property_4kb(vs, va) {
        Some(leaf) if leaf.user && leaf.write && !is_cow(&leaf) => PageWriteState::Writable,
        Some(_) => PageWriteState::Present,
        None => PageWriteState::Absent,
    })
    .ok()
}

/// Make every page of `[addr, addr + len)` present and user-writable in the
/// address space `process_vm_handle` names.
///
/// The user-copy primitives take no page faults — they validate the leaf and
/// refuse — so a kernel→user write against an absent or still-COW page has to
/// fault the range in itself. Two callers: signal-frame delivery, which picks
/// an address below the interrupted RSP where a forked child's stack is still
/// COW, and [`crate::user_copy`], which comes here after a copy has already
/// refused.
///
/// A page that must be read from its file is read only under [`FileIo::Read`].
pub fn populate_user_range_for_write(
    process_vm_handle: u64,
    addr: u64,
    len: u64,
    task_id: u32,
    io: FileIo,
) -> bool {
    let Some(handle) = process_vm::unpack_process_vm_handle(process_vm_handle) else {
        return false;
    };
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let page_size = crate::paging_defs::PAGE_SIZE_4KB;
    let mut page = addr & !(page_size - 1);
    let mut budget = RetryBudget::new(io);
    while page < end {
        budget.next_page();
        loop {
            let error_code = match page_write_state(handle, page) {
                Some(PageWriteState::Writable) => break,
                Some(PageWriteState::Present) => USER_WRITE_PRESENT,
                Some(PageWriteState::Absent) => USER_WRITE_ABSENT,
                None => return false,
            };
            let step = resolve_for_populate(page, error_code, process_vm_handle, task_id, io);
            if !budget.step(step) {
                return false;
            }
        }
        page += page_size;
    }
    true
}

/// Make every page of `[addr, addr + len)` present, as a user *read* would.
///
/// The write twin above breaks COW because a write must; a read must not, or
/// a reader would be handed a private copy nobody wrote to.
pub fn populate_user_range_for_read(
    process_vm_handle: u64,
    addr: u64,
    len: u64,
    task_id: u32,
    io: FileIo,
) -> bool {
    let Some(handle) = process_vm::unpack_process_vm_handle(process_vm_handle) else {
        return false;
    };
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let page_size = crate::paging_defs::PAGE_SIZE_4KB;
    let mut page = addr & !(page_size - 1);
    let mut budget = RetryBudget::new(io);
    while page < end {
        budget.next_page();
        loop {
            match page_write_state(handle, page) {
                Some(PageWriteState::Writable | PageWriteState::Present) => break,
                Some(PageWriteState::Absent) => {}
                None => return false,
            }
            let step = resolve_for_populate(page, USER_READ_ABSENT, process_vm_handle, task_id, io);
            if !budget.step(step) {
                return false;
            }
        }
        page += page_size;
    }
    true
}

/// `HandleError::NoEntry` is the ordinary race a dying task loses; only
/// `Stale` is worth naming — a fault arriving for a task whose slot now
/// belongs to another process.
fn report_unresolvable_address_space(err: HandleError, task_id: u32, fault_addr: u64) {
    if err == HandleError::Stale {
        klog_info!(
            "PF: task {} faulted at cr2=0x{:x} against an address space that has \
             been rebound to another process",
            task_id,
            fault_addr
        );
    }
}
