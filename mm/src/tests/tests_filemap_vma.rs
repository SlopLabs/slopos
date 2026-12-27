//! A file-backed VMA's accounting.
//!
//! The pages belong to the filesystem's page set, so every teardown path must
//! tell the set how many page references it dropped and must not free a page
//! the set still owns. Neither is visible from a mapping's return value, so
//! these assert against the registry's own counters and the `MetaSlot`
//! refcount. The mapping is lazy, so the PTE only exists once a fault has run.

use core::sync::atomic::{AtomicU32, Ordering};

use slopos_abi::syscall::{MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE};
use slopos_ostd::mm::frame::{claim_owned_anon_page, reference_count_at, release_owned_anon_page};
use slopos_ostd::mm::page_table::fail_next_intermediate_allocs;
use slopos_ostd::mm::uframe::UFrame;
use slopos_testing::TestResult;
use slopos_testing::{assert_test, fail, pass};

use crate::error::MmError;
use crate::filemap_hook::{
    FaultedPage, FileMapOps, FilePageError, HowFaulted, Made, Room, filemap_swap_ops,
};
use crate::page_alloc::alloc_kernel_page;
use crate::process_vm::{process_vm_get_region, process_vm_mmap_file, process_vm_munmap};
use crate::tests::test_fixtures::ProcessVmGuard;
use crate::vma_region::FileMapRef;
use slopos_abi::addr::{PhysAddr, VirtAddr};

use crate::user_mappings::is_cow;
use slopos_ostd::mm::page_property::PageProperty;

const PAGES: u32 = 2;
const LENGTH: u64 = PAGES as u64 * 4096;

/// Stands in for the filesystem's page set: it counts what `mm` tells it.
struct CountingOps;

static RETAINED: AtomicU32 = AtomicU32::new(0);
static RELEASED: AtomicU32 = AtomicU32::new(0);
/// Retains that said the mapping can store into the pages.
static RETAINED_WRITABLE: AtomicU32 = AtomicU32::new(0);
static DRAINED: AtomicU32 = AtomicU32::new(0);
static FAULTED: AtomicU32 = AtomicU32::new(0);
/// The frames `fault_page` hands back, one per file page.
static FAULT_PAGES: [core::sync::atomic::AtomicU64; PAGES as usize] =
    [const { core::sync::atomic::AtomicU64::new(0) }; PAGES as usize];

static COUNTING_OPS: CountingOps = CountingOps;

impl FileMapOps for CountingOps {
    fn retain(
        &self,
        _map: FileMapRef,
        pages: u32,
        writable: bool,
        _holder: slopos_ostd::process::AccountId,
    ) -> bool {
        RETAINED.fetch_add(pages, Ordering::Relaxed);
        if writable {
            RETAINED_WRITABLE.fetch_add(pages, Ordering::Relaxed);
        }
        true
    }

    fn release(&self, _map: FileMapRef, pages: u32) {
        RELEASED.fetch_add(pages, Ordering::Relaxed);
    }

    fn drain(&self) {
        DRAINED.fetch_add(1, Ordering::Relaxed);
    }

    fn fault_page(
        &self,
        _map: FileMapRef,
        page_index: u64,
        _: HowFaulted,
    ) -> Result<FaultedPage, FilePageError> {
        FAULTED.fetch_add(1, Ordering::Relaxed);
        let frame =
            held_page(page_index).ok_or(FilePageError::Refused(slopos_abi::Errno::EINVAL))?;
        Ok(FaultedPage {
            frame,
            went_round: false,
        })
    }

    fn make_room(&self, _: Room, _: u64) -> Made {
        Made::Nothing
    }

    fn resident(&self, _map: FileMapRef, first_page: u64, out: &mut [Option<UFrame>]) {
        for (page, slot) in (first_page..).zip(out.iter_mut()) {
            *slot = held_page(page);
        }
    }
}

fn held_page(page: u64) -> Option<UFrame> {
    let pa = FAULT_PAGES.get(page as usize)?.load(Ordering::Relaxed);
    UFrame::alias_user_paddr(PhysAddr::new(pa)).ok()
}

/// Installs the counting registry and puts the real one back on drop, so a
/// failing assertion cannot leave the kernel's own page sets unreachable.
struct OpsSwap {
    previous: Option<&'static dyn FileMapOps>,
}

