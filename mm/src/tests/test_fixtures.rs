use slopos_abi::addr::{PhysAddr, VirtAddr};

use crate::cow::handle_cow_fault;
use crate::demand::handle_demand_fault;
use crate::error::MmError;

use crate::process_vm::{
    create_process_vm, destroy_process_vm, init_process_vm, process_vm_clone_cow,
    process_vm_user_va_to_paddr, process_vm_with_vm_space,
};
use crate::user_mappings::{is_cow, leaf_property_4kb, map_4kb_user_fresh, mark_cow_4kb};
use slopos_abi::task::INVALID_PROCESS_ID;
use slopos_ostd::handle::HandleError;
use slopos_ostd::mm::page_property::PageProperty;
use slopos_ostd::process::ProcessId;

/// Owns a process VM; the helpers drive the OSTD cursor under the per-process
/// lock so test bodies do not thread that lock themselves.
pub struct ProcessVmGuard {
    pub process: ProcessId,
}

impl ProcessVmGuard {
    pub fn new() -> Option<Self> {
        init_process_vm();
        let pid = create_process_vm();
        if pid == INVALID_PROCESS_ID {
            return None;
        }
        Some(Self {
            process: ProcessId::resolve(pid)?,
        })
    }

    pub fn pid(&self) -> u32 {
        self.process.id()
    }

    pub fn clone_cow(&self) -> Option<Self> {
        let child_pid = process_vm_clone_cow(self.process);
        if child_pid == INVALID_PROCESS_ID {
            return None;
        }
        Some(Self {
            process: ProcessId::resolve(child_pid)?,
        })
    }

    pub fn handle_cow_fault(&self, fault_addr: u64) -> Result<(), MmError> {
        process_vm_with_vm_space(self.process, |vs| {
            handle_cow_fault(vs, fault_addr, PageProperty::USER_RW)
        })
        .unwrap_or(Err(MmError::NoAddressSpace))
    }

    pub fn handle_demand_fault(&self, fault_addr: u64, error_code: u64) -> Result<(), MmError> {
        crate::process_vm::process_vm_with_fault_context(
            self.process,
            fault_addr,
            |vs, map, region| handle_demand_fault(vs, map, fault_addr, error_code, &region),
        )
        .unwrap_or(Err(MmError::NoAddressSpace))
    }

    /// Drive a file-backed fault as the page-fault path does: plan under the
    /// per-process lock, read with it dropped, then install.
    pub fn handle_file_fault(&self, fault_addr: u64, error_code: u64) -> Result<(), MmError> {
        let planned = crate::process_vm::process_vm_with_vm_space_and_area(
            self.process,
            fault_addr,
            |vs, start, _end, region| {
                crate::demand::plan_file_fault(vs, start, fault_addr, error_code, region)
            },
        )
        .unwrap_or(Err(MmError::NoAddressSpace))?;
        let Some(plan) = planned else {
            return Ok(());
        };
        let how = crate::filemap_hook::HowFaulted {
            read_around: plan.read_around,
            over_share: false,
        };
        let cached = crate::filemap_hook::filemap_fault_page(plan.map, plan.page_index, how)
            .map_err(|_| MmError::MappingFailed)?
            .frame;
        let installed = crate::process_vm::process_vm_handle(self.process)
            .ok_or(HandleError::NoEntry)
            .and_then(|handle| {
                crate::process_vm::process_vm_with_fault_context_by_handle(
                    handle,
                    fault_addr,
                    |vs, map, (start, _end), region| {
                        crate::demand::install_file_page(vs, map, start, &plan, cached, &region)
                    },
                )
            })
            .unwrap_or(Err(MmError::NoAddressSpace));
        crate::filemap_hook::filemap_release(plan.map, 1);
        installed
    }

    /// Returns the physical address backing the new mapping.
    pub fn map_test_page(&self, vaddr: u64, prop: PageProperty) -> Option<PhysAddr> {
        process_vm_with_vm_space(self.process, |vs| {
            map_4kb_user_fresh(vs, VirtAddr::new(vaddr), prop).ok()
        })
        .flatten()
    }

    /// Page-offset bits are preserved; `PhysAddr::NULL` if no leaf is present.
    pub fn virt_to_phys(&self, vaddr: u64) -> PhysAddr {
        PhysAddr::new(process_vm_user_va_to_paddr(self.process, vaddr))
    }

    /// Makes the leaf read-only and copy-on-write; no-op if no leaf is present
    /// at `vaddr`.
    pub fn mark_cow(&self, vaddr: u64) {
        let _ = process_vm_with_vm_space(self.process, |vs| {
            let _ = mark_cow_4kb(vs, VirtAddr::new(vaddr));
        });
    }

    pub fn is_cow(&self, vaddr: u64) -> bool {
        process_vm_with_vm_space(self.process, |vs| {
            leaf_property_4kb(vs, VirtAddr::new(vaddr)).is_some_and(|leaf| is_cow(&leaf))
        })
        .unwrap_or(false)
    }
}

impl Drop for ProcessVmGuard {
    fn drop(&mut self) {
        destroy_process_vm(self.process);
    }
}