impl OpsSwap {
    fn install(pages: (PhysAddr, PhysAddr)) -> Self {
        RETAINED.store(0, Ordering::Relaxed);
        RELEASED.store(0, Ordering::Relaxed);
        RETAINED_WRITABLE.store(0, Ordering::Relaxed);
        DRAINED.store(0, Ordering::Relaxed);
        FAULTED.store(0, Ordering::Relaxed);
        FAULT_PAGES[0].store(pages.0.as_u64(), Ordering::Relaxed);
        FAULT_PAGES[1].store(pages.1.as_u64(), Ordering::Relaxed);
        Self {
            previous: filemap_swap_ops(Some(&COUNTING_OPS)),
        }
    }
}

impl Drop for OpsSwap {
    fn drop(&mut self) {
        filemap_swap_ops(self.previous);
    }
}

/// Two owned frames, claimed the way the page set claims its own.
fn claim_pages() -> Option<(PhysAddr, PhysAddr)> {
    let first = alloc_kernel_page();
    let second = alloc_kernel_page();
    if first.is_null() || second.is_null() {
        return None;
    }
    if !claim_owned_anon_page(first) || !claim_owned_anon_page(second) {
        return None;
    }
    Some((first, second))
}

fn drop_pages(pages: (PhysAddr, PhysAddr)) {
    release_owned_anon_page(pages.0);
    release_owned_anon_page(pages.1);
}

const MAP: FileMapRef = FileMapRef {
    slot: 3,
    generation: 9,
};

/// A lazy file mapping installs no PTE until a fault, then aliases the set's
/// page; `munmap` drops its references and leaves the pages with the set.
pub fn test_file_vma_faults_in_and_unmap_releases_without_freeing() -> TestResult {
    let Some(pages) = claim_pages() else {
        return fail!("claim the backing pages");
    };
    let _swap = OpsSwap::install(pages);
    let Some(vm) = ProcessVmGuard::new() else {
        drop_pages(pages);
        return fail!("create VM");
    };

    let va = process_vm_mmap_file(
        vm.process,
        0,
        LENGTH,
        PROT_READ | PROT_WRITE,
        MAP_SHARED,
        MAP,
        0,
        false,
    );
    if va == 0 {
        drop_pages(pages);
        return fail!("the shared file mapping was refused");
    }

    let retained = RETAINED.load(Ordering::Relaxed);
    let before_fault = vm.virt_to_phys(va);
    let region = process_vm_get_region(vm.process, va);

    let faulted = vm.handle_file_fault(va, 0);
    let mapped = vm.virt_to_phys(va);
    let refs_mapped = reference_count_at(pages.0);

    let rc = process_vm_munmap(vm.process, va, LENGTH);
    let released = RELEASED.load(Ordering::Relaxed);
    let refs_unmapped = reference_count_at(pages.0);
    let still_mapped = vm.virt_to_phys(va);
    drop_pages(pages);

    assert_test!(
        retained == PAGES,
        "the mapping retained {} page refs, expected {}",
        retained,
        PAGES
    );
    assert_test!(
        before_fault.is_null(),
        "a lazy file mapping installed a PTE at map time ({:#x})",
        before_fault.as_u64()
    );
    assert_test!(
        region.is_some_and(|r| r.filemap_ref() == Some(MAP)),
        "the VMA does not name the page set it was mapped from"
    );
    assert_test!(faulted.is_ok(), "the file fault failed: {:?}", faulted);
    assert_test!(
        mapped.as_u64() == pages.0.as_u64(),
        "the faulted page maps {:#x}, expected {:#x}",
        mapped.as_u64(),
        pages.0.as_u64()
    );
    assert_test!(
        refs_mapped == 2,
        "a mapped page should hold the set's ref and the PTE's, holds {}",
        refs_mapped
    );
    assert_test!(rc.is_ok(), "munmap of the file mapping failed: {:?}", rc);
    assert_test!(
        released == PAGES + 1,
        "munmap released {} page refs, expected {}",
        released,
        PAGES + 1
    );
    assert_test!(
        refs_unmapped == 1,
        "munmap left {} refs; the page set must keep holding the page",
        refs_unmapped
    );
    assert_test!(
        still_mapped.is_null(),
        "the range is still mapped after munmap"
    );
    pass!()
}

/// Address-space teardown is the path a process exit takes, and it runs under
/// a preempt guard: it must still tell the page set, and still not free.
pub fn test_file_vma_teardown_releases() -> TestResult {
    let Some(pages) = claim_pages() else {
        return fail!("claim the backing pages");
    };
    let _swap = OpsSwap::install(pages);
    let Some(vm) = ProcessVmGuard::new() else {
        drop_pages(pages);
        return fail!("create VM");
    };

    let va = process_vm_mmap_file(
        vm.process,
        0,
        LENGTH,
        PROT_READ | PROT_WRITE,
        MAP_SHARED,
        MAP,
        0,
        false,
    );
    if va == 0 {
        drop_pages(pages);
        return fail!("the shared file mapping was refused");
    }
    let _ = vm.handle_file_fault(va, 0);

    drop(vm);

    let released = RELEASED.load(Ordering::Relaxed);
    let refs_after = reference_count_at(pages.0);
    drop_pages(pages);

    assert_test!(
        released == PAGES + 1,
        "teardown released {} page refs, expected {}",
        released,
        PAGES + 1
    );
    assert_test!(
        refs_after == 1,
        "teardown left {} refs on a page the set still owns, expected 1",
        refs_after
    );
    pass!()
}

/// A read-only shared file mapping must not arm the writeback, and an ordinary
/// `munmap` must complete what the release queued rather than leave it to a
/// flusher that may not exist.
pub fn test_file_vma_readonly_is_not_armed_and_munmap_drains() -> TestResult {
    let Some(pages) = claim_pages() else {
        return fail!("claim the backing pages");
    };
    let _swap = OpsSwap::install(pages);
    let Some(vm) = ProcessVmGuard::new() else {
        drop_pages(pages);
        return fail!("create VM");
    };

    let va = process_vm_mmap_file(vm.process, 0, LENGTH, PROT_READ, MAP_SHARED, MAP, 0, false);
    if va == 0 {
        drop_pages(pages);
        return fail!("the read-only file mapping was refused");
    }
    let armed = RETAINED_WRITABLE.load(Ordering::Relaxed);
    let retained = RETAINED.load(Ordering::Relaxed);

    let rc = process_vm_munmap(vm.process, va, LENGTH);
    let drained = DRAINED.load(Ordering::Relaxed);
    drop_pages(pages);

    assert_test!(
        rc.is_ok(),
        "munmap of the read-only file mapping failed: {:?}",
        rc
    );
    assert_test!(
        retained == PAGES,
        "the mapping retained {} page refs, expected {}",
        retained,
        PAGES
    );
    assert_test!(
        armed == 0,
        "a PROT_READ mapping armed the writeback for {} page(s)",
        armed
    );
    assert_test!(
        drained >= 1,
        "munmap left the queued writeback for someone else ({} drains)",
        drained
    );
    pass!()
}

fn packed_handle(vm: &ProcessVmGuard) -> Option<u64> {
    let handle = crate::process_vm::process_vm_handle(vm.process)?;
    Some(crate::process_vm::pack_process_vm_handle(handle))
}

fn leaf_property(vm: &ProcessVmGuard, va: u64) -> Option<PageProperty> {
    crate::process_vm::process_vm_with_vm_space(vm.process, |vs| {
        crate::user_mappings::leaf_property_4kb(vs, VirtAddr::new(va))
    })
    .flatten()
}

/// Ageing sees whether a set's page was used, and can take it from a process
/// that only reads it; the next fault maps it again. A page the process made
/// its own by a store is never offered.
pub fn test_ageing_takes_only_what_the_file_can_give_back() -> TestResult {
    use crate::user_mappings::{age_set_pages_4kb, mark_used_4kb};
    use slopos_ostd::mm::vm_space::LeafAge;

    let Some(pages) = claim_pages() else {
        return fail!("claim the backing pages");
    };
    let _swap = OpsSwap::install(pages);
    let Some(vm) = ProcessVmGuard::new() else {
        drop_pages(pages);
        return fail!("create VM");
    };
    let va = process_vm_mmap_file(
        vm.process,
        0,
        LENGTH,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE,
        MAP,
        0,
        true,
    );
    let second = va + 4096;
    let faulted = (
        vm.handle_file_fault(va, 0x04).is_ok(),
        vm.handle_file_fault(second, 0x04).is_ok(),
    );
    let broken = packed_handle(&vm)
        .map(|packed| crate::page_fault::try_resolve_user_fault(second, 0x07, packed, 1));

    let age = |answer: LeafAge| {
        let mut offered = (0u32, false);
        let mut took = None;
        let outcome = crate::process_vm::process_vm_with_vm_space(vm.process, |vs| {
            age_set_pages_4kb(
                vs,
                VirtAddr::new(va),
                VirtAddr::new(va + LENGTH),
                |at, _, used| {
                    offered = (offered.0 + 1, used && at.as_u64() == va);
                    answer
                },
                |at, _, frame| took = Some((at.as_u64(), frame.paddr())),
            )
        });
        (outcome == Some(Ok(())), offered, took)
    };
    let _ = crate::process_vm::process_vm_with_vm_space(vm.process, |vs| {
        mark_used_4kb(vs, VirtAddr::new(va))
    });
    let used = age(LeafAge::Rest);
    let rested = age(LeafAge::Keep);
    let taken = age(LeafAge::Take);
    crate::tlb::flush_all();
    let gone = vm.virt_to_phys(va).is_null();
    let refs = reference_count_at(pages.0);
    let again = vm.handle_file_fault(va, 0x04).is_ok() && vm.virt_to_phys(va) == pages.0;
    let _ = process_vm_munmap(vm.process, va, LENGTH);
    drop_pages(pages);

    assert_test!(faulted == (true, true), "the read faults failed");
    assert_test!(
        broken == Some(crate::page_fault::FaultOutcome::Resolved),
        "the store was not resolved: {:?}",
        broken
    );
    assert_test!(used == (true, (1, true), None), "first look: {:?}", used);
    assert_test!(
        rested == (true, (1, false), None),
        "second look: {:?}",
        rested
    );
    assert_test!(
        taken == (true, (1, false), Some((va, pages.0))),
        "the unused page was not taken: {:?}",
        taken
    );
    assert_test!(gone && refs == 1, "left mapped, or {} refs", refs);
    assert_test!(again, "the page did not come back");
    pass!()
}

slopos_testing::stest!(
    name = test_ageing_takes_only_what_the_file_can_give_back,
    suite = filemap_vma
);

/// A file fault whose page tables find no frame is out of memory, and leaves
/// no reference on the page it could not map.
pub fn test_file_fault_without_a_table_frame_is_a_shortage() -> TestResult {
    let Some(pages) = claim_pages() else {
        return fail!("claim the backing pages");
    };
    let _swap = OpsSwap::install(pages);
    let Some(vm) = ProcessVmGuard::new() else {
        drop_pages(pages);
        return fail!("create VM");
    };
    let va = process_vm_mmap_file(vm.process, 0, LENGTH, PROT_READ, MAP_SHARED, MAP, 0, false);
    if va == 0 {
        drop_pages(pages);
        return fail!("the file mapping was refused");
    }

    fail_next_intermediate_allocs(1);
    let starved = vm.handle_file_fault(va, 0x04);
    fail_next_intermediate_allocs(0);
    let refs = reference_count_at(pages.0);
    let served = vm.handle_file_fault(va, 0x04);
    let _ = process_vm_munmap(vm.process, va, LENGTH);
    drop_pages(pages);

    assert_test!(
        starved == Err(MmError::NoMemory),
        "tables without a frame answered {:?}",
        starved
    );
    assert_test!(refs == 1, "the unmapped page holds {} refs", refs);
    assert_test!(served.is_ok(), "the next fault failed: {:?}", served);
    pass!()
}

/// A `MAP_PRIVATE` read maps the set's page copy-on-write, and the first store
/// — to that page or to one never read — lands in a page of the mapping's own,
/// so a store cannot reach the file.
pub fn test_private_file_vma_reads_share_and_stores_copy() -> TestResult {
    let Some(pages) = claim_pages() else {
        return fail!("claim the backing pages");
    };
    let _swap = OpsSwap::install(pages);
    let Some(vm) = ProcessVmGuard::new() else {
        drop_pages(pages);
        return fail!("create VM");
    };

    let va = process_vm_mmap_file(
        vm.process,
        0,
        LENGTH,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE,
        MAP,
        0,
        true,
    );
    if va == 0 {
        drop_pages(pages);
        return fail!("the private file mapping was refused");
    }
    let Some(packed) = packed_handle(&vm) else {
        drop_pages(pages);
        return fail!("no VM handle");
    };

    // 0x04: a user read of an absent page.
    let read = vm.handle_file_fault(va, 0x04);
    let read_mapped = vm.virt_to_phys(va);
    let read_flags = leaf_property(&vm, va);
    let read_refs = reference_count_at(pages.0);

    // 0x07: the store that follows, against the present read-only page.
    let stored = crate::page_fault::try_resolve_user_fault(va, 0x07, packed, 1);
    let stored_mapped = vm.virt_to_phys(va);
    let stored_refs = reference_count_at(pages.0);

    // 0x06: a store to a page nothing has read.
    let second = va + 4096;
    let written = vm.handle_file_fault(second, 0x06);
    let written_mapped = vm.virt_to_phys(second);
    let written_refs = reference_count_at(pages.1);

    let armed = RETAINED_WRITABLE.load(Ordering::Relaxed);
    let rc = process_vm_munmap(vm.process, va, LENGTH);
    drop_pages(pages);

    assert_test!(read.is_ok(), "the private read fault failed: {:?}", read);
    assert_test!(
        read_mapped.as_u64() == pages.0.as_u64(),
        "a private read mapped {:#x}, not the set's frame {:#x}",
        read_mapped.as_u64(),
        pages.0.as_u64()
    );
    assert_test!(
        read_flags.is_some_and(|f| !f.write && is_cow(&f)),
        "the set's frame is mapped {:?} into a private mapping",
        read_flags
    );
    assert_test!(
        read_refs == 2,
        "a shared read holds {} refs, expected 2",
        read_refs
    );
    assert_test!(
        stored == crate::page_fault::FaultOutcome::Resolved,
        "the store to the shared page was not resolved: {:?}",
        stored
    );
    assert_test!(
        !stored_mapped.is_null() && stored_mapped.as_u64() != pages.0.as_u64(),
        "the store landed in the set's frame {:#x}",
        stored_mapped.as_u64()
    );
    assert_test!(
        stored_refs == 1,
        "the set's page holds {} refs after the copy, expected 1",
        stored_refs
    );
    assert_test!(
        written.is_ok(),
        "the private write fault failed: {:?}",
        written
    );
    assert_test!(
        !written_mapped.is_null() && written_mapped.as_u64() != pages.1.as_u64(),
        "a private store mapped the set's frame {:#x}",
        written_mapped.as_u64()
    );
    assert_test!(
        written_refs == 1,
        "the set's second page holds {} refs after a private store, expected 1",
        written_refs
    );
    assert_test!(
        armed == 0,
        "a private mapping armed the writeback for {} page(s)",
        armed
    );
    assert_test!(
        rc.is_ok(),
        "munmap of the private file mapping failed: {:?}",
        rc
    );
    pass!()
}

/// A file fault also maps the neighbouring pages the set already holds, and
/// holds nothing of the set's once it returns.
pub fn test_file_fault_maps_the_resident_pages_around_it() -> TestResult {
    let Some(pages) = claim_pages() else {
        return fail!("claim the backing pages");
    };
    let _swap = OpsSwap::install(pages);
    let Some(vm) = ProcessVmGuard::new() else {
        drop_pages(pages);
        return fail!("create VM");
    };

    let va = process_vm_mmap_file(vm.process, 0, LENGTH, PROT_READ, MAP_PRIVATE, MAP, 0, true);
    if va == 0 {
        drop_pages(pages);
        return fail!("the file mapping was refused");
    }
    let Some(packed) = packed_handle(&vm) else {
        drop_pages(pages);
        return fail!("no VM handle");
    };

    let planned = crate::page_fault::try_resolve_user_fault(va, 0x04, packed, 1);
    let outcome = match planned {
        crate::page_fault::FaultOutcome::NeedsIo(plan) => {
            crate::page_fault::complete_file_fault(packed, &plan, va, 1)
        }
        other => other,
    };
    let neighbour = vm.virt_to_phys(va + 4096);
    let neighbour_flags = leaf_property(&vm, va + 4096);
    let neighbour_refs = reference_count_at(pages.1);
    let released = RELEASED.load(Ordering::Relaxed);
    let faulted = FAULTED.load(Ordering::Relaxed);
    let rc = process_vm_munmap(vm.process, va, LENGTH);
    drop_pages(pages);

    assert_test!(
        outcome == crate::page_fault::FaultOutcome::Resolved,
        "the file fault was not resolved: {:?}",
        outcome
    );
    assert_test!(faulted == 1, "{} pages were read for one fault", faulted);
    assert_test!(
        neighbour.as_u64() == pages.1.as_u64(),
        "the resident neighbour maps {:#x}, expected {:#x}",
        neighbour.as_u64(),
        pages.1.as_u64()
    );
    assert_test!(
        neighbour_flags.is_some_and(|f| !f.write && !f.execute),
        "the neighbour of a read-only mapping is mapped {:?}",
        neighbour_flags
    );
    assert_test!(
        neighbour_refs == 2,
        "the neighbour holds {} refs, expected the set's and the PTE's",
        neighbour_refs
    );
    assert_test!(
        released == 1,
        "the fault released {} set references, expected the read's 1",
        released
    );
    assert_test!(rc.is_ok(), "munmap of the file mapping failed: {:?}", rc);
    pass!()
}

slopos_testing::stest!(
    name = test_file_vma_faults_in_and_unmap_releases_without_freeing,
    suite = filemap_vma
);
slopos_testing::stest!(name = test_file_vma_teardown_releases, suite = filemap_vma);
slopos_testing::stest!(
    name = test_file_fault_without_a_table_frame_is_a_shortage,
    suite = filemap_vma
);
slopos_testing::stest!(
    name = test_file_vma_readonly_is_not_armed_and_munmap_drains,
    suite = filemap_vma
);
slopos_testing::stest!(
    name = test_private_file_vma_reads_share_and_stores_copy,
    suite = filemap_vma
);
slopos_testing::stest!(
    name = test_file_fault_maps_the_resident_pages_around_it,
    suite = filemap_vma
);

static RACED: [core::sync::atomic::AtomicU64; 2] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 2];
static HELD_AFTER_UNMAP: AtomicU32 = AtomicU32::new(0);

fn unmap_the_raced_file() {
    let pid = RACED[0].load(Ordering::Relaxed) as u32;
    if let Some(process) = slopos_ostd::process::ProcessId::resolve(pid) {
        let _ = process_vm_munmap(process, RACED[1].load(Ordering::Relaxed), LENGTH);
    }
    HELD_AFTER_UNMAP.store(
        RETAINED.load(Ordering::Relaxed) - RELEASED.load(Ordering::Relaxed),
        Ordering::Relaxed,
    );
}

/// A sibling thread unmapping the file between a fork's snapshot and the
/// child's mapping does not let go of the set the child is about to map.
pub fn test_fork_holds_the_file_across_a_sibling_unmap() -> TestResult {
    let Some(pages) = claim_pages() else {
        return fail!("claim the backing pages");
    };
    let _swap = OpsSwap::install(pages);
    let Some(parent) = ProcessVmGuard::new() else {
        drop_pages(pages);
        return fail!("create VM");
    };
    let va = process_vm_mmap_file(
        parent.process,
        0,
        LENGTH,
        PROT_READ,
        MAP_SHARED,
        MAP,
        0,
        false,
    );
    RACED[0].store(u64::from(parent.pid()), Ordering::Relaxed);
    RACED[1].store(va, Ordering::Relaxed);
    crate::process_vm::set_clone_window_hook(Some((parent.pid(), unmap_the_raced_file)));
    let child = parent.clone_cow();
    crate::process_vm::set_clone_window_hook(None);
    let forked = child.is_some();
    drop(child);
    let left = RETAINED.load(Ordering::Relaxed) - RELEASED.load(Ordering::Relaxed);
    drop_pages(pages);

    assert_test!(va != 0 && forked, "the mapping or the fork was refused");
    let held = HELD_AFTER_UNMAP.load(Ordering::Relaxed);
    assert_test!(
        held == PAGES,
        "the child's pages are held {} times across the unmap, expected {}",
        held,
        PAGES
    );
    assert_test!(left == 0, "{} references outlived both processes", left);
    pass!()
}

slopos_testing::stest!(
    name = test_fork_holds_the_file_across_a_sibling_unmap,
    suite = filemap_vma
);
