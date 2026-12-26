//! Syscall validation tests: invalid/null pointer handling, boundary
//! conditions, permission checks, resource exhaustion, and dispatch edge cases.

use core::ptr;
use slopos_fs::fileio::FdTable;

use crate::syscall::fs::syscall_ioctl;
use crate::syscall::handlers::{
    syscall_arch_prctl, syscall_futex, syscall_getpgid, syscall_setpgid, syscall_setsid,
    syscall_wait4,
};
use crate::syscall::signal::{
    deliver_pending_signal, deliver_pending_signal_on_irq_exit, syscall_kill, syscall_rt_sigaction,
    syscall_rt_sigprocmask, syscall_rt_sigreturn,
};
use slopos_abi::fs::O_RDONLY;
use slopos_abi::signal::{
    NSIG, SA_NODEFER, SA_RESTART, SIG_DFL, SIG_IGN, SIG_SETMASK, SIG_UNBLOCK, SIGCHLD, SIGCONT,
    SIGHUP, SIGINT, SIGKILL, SIGSTOP, SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU, SIGUSR1, SIGUSR2,
    SIGWINCH, SigDefault, SigSet, SignalFrame, UserSigaction, sig_bit, sig_default_action,
    sig_default_ignores,
};
use slopos_abi::syscall::{
    ARCH_GET_FS, ARCH_SET_FS, CLONE_FS, CLONE_SETTLS, CLONE_SIGHAND, CLONE_THREAD, CLONE_VM,
    ERRNO_EAGAIN, F_GETFL, F_SETFD, FD_CLOEXEC, FUTEX_WAIT, FUTEX_WAKE, MAP_ANONYMOUS, MAP_PRIVATE,
    O_NOCTTY, O_NONBLOCK, POLLIN, SYSCALL_ARCH_PRCTL, SYSCALL_CLONE, SYSCALL_EXIT, SYSCALL_FUTEX,
    SYSCALL_GETPGID, SYSCALL_IOCTL, SYSCALL_KILL, SYSCALL_OPENAT, SYSCALL_PIPE, SYSCALL_PIPE2,
    SYSCALL_POLL, SYSCALL_PRIVATE_BASE, SYSCALL_PRIVATE_END, SYSCALL_READ, SYSCALL_RT_SIGACTION,
    SYSCALL_RT_SIGPROCMASK, SYSCALL_RT_SIGRETURN, SYSCALL_SELECT, SYSCALL_SETPGID, SYSCALL_SETSID,
    SYSCALL_SYS_INFO, SYSCALL_TABLE_SIZE, SYSCALL_VHANGUP, SYSCALL_WRITE, TIOCSCTTY, TtyIndex,
};
use slopos_abi::task::{INVALID_TASK_ID, TASK_FLAG_KERNEL_MODE, TASK_FLAG_USER_MODE, TaskStatus};
use slopos_mm::process_vm::{process_vm_alloc, process_vm_get_stack_top};
use slopos_mm::user_copy::{copy_from_user, copy_to_user, set_test_process_id};
use slopos_ostd::authority::{CAP_MASK_ALL, CAP_UNIVERSAL, Capability};
use slopos_ostd::mm::page_property::PageProperty;
use slopos_ostd::task::SchedPlacement;
use slopos_ostd::task::{new_group_in_session, new_session_group};
use slopos_ostd::user::context::UserContext;
use slopos_ostd::user::ptr::UserPtr;
use slopos_ostd::{KArc, KBox, klog_info};
use slopos_sched::task_struct::{Current, SignalAction};
use slopos_testing::{TestResult, assert_eq_test, assert_some, assert_test, fail, pass};

use crate::exec::{FdAction, apply_fd_actions};
use crate::syscall::handlers::syscall_lookup;
use slopos_abi::io::{KernelIoBuf, KernelIoBufRef};
use slopos_abi::task::BlockReason;
use slopos_fs::fileio::{
    file_close_fd, file_dup_fd, file_dup3_fd, file_fcntl_fd, file_open_for_process,
    file_open_tty_fd, file_pipe_create, file_poll_fd, file_read_fd, file_seek_fd, file_write_fd,
    fileio_clone_table_for_process, fileio_close_on_exec, fileio_create_empty_table_for_process,
    fileio_destroy_table_for_process, fileio_get_open_file_handle,
};
use slopos_mm::memory_layout_defs::PROCESS_CODE_START_VA;
use slopos_sched::scheduler::unblock_task;
use slopos_sched::task;
use slopos_sched::task::{
    task_clone, task_create, task_find_by_id, task_fork, task_set_state,
    task_set_state_from_with_reason, task_terminate, task_try_transition_from,
};

use slopos_sched::test_fixture::KernelTestScope;

/// For tests that mutate the running-task pointer; `BspCurrentTask` restores
/// the parked pointer on scope drop.
fn park_bootstrap_on_current_cpu() {
    slopos_ostd::cpu::x86_64::pcr::park_bootstrap_task(
        slopos_ostd::task::bootstrap::BSP_BOOTSTRAP_TASK.get() as *mut (),
    );
}

fn make_task_current(task_id: u32) {
    let task = task_find_by_id(task_id).expect("make_task_current: no such task");
    if task.status() == TaskStatus::Blocked {
        assert!(task_set_state(task_id, TaskStatus::Ready));
    }
    task.set_sched_placement(SchedPlacement::OnCpu);
    let cpu_id = slopos_ostd::cpu::x86_64::pcr::current_cpu_id();
    assert!(
        slopos_sched::scheduler::dispatch_task_for_test(cpu_id, task_id),
        "make_task_current: task vanished before dispatch"
    );
}

/// Delivers on the task's own CPU with the `Current` witness, as production
/// does, then restores the bootstrap current-task so a later `task_terminate`
/// does not take the is-current Zombie path.
fn deliver_pending_signal_as_current(task_id: u32, table: FdTable, ctx: &UserContext) {
    make_task_current(task_id);
    {
        let current = Current::get().expect("current task after dispatch");
        let _ = with_user_process_context(table, || deliver_pending_signal(&current, ctx));
    }
    park_bootstrap_on_current_cpu();
}

use crate::tests::helpers::{dummy_task_entry, mark_current_killed};

fn create_test_kernel_task() -> u32 {
    task_create(
        b"KernelTest",
        dummy_task_entry,
        ptr::null_mut(),
        1,
        TASK_FLAG_KERNEL_MODE,
    )
}

/// What a spawned program holds, so a test principal is an ordinary one.
fn create_test_user_task() -> u32 {
    create_test_user_task_holding(CAP_UNIVERSAL)
}

fn create_test_user_task_holding(caps: u64) -> u32 {
    let user_entry = slopos_sched::task::task_entry_from_kernel_va(PROCESS_CODE_START_VA as u64);
    let id = task_create(
        b"UserTest",
        user_entry,
        ptr::null_mut(),
        1,
        TASK_FLAG_USER_MODE,
    );
    if let Some(task) = task_find_by_id(id) {
        slopos_ostd::task::ops::task_set_caps(&task, caps);
    }
    id
}

fn zero_frame() -> UserContext {
    UserContext::const_zeroed()
}

/// Heap-backed: `UserContext` is 192 bytes with its own unmerged slot per
/// local, so tests holding several keep them off the stack.
fn zero_frame_boxed() -> KBox<UserContext> {
    KBox::zeroed().expect("frame alloc")
}

fn pts_path_for(number: u32) -> Option<[u8; 11]> {
    if number > 9 {
        return None;
    }
    let mut path = *b"/dev/pts/0\0";
    path[9] = b'0' + number as u8;
    Some(path)
}

fn resolve_pid(pid: u32) -> slopos_ostd::process::ProcessId {
    slopos_ostd::process::ProcessId::resolve(pid).expect("a pid this test just created")
}

fn with_user_process_context<R>(table: FdTable, f: impl FnOnce() -> R) -> Option<R> {
    let process = table.process()?;
    if slopos_mm::process_vm::process_vm_get_ostd_pml4_paddr(process) == 0 {
        return None;
    }
    if !slopos_mm::process_vm::process_vm_activate(process) {
        return None;
    }
    // The PCR carries a bare pid across the syscall boundary, so the designator
    // becomes a number again here.
    set_test_process_id(table.id());
    let out = f();
    set_test_process_id(slopos_abi::task::INVALID_PROCESS_ID);
    slopos_kernel_services::kernel_vm_space::kernel_vm_space()
        .lock()
        .activate_kernel_master();
    Some(out)
}

fn user_copy_out<T: Copy>(table: FdTable, addr: u64, value: &T) -> bool {
    with_user_process_context(table, || {
        let ptr = match UserPtr::<T>::try_new(addr) {
            Ok(p_guard) => p_guard,
            Err(_) => return false,
        };
        copy_to_user(ptr, value).is_ok()
    })
    .unwrap_or(false)
}

fn user_copy_in<T: Copy>(table: FdTable, addr: u64) -> Option<T> {
    with_user_process_context(table, || {
        let ptr = UserPtr::<T>::try_new(addr).ok()?;
        copy_from_user(ptr).ok()
    })?
}

fn map_user_rw_page(table: FdTable) -> Option<u64> {
    let process = table.process()?;
    let base = process_vm_alloc(process, 4096, true);
    if base == 0 {
        return None;
    }

    let mapped = slopos_mm::process_vm::process_vm_with_vm_space(process, |vs| {
        slopos_mm::user_mappings::map_4kb_user_fresh(
            vs,
            slopos_abi::addr::VirtAddr::new(base),
            PageProperty::USER_RW,
        )
        .is_ok()
    });
    if !matches!(mapped, Some(true)) {
        return None;
    }

    Some(base)
}

pub fn test_syscall_lookup_invalid_number() -> TestResult {
    assert_test!(
        syscall_lookup(SYSCALL_TABLE_SIZE as u64).is_none(),
        "should reject the slot past the Linux table"
    );
    assert_test!(
        syscall_lookup(SYSCALL_PRIVATE_BASE - 1).is_none(),
        "the gap below the private base holds nothing"
    );
    assert_test!(
        syscall_lookup(SYSCALL_PRIVATE_END).is_none(),
        "should reject the slot past the private table"
    );
    assert_test!(syscall_lookup(u64::MAX).is_none(), "should reject u64::MAX");
    TestResult::Pass
}

/// A Linux number this kernel does not answer resolves to nothing rather than
/// to whatever happens to sit nearby. 183 is `afs_syscall`, which Linux itself
/// never implemented, so this can never fail for a correct implementation that
/// merely grew a syscall.
pub fn test_syscall_lookup_empty_slot() -> TestResult {
    assert_test!(
        syscall_lookup(183).is_none(),
        "an unimplemented Linux number must answer nothing"
    );
    TestResult::Pass
}

/// Each name a Linux number carries resolves to a registered handler. The
/// number-to-name agreement itself is the `syscall-abi` gate's, over the whole
/// table against `syscall_64.tbl`; what no script can see is the dispatcher,
/// which is this.
pub fn test_adopted_numbers_are_linux_numbers() -> TestResult {
    for sysno in [
        SYSCALL_READ,
        SYSCALL_WRITE,
        SYSCALL_EXIT,
        SYSCALL_FUTEX,
        SYSCALL_OPENAT,
    ] {
        let Some(entry) = syscall_lookup(sysno) else {
            klog_info!("nothing registered at Linux number {}", sysno);
            return TestResult::Fail;
        };
        assert_test!(entry.handler.is_some(), "registered slot has no handler");
    }
    TestResult::Pass
}

pub fn test_syscall_lookup_valid() -> TestResult {
    let entry = syscall_lookup(SYSCALL_EXIT);
    let Some(entry_ref) = entry else {
        klog_info!("SYSCALL_EXIT lookup returned None");
        return TestResult::Fail;
    };
    assert_test!(entry_ref.handler.is_some(), "SYSCALL_EXIT has no handler");
    TestResult::Pass
}

pub fn test_process_syscall_lookup_valid() -> TestResult {
    let required = [
        SYSCALL_CLONE,
        SYSCALL_ARCH_PRCTL,
        SYSCALL_FUTEX,
        SYSCALL_RT_SIGACTION,
        SYSCALL_RT_SIGPROCMASK,
        SYSCALL_KILL,
        SYSCALL_RT_SIGRETURN,
    ];

    for sysno in required {
        let Some(entry) = syscall_lookup(sysno) else {
            klog_info!("required syscall {} missing from table", sysno);
            return TestResult::Fail;
        };
        assert_test!(entry.handler.is_some(), "required syscall has no handler");
    }

    TestResult::Pass
}

pub fn test_io_syscall_lookup_valid() -> TestResult {
    let required = [
        SYSCALL_POLL,
        SYSCALL_SELECT,
        SYSCALL_PIPE,
        SYSCALL_PIPE2,
        SYSCALL_IOCTL,
        SYSCALL_SETPGID,
        SYSCALL_GETPGID,
        SYSCALL_SETSID,
    ];

    for sysno in required {
        let Some(entry) = syscall_lookup(sysno) else {
            klog_info!("required syscall {} missing from dispatch table", sysno);
            return TestResult::Fail;
        };
        assert_test!(
            entry.handler.is_some(),
            "required syscall has no handler in dispatch table"
        );
    }

    TestResult::Pass
}

/// The two ranges are two tables, and a private call is reachable only at its
/// private number. Indexing one table with the other's offset is the mistake
/// this catches: `SYSCALL_SYS_INFO` is `SYSCALL_PRIVATE_BASE + 0`, and 0 in
/// Linux's space is `read`, which must not answer `sys_info`.
pub fn test_private_range_does_not_alias_linux() -> TestResult {
    let Some(private_entry) = syscall_lookup(SYSCALL_SYS_INFO) else {
        klog_info!("sys_info is not registered in the private range");
        return TestResult::Fail;
    };
    let offset = SYSCALL_SYS_INFO - SYSCALL_PRIVATE_BASE;
    let Some(linux_entry) = syscall_lookup(offset) else {
        klog_info!("Linux number {} is unexpectedly empty", offset);
        return TestResult::Fail;
    };
    assert_test!(
        private_entry.name.into_inner() != linux_entry.name.into_inner(),
        "a private call answered its bare offset in Linux's space"
    );
    TestResult::Pass
}

pub fn test_pipe_poll_eof_baseline() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe creation failed"
    );

    let payload = b"wheel";
    let written = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "pipe write failed");

    let revents = file_poll_fd(pid, read_fd, POLLIN);
    assert_test!((revents & POLLIN) != 0, "pipe read fd should be readable");

    let mut out = [0u8; 8];
    let read = file_read_fd(
        pid,
        read_fd,
        &mut KernelIoBuf::new(&mut out[..payload.len()]),
    );
    assert_eq_test!(read as usize, payload.len(), "pipe read length mismatch");
    assert_test!(&out[..payload.len()] == payload, "pipe payload mismatch");

    assert_eq_test!(file_close_fd(pid, write_fd), 0, "close write fd failed");
    let eof_read = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut out));
    assert_eq_test!(eof_read, 0, "pipe EOF read should return 0");
    assert_eq_test!(file_close_fd(pid, read_fd), 0, "close read fd failed");

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_process_group_session_syscalls_baseline() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID);
    let parent_guard = assert_some!(task_find_by_id(parent_id));

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID);
    task_set_state(child_id, TaskStatus::Blocked);
    let child_guard = assert_some!(task_find_by_id(child_id));

    let mut frame = zero_frame();
    let _ = crate::syscall::dispatch::dispatch_handler(syscall_getpgid, &parent_guard, &mut frame);
    assert_eq_test!(
        frame.rax() as u32,
        parent_guard.pgid(),
        "getpgid self mismatch"
    );

    let mut setpgid_frame = zero_frame();
    setpgid_frame.regs_mut().rdi = child_id as u64;
    setpgid_frame.regs_mut().rsi = parent_id as u64;
    let _ = crate::syscall::dispatch::dispatch_handler(
        syscall_setpgid,
        &parent_guard,
        &mut setpgid_frame,
    );
    assert_eq_test!(setpgid_frame.rax(), 0, "setpgid should succeed for child");
    assert_eq_test!(
        child_guard.pgid(),
        parent_id,
        "child pgid mismatch after setpgid"
    );

    let mut setsid_frame = zero_frame();
    let _ =
        crate::syscall::dispatch::dispatch_handler(syscall_setsid, &child_guard, &mut setsid_frame);
    assert_eq_test!(
        setsid_frame.rax() as u32,
        child_id,
        "setsid should return child sid"
    );
    assert_eq_test!(
        child_guard.sid(),
        child_id,
        "child sid mismatch after setsid"
    );
    assert_eq_test!(
        child_guard.pgid(),
        child_id,
        "child pgid mismatch after setsid"
    );

    task_terminate(child_id);
    task_terminate(parent_id);
    TestResult::Pass
}

pub fn test_kill_process_group_semantics() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let leader_id = create_test_user_task();
    assert_test!(leader_id != INVALID_TASK_ID, "failed to create leader task");
    let leader_guard = assert_some!(task_find_by_id(leader_id), "leader lookup failed");

    let member_id = task_fork(&leader_guard, None);
    assert_test!(member_id != INVALID_TASK_ID, "failed to fork member task");
    task_set_state(member_id, TaskStatus::Blocked);
    let member_guard = assert_some!(task_find_by_id(member_id), "member lookup failed");

    let mut setpgid_frame = zero_frame();
    setpgid_frame.regs_mut().rdi = member_id as u64;
    setpgid_frame.regs_mut().rsi = leader_id as u64;
    let _ = crate::syscall::dispatch::dispatch_handler(
        syscall_setpgid,
        &leader_guard,
        &mut setpgid_frame,
    );
    assert_eq_test!(setpgid_frame.rax(), 0, "setpgid should succeed for member");

    let Some(leader_pid) = leader_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let Some(member_pid) = member_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut probe_frame = zero_frame();
    probe_frame.regs_mut().rdi = (-(leader_id as i32) as i64) as u64;
    probe_frame.regs_mut().rsi = 0;
    let _ = with_user_process_context(leader_pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &leader_guard, &mut probe_frame)
    });
    assert_eq_test!(probe_frame.rax(), 0, "kill(group, 0) probe should succeed");

    leader_guard.set_signal_pending(0);
    member_guard.set_signal_pending(0);

    let mut negative_group_frame = zero_frame();
    negative_group_frame.regs_mut().rdi = (-(leader_id as i32) as i64) as u64;
    negative_group_frame.regs_mut().rsi = SIGUSR1 as u64;
    let _ = with_user_process_context(leader_pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_kill,
            &leader_guard,
            &mut negative_group_frame,
        )
    });
    assert_eq_test!(negative_group_frame.rax(), 0, "kill(-pgid, SIGUSR1) failed");

    let pending_bit = sig_bit(SIGUSR1);
    let leader_pending = leader_guard.signal_pending();
    let member_pending = member_guard.signal_pending();
    assert_test!(
        (leader_pending & pending_bit) != 0,
        "leader did not receive group signal"
    );
    assert_test!(
        (member_pending & pending_bit) != 0,
        "member did not receive group signal"
    );

    leader_guard.set_signal_pending(0);
    member_guard.set_signal_pending(0);

    let mut caller_group_frame = zero_frame();
    caller_group_frame.regs_mut().rdi = 0;
    caller_group_frame.regs_mut().rsi = SIGUSR1 as u64;
    let _ = with_user_process_context(member_pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_kill,
            &member_guard,
            &mut caller_group_frame,
        )
    });
    assert_eq_test!(caller_group_frame.rax(), 0, "kill(0, SIGUSR1) failed");

    let leader_pending_after = leader_guard.signal_pending();
    let member_pending_after = member_guard.signal_pending();
    assert_test!(
        (leader_pending_after & pending_bit) != 0,
        "leader missing kill(0) group signal"
    );
    assert_test!(
        (member_pending_after & pending_bit) != 0,
        "member missing kill(0) group signal"
    );

    task_terminate(member_id);
    task_terminate(leader_id);
    TestResult::Pass
}

pub fn test_process_group_object_fork_and_setsid_identity() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID);
    let parent_guard = assert_some!(task_find_by_id(parent_id));

    let parent_pg = parent_guard
        .process_group
        .load()
        .expect("parent carries a process group");
    assert_eq_test!(parent_pg.id(), parent_id, "leader group id == leader pid");
    assert_eq_test!(
        parent_pg.session_id(),
        parent_id,
        "leader session id == leader pid"
    );

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID);
    task_set_state(child_id, TaskStatus::Blocked);
    let child_guard = assert_some!(task_find_by_id(child_id));

    let child_pg = child_guard
        .process_group
        .load()
        .expect("child inherits a process group");
    assert_test!(
        KArc::ptr_eq(&parent_pg, &child_pg),
        "fork shares the parent's group object by identity"
    );

    let mut setsid_frame = zero_frame();
    let _ =
        crate::syscall::dispatch::dispatch_handler(syscall_setsid, &child_guard, &mut setsid_frame);
    let child_pg2 = child_guard
        .process_group
        .load()
        .expect("child group after setsid");
    assert_test!(
        !KArc::ptr_eq(&parent_pg, &child_pg2),
        "setsid installs a new group object"
    );
    assert_eq_test!(child_pg2.id(), child_id, "new group id == child pid");
    assert_eq_test!(
        child_pg2.session_id(),
        child_id,
        "new session id == child pid"
    );

    task_terminate(child_id);
    task_terminate(parent_id);
    TestResult::Pass
}

/// `setpgid` and `task_process_group` race holding nothing: a slot read mints
/// inside an RCU read-side section, and the displaced reference is released
/// only after a grace period.
pub fn test_process_group_slot_survives_republication() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID);
    let parent_guard = assert_some!(task_find_by_id(parent_id));

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID);
    task_set_state(child_id, TaskStatus::Blocked);
    let child_guard = assert_some!(task_find_by_id(child_id));

    // Counted relative to whatever else holds the group, so the assertions
    // below need not assume this test is the only holder.
    let held = child_guard
        .process_group
        .load()
        .expect("child inherits a group");
    assert_eq_test!(held.id(), parent_id, "child starts in the parent's group");
    let observer = KArc::downgrade(&held);
    let count_before = KArc::strong_count(&held);

    let mut setpgid_frame = zero_frame();
    setpgid_frame.regs_mut().rdi = child_id as u64;
    setpgid_frame.regs_mut().rsi = child_id as u64;
    let _ = crate::syscall::dispatch::dispatch_handler(
        syscall_setpgid,
        &parent_guard,
        &mut setpgid_frame,
    );
    assert_eq_test!(setpgid_frame.rax(), 0, "setpgid should succeed");

    let replaced = child_guard
        .process_group
        .load()
        .expect("child carries its new group");
    assert_test!(
        !KArc::ptr_eq(&held, &replaced),
        "setpgid published a different group object"
    );
    assert_eq_test!(replaced.id(), child_id, "new group id == child pid");
    assert_eq_test!(
        held.id(),
        parent_id,
        "the displaced group is still readable through the handle"
    );

    // `rcu_barrier`, not a bounded poll: the count below is exact only once the callback has run.
    slopos_ostd::sync::rcu_barrier();
    assert_eq_test!(
        KArc::strong_count(&held),
        count_before - 1,
        "the store released the slot's reference exactly once"
    );
    assert_test!(
        observer.upgrade().is_some(),
        "the reader's own reference outlives the republication"
    );

    task_terminate(child_id);
    task_terminate(parent_id);
    TestResult::Pass
}

pub fn test_process_group_session_dag_lifetime() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let pg = new_session_group(42).expect("mint session+group");
    assert_eq_test!(pg.id(), 42, "group id");
    assert_eq_test!(pg.session_id(), 42, "session id == leader pid");

    let session_weak = KArc::downgrade(pg.session());

    let pg2 = new_group_in_session(43, pg.session().clone()).expect("mint second group");
    assert_eq_test!(pg2.session_id(), 42, "second group shares the session");

    drop(pg);
    assert_test!(
        session_weak.upgrade().is_some(),
        "session alive while any group lives"
    );

    drop(pg2);
    assert_test!(
        session_weak.upgrade().is_none(),
        "session freed when its last group drops"
    );
    TestResult::Pass
}

pub fn test_tiocsctty_session_leader_acquires_ctty() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    let mut frame = zero_frame();
    frame.regs_mut().rdi = 0;
    frame.regs_mut().rsi = TIOCSCTTY;
    frame.regs_mut().rdx = 0;
    let _ = crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &task_guard, &mut frame);
    assert_eq_test!(
        frame.rax(),
        0,
        "TIOCSCTTY should succeed for session leader"
    );

    let sid = task_guard.sid();
    let ctty = task_guard.controlling_tty();
    assert_eq_test!(ctty, Some(TtyIndex(0)), "controlling_tty should be tty0");

    let tty_sid =
        slopos_kernel_services::syscall_services::tty::get_session_id(TtyIndex(0)).unwrap_or(0);
    assert_eq_test!(tty_sid, sid, "tty session should match caller sid");

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_tiocsctty_non_leader_rejected() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent task");
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID, "failed to fork child");
    task_set_state(child_id, TaskStatus::Blocked);

    let child_guard = assert_some!(task_find_by_id(child_id), "child lookup failed");

    let mut frame = zero_frame();
    frame.regs_mut().rdi = 0;
    frame.regs_mut().rsi = TIOCSCTTY;
    frame.regs_mut().rdx = 0;
    let _ = crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &child_guard, &mut frame);
    assert_test!(
        frame.rax() != 0,
        "TIOCSCTTY should fail for non-session leader"
    );

    assert_eq_test!(
        child_guard.controlling_tty(),
        None,
        "child ctty should remain None"
    );

    task_terminate(child_id);
    task_terminate(parent_id);
    TestResult::Pass
}

pub fn test_open_dev_tty_with_o_noctty_preserves_flag() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    let mut frame = zero_frame();
    frame.regs_mut().rdi = 0;
    frame.regs_mut().rsi = TIOCSCTTY;
    frame.regs_mut().rdx = 0;
    let _ = crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &task_guard, &mut frame);
    assert_eq_test!(
        frame.rax(),
        0,
        "TIOCSCTTY should succeed before /dev/tty open"
    );

    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    make_task_current(task_id);
    let fd = file_open_for_process(
        pid,
        b"/dev/tty",
        O_RDONLY | O_NOCTTY as u32,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    park_bootstrap_on_current_cpu();
    assert_test!(fd >= 0, "open(/dev/tty, O_NOCTTY) failed");

    let flags = file_fcntl_fd(pid, fd, F_GETFL, 0);
    let close_rc = file_close_fd(pid, fd);
    task_terminate(task_id);

    assert_eq_test!(close_rc, 0, "close /dev/tty fd failed");
    assert_test!(flags >= 0, "F_GETFL failed for /dev/tty fd");
    assert_test!(
        (flags as u64 & O_NOCTTY) != 0,
        "F_GETFL should preserve O_NOCTTY on /dev/tty fd"
    );

    TestResult::Pass
}

pub fn test_setsid_child_preserves_parent_controlling_tty() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent task");
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");

    let mut ioctl_frame = zero_frame();
    ioctl_frame.regs_mut().rdi = 0;
    ioctl_frame.regs_mut().rsi = TIOCSCTTY;
    ioctl_frame.regs_mut().rdx = 0;
    let _ =
        crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &parent_guard, &mut ioctl_frame);
    assert_eq_test!(ioctl_frame.rax(), 0, "parent TIOCSCTTY should succeed");

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID, "failed to fork child");
    task_set_state(child_id, TaskStatus::Blocked);

    let child_guard = assert_some!(task_find_by_id(child_id), "child lookup failed");

    let mut setsid_frame = zero_frame();
    let _ =
        crate::syscall::dispatch::dispatch_handler(syscall_setsid, &child_guard, &mut setsid_frame);
    assert_eq_test!(
        setsid_frame.rax() as u32,
        child_id,
        "setsid should succeed for child"
    );
    assert_eq_test!(
        child_guard.controlling_tty(),
        None,
        "child should drop inherited ctty"
    );
    assert_eq_test!(
        parent_guard.controlling_tty(),
        Some(TtyIndex(0)),
        "parent should retain controlling tty"
    );

    let tty_sid =
        slopos_kernel_services::syscall_services::tty::get_session_id(TtyIndex(0)).unwrap_or(0);
    assert_eq_test!(
        tty_sid,
        parent_id,
        "tty session should stay attached to parent session"
    );

    task_terminate(child_id);
    task_terminate(parent_id);
    TestResult::Pass
}

pub fn test_hangup_clears_all_session_controlling_ttys() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let leader_id = create_test_user_task();
    assert_test!(leader_id != INVALID_TASK_ID, "failed to create leader task");
    let leader_guard = assert_some!(task_find_by_id(leader_id), "leader lookup failed");

    let mut ioctl_frame = zero_frame();
    ioctl_frame.regs_mut().rdi = 0;
    ioctl_frame.regs_mut().rsi = TIOCSCTTY;
    ioctl_frame.regs_mut().rdx = 0;
    let _ =
        crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &leader_guard, &mut ioctl_frame);
    assert_eq_test!(ioctl_frame.rax(), 0, "leader TIOCSCTTY should succeed");

    let child_id = task_fork(&leader_guard, None);
    assert_test!(child_id != INVALID_TASK_ID, "failed to fork child");
    task_set_state(child_id, TaskStatus::Blocked);
    let child_guard = assert_some!(task_find_by_id(child_id), "child lookup failed");

    slopos_kernel_services::syscall_services::tty::hangup(TtyIndex(0));

    assert_eq_test!(
        leader_guard.controlling_tty(),
        None,
        "leader ctty should clear on hangup"
    );
    assert_eq_test!(
        child_guard.controlling_tty(),
        None,
        "child ctty should clear on hangup"
    );
    assert_eq_test!(
        slopos_kernel_services::syscall_services::tty::get_session_id(TtyIndex(0)).unwrap_or(0),
        0,
        "tty session should detach on hangup"
    );

    task_terminate(child_id);
    task_terminate(leader_id);
    TestResult::Pass
}

pub fn test_pts_open_acquires_controlling_tty_without_o_noctty() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    let (master_idx, master_open) = match slopos_kernel_services::syscall_services::tty::alloc_pty(
        slopos_ostd::process::quota::root(),
        (0, 0),
    ) {
        Ok(v) => v,
        Err(_) => return TestResult::Fail,
    };
    let slave_number =
        match slopos_kernel_services::syscall_services::tty::get_pty_number(master_idx) {
            Ok(n) => n,
            Err(_) => return TestResult::Fail,
        };
    let path = match pts_path_for(slave_number) {
        Some(path) => path,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    // Unlock slave so /dev/pts/N open succeeds.
    let _ = slopos_kernel_services::syscall_services::tty::set_pty_lock(master_idx, false);

    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    make_task_current(task_id);
    let fd = file_open_for_process(
        pid,
        &path[..path.len() - 1],
        O_RDONLY,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    park_bootstrap_on_current_cpu();

    assert_test!(fd >= 0, "open(/dev/pts/N) failed");
    assert_eq_test!(
        task_guard.controlling_tty(),
        Some(TtyIndex(slave_number as u8)),
        "PTY slave open should acquire controlling tty"
    );
    assert_eq_test!(
        slopos_kernel_services::syscall_services::tty::get_session_id(TtyIndex(slave_number as u8))
            .unwrap_or(0),
        task_id,
        "PTY slave session should match task session"
    );

    let _ = file_close_fd(pid, fd);
    task_terminate(task_id);
    drop(master_open);
    TestResult::Pass
}

pub fn test_pts_open_with_o_noctty_skips_controlling_tty_acquire() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    let (master_idx, master_open) = match slopos_kernel_services::syscall_services::tty::alloc_pty(
        slopos_ostd::process::quota::root(),
        (0, 0),
    ) {
        Ok(v) => v,
        Err(_) => return TestResult::Fail,
    };
    let slave_number =
        match slopos_kernel_services::syscall_services::tty::get_pty_number(master_idx) {
            Ok(n) => n,
            Err(_) => return TestResult::Fail,
        };
    let path = match pts_path_for(slave_number) {
        Some(path) => path,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    let _ = slopos_kernel_services::syscall_services::tty::set_pty_lock(master_idx, false);

    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    make_task_current(task_id);
    let fd = file_open_for_process(
        pid,
        &path[..path.len() - 1],
        O_RDONLY | O_NOCTTY as u32,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    park_bootstrap_on_current_cpu();

    assert_test!(fd >= 0, "open(/dev/pts/N, O_NOCTTY) failed");
    assert_eq_test!(
        task_guard.controlling_tty(),
        None,
        "O_NOCTTY should prevent ctty acquire"
    );
    assert_eq_test!(
        slopos_kernel_services::syscall_services::tty::get_session_id(TtyIndex(slave_number as u8))
            .unwrap_or(0),
        0,
        "O_NOCTTY open should leave PTY session unattached"
    );

    let _ = file_close_fd(pid, fd);
    task_terminate(task_id);
    drop(master_open);
    TestResult::Pass
}

pub fn test_tty_poll_after_close_reuse_no_crossobject() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    let (master_idx, master_open) = match slopos_kernel_services::syscall_services::tty::alloc_pty(
        slopos_ostd::process::quota::root(),
        (0, 0),
    ) {
        Ok(v) => v,
        Err(_) => return TestResult::Fail,
    };
    let slave_number =
        match slopos_kernel_services::syscall_services::tty::get_pty_number(master_idx) {
            Ok(n) => n,
            Err(_) => return TestResult::Fail,
        };
    let path = match pts_path_for(slave_number) {
        Some(path) => path,
        None => {
            task_terminate(task_id);
            drop(master_open);
            return TestResult::Fail;
        }
    };
    let _ = slopos_kernel_services::syscall_services::tty::set_pty_lock(master_idx, false);

    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    // `file_poll_register_fd` takes PCR.current_task as the waiter, so the
    // fd-owning task has to be current, as the real poll path leaves it, and a
    // `PollWaiter` must be armed as the real poll path arms one.
    make_task_current(task_id);
    let _waiter = assert_some!(slopos_ostd::sync::PollWaiter::new(), "arm poll token");

    let slave_fd = file_open_for_process(
        pid,
        &path[..path.len() - 1],
        O_RDONLY | O_NOCTTY as u32,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    assert_test!(slave_fd >= 0, "open(/dev/pts/N) failed");

    let reg = slopos_fs::fileio::file_poll_register_fd(pid, slave_fd, POLLIN);
    assert_test!(!reg.is_stale(), "fresh registration must not be stale");

    assert_eq_test!(file_close_fd(pid, slave_fd), 0, "close slave fd failed");
    assert_test!(
        reg.is_stale(),
        "registration must go stale once its fd closes"
    );

    let reused_fd = file_open_for_process(
        pid,
        &path[..path.len() - 1],
        O_RDONLY | O_NOCTTY as u32,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    assert_test!(reused_fd >= 0, "reopen(/dev/pts/N) failed");

    let reg_reused = slopos_fs::fileio::file_poll_register_fd(pid, reused_fd, POLLIN);
    assert_test!(
        !reg_reused.is_stale(),
        "reused fd must resolve to a live object"
    );
    assert_test!(
        reg.is_stale(),
        "stale registration must not adopt the reused fd"
    );

    slopos_fs::fileio::file_poll_unregister_fd(&reg);
    slopos_fs::fileio::file_poll_unregister_fd(&reg_reused);

    park_bootstrap_on_current_cpu();
    let _ = file_close_fd(pid, reused_fd);
    task_terminate(task_id);
    drop(master_open);
    TestResult::Pass
}

pub fn test_vm_mmap_munmap_stress_baseline() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    for _ in 0..128 {
        let addr = slopos_mm::process_vm::process_vm_mmap(
            pid.process().expect("a live process"),
            0,
            4096,
            slopos_abi::syscall::PROT_READ | slopos_abi::syscall::PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        );
        if addr == 0 {
            task_terminate(task_id);
            return TestResult::Fail;
        }
        if slopos_mm::process_vm::process_vm_munmap(
            pid.process().expect("a live process"),
            addr,
            4096,
        )
        .is_err()
        {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    }

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_fork_kernel_task() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let kernel_task_id = create_test_kernel_task();
    assert_test!(kernel_task_id != INVALID_TASK_ID);

    let kernel_task_guard = assert_some!(task_find_by_id(kernel_task_id));

    use slopos_sched::task::task_fork;
    let child_id = task_fork(&kernel_task_guard, None);
    assert_test!(
        child_id == INVALID_TASK_ID,
        "kernel tasks should not be forkable"
    );

    task_terminate(kernel_task_id);
    TestResult::Pass
}

pub fn test_fork_terminated_parent() -> TestResult {
    let _fixture = KernelTestScope::enter();

    use slopos_sched::task::task_fork;

    let task_id = create_test_kernel_task();
    assert_test!(task_id != INVALID_TASK_ID);

    assert_test!(task_find_by_id(task_id).is_some());

    task_terminate(task_id);

    if let Some(task_after) = task_find_by_id(task_id) {
        let state = task_after.status();
        if state == TaskStatus::Terminated {
            let child_id = task_fork(&task_after, None);
            assert_test!(
                child_id == INVALID_TASK_ID,
                "fork terminated parent should fail"
            );
        }
    }

    TestResult::Pass
}

pub fn test_fork_blocked_parent() -> TestResult {
    let _fixture = KernelTestScope::enter();

    use slopos_sched::task::{task_fork, task_set_state};

    let task_id = create_test_kernel_task();
    assert_test!(task_id != INVALID_TASK_ID);

    let task_guard = assert_some!(task_find_by_id(task_id));

    task_set_state(task_id, TaskStatus::Blocked);

    let child_id = task_fork(&task_guard, None);

    task_terminate(task_id);
    if child_id != INVALID_TASK_ID {
        task_terminate(child_id);
    }

    TestResult::Pass
}

struct AccountedVm {
    process: KArc<slopos_ostd::process::Process>,
    id: slopos_ostd::process::ProcessId,
}

impl AccountedVm {
    fn create() -> Option<Self> {
        Self::adopt(slopos_mm::process_vm::create_process_vm())
    }

    fn clone_cow_of(parent: &Self) -> Option<Self> {
        Self::adopt(slopos_mm::process_vm::process_vm_clone_cow(parent.id))
    }

    fn adopt(pid: u32) -> Option<Self> {
        if pid == slopos_abi::task::INVALID_PROCESS_ID {
            return None;
        }
        let id = slopos_ostd::process::ProcessId::resolve(pid)?;
        Some(Self {
            process: id.get()?,
            id,
        })
    }

    fn pages_used(&self) -> Option<u32> {
        slopos_ostd::process::quota::stats(
            self.process.account(),
            slopos_abi::quota::ResourceKind::Pages,
        )
        .map(|kind| kind.used)
    }

    fn destroy(&self) {
        slopos_mm::process_vm::destroy_process_vm(self.id);
    }
}

pub fn test_fork_cleanup_on_failure() -> TestResult {
    let _fixture = KernelTestScope::enter();

    slopos_mm::process_vm::init_process_vm();

    let Some(parent) = AccountedVm::create() else {
        return fail!("could not create the parent address space");
    };

    for _ in 0..5 {
        let _ = slopos_mm::process_vm::process_vm_alloc(parent.id, 4096 * 4, true);
    }

    let parent_pages = assert_some!(parent.pages_used(), "parent account row missing");

    for _ in 0..3 {
        let Some(child) = AccountedVm::clone_cow_of(&parent) else {
            continue;
        };
        child.destroy();
        let child_pages = assert_some!(child.pages_used(), "child account row missing");
        assert_eq_test!(
            child_pages,
            0,
            "fork cleanup left pages charged to the child"
        );
    }

    assert_eq_test!(
        assert_some!(parent.pages_used(), "parent account row missing"),
        parent_pages,
        "the fork/teardown cycle moved the parent's page charge"
    );

    parent.destroy();
    assert_eq_test!(
        assert_some!(parent.pages_used(), "parent account row missing"),
        0,
        "parent teardown left pages charged"
    );

    TestResult::Pass
}

pub fn test_user_ptr_null() -> TestResult {
    use slopos_ostd::user::ptr::UserPtr;
    assert_test!(
        UserPtr::<u64>::try_new(0).is_err(),
        "null address should be rejected"
    );
    TestResult::Pass
}

pub fn test_user_ptr_kernel_address() -> TestResult {
    use slopos_ostd::user::ptr::UserPtr;
    let kernel_addr: u64 = 0xFFFF_8000_0000_0000;
    assert_test!(
        UserPtr::<u64>::try_new(kernel_addr).is_err(),
        "kernel address should be rejected"
    );
    TestResult::Pass
}

pub fn test_user_ptr_misaligned() -> TestResult {
    use slopos_ostd::user::ptr::UserPtr;
    let _result = UserPtr::<u64>::try_new(0x1001);
    // TODO(tech-debt): asserts nothing — pin the alignment policy down and assert it.
    TestResult::Pass
}

pub fn test_user_ptr_overflow_boundary() -> TestResult {
    use slopos_ostd::user::ptr::UserPtr;
    let near_max: u64 = u64::MAX - 4;
    assert_test!(
        UserPtr::<u64>::try_new(near_max).is_err(),
        "overflow-prone address should be rejected"
    );
    TestResult::Pass
}

pub fn test_brk_extreme_values() -> TestResult {
    let _fixture = KernelTestScope::enter();

    slopos_mm::process_vm::init_process_vm();
    let pid = slopos_mm::process_vm::create_process_vm();
    assert_test!(pid != slopos_abi::task::INVALID_PROCESS_ID);

    let current_brk = slopos_mm::process_vm::process_vm_brk(resolve_pid(pid), 0);
    if current_brk == 0 {
        klog_info!("SYSCALL_TEST: Initial brk returned 0 (might be a bug)");
    }

    let max_brk = slopos_mm::process_vm::process_vm_brk(resolve_pid(pid), u64::MAX);
    assert_test!(max_brk != u64::MAX, "brk accepted u64::MAX");

    let kernel_brk = slopos_mm::process_vm::process_vm_brk(resolve_pid(pid), 0xFFFF_8000_0000_0000);
    assert_test!(
        kernel_brk != 0xFFFF_8000_0000_0000,
        "brk accepted kernel address"
    );

    slopos_mm::process_vm::destroy_process_vm(resolve_pid(pid));
    TestResult::Pass
}

pub fn test_memfd_create_boundaries() -> TestResult {
    let result = slopos_mm::memfd::memfd_create(slopos_ostd::process::quota::root());
    assert_test!(result.is_some(), "memfd_create should succeed");
    if let Some((handle, _ops, backing)) = result {
        let rc =
            slopos_mm::memfd::memfd_ftruncate(handle, 0, slopos_ostd::process::AccountId::NONE);
        assert_test!(rc.is_err(), "ftruncate(0) should fail");

        let rc =
            slopos_mm::memfd::memfd_ftruncate(handle, 4096, slopos_ostd::process::AccountId::NONE);
        assert_test!(rc.is_ok(), "ftruncate(4096) should succeed");

        let rc =
            slopos_mm::memfd::memfd_ftruncate(handle, 8192, slopos_ostd::process::AccountId::NONE);
        assert_test!(rc.is_err(), "ftruncate twice should fail");

        drop(backing);
    }
    TestResult::Pass
}

pub fn test_terminate_already_terminated() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_kernel_task();
    assert_test!(task_id != INVALID_TASK_ID);

    assert_test!(task_terminate(task_id), "first termination failed");

    let _r2 = task_terminate(task_id);

    if let Some(task) = task_find_by_id(task_id) {
        let state = task.status();
        assert_test!(state != TaskStatus::Ready, "terminated task in READY state");
    }

    TestResult::Pass
}

pub fn test_operations_on_terminated_task() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_kernel_task();
    assert_test!(task_id != INVALID_TASK_ID);

    task_terminate(task_id);

    // Looking a terminated task up must be a clean miss, not a fault.
    let _ = task_find_by_id(task_id);

    use slopos_sched::task::task_set_state;
    let state_result = task_set_state(task_id, TaskStatus::Ready);
    if state_result {
        if let Some(task) = task_find_by_id(task_id) {
            let current_state = task.status();
            assert_test!(
                current_state != TaskStatus::Ready,
                "revived terminated task"
            );
        }
    }

    TestResult::Pass
}

pub fn test_fork_memory_pressure() -> TestResult {
    let _fixture = KernelTestScope::enter();

    slopos_mm::process_vm::init_process_vm();

    let Some(parent) = AccountedVm::create() else {
        return fail!("could not create the parent address space");
    };

    for _ in 0..10 {
        let addr = slopos_mm::process_vm::process_vm_alloc(parent.id, 4096 * 4, true);
        if addr == 0 {
            break;
        }
    }

    use slopos_abi::addr::PhysAddr;
    use slopos_mm::page_alloc::{alloc_kernel_page_with, free_page_frame};
    use slopos_ostd::mm::frame::FrameAllocOptions;

    let mut stress_pages: [PhysAddr; 128] = [PhysAddr::NULL; 128];
    let mut stress_count = 0usize;

    for _ in 0..128 {
        let phys = alloc_kernel_page_with(FrameAllocOptions::single().with_no_pcp());
        if phys.is_null() {
            break;
        }
        stress_pages[stress_count] = phys;
        stress_count += 1;
    }

    let child = AccountedVm::clone_cow_of(&parent);
    if let Some(child) = child.as_ref() {
        child.destroy();
        assert_eq_test!(
            assert_some!(child.pages_used(), "child account row missing"),
            0,
            "child teardown under pressure left pages charged"
        );
    }

    parent.destroy();
    assert_eq_test!(
        assert_some!(parent.pages_used(), "parent account row missing"),
        0,
        "parent teardown under pressure left pages charged"
    );

    for i in 0..stress_count {
        free_page_frame(stress_pages[i]);
    }

    TestResult::Pass
}

pub fn test_task_id_wraparound() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let mut ids_seen: [u32; 256] = [INVALID_TASK_ID; 256];
    let mut seen_count = 0usize;

    for _i in 0..500 {
        let id = task_create(
            b"WrapTest",
            dummy_task_entry,
            ptr::null_mut(),
            1,
            TASK_FLAG_KERNEL_MODE,
        );

        if id == INVALID_TASK_ID {
            continue;
        }

        for j in 0..seen_count {
            assert_test!(ids_seen[j] != id, "duplicate task ID {}", id);
        }

        if seen_count < ids_seen.len() {
            ids_seen[seen_count] = id;
            seen_count += 1;
        }

        task_terminate(id);
    }

    TestResult::Pass
}

pub fn test_clone_thread_tls_isolation() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(
        parent_id != INVALID_TASK_ID,
        "failed to create parent user task"
    );
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent task lookup failed");

    parent_guard.set_fs_base(0x0000_1111_2222_3000);

    let flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS;
    let child_id = match task_clone(&parent_guard, None, flags, 0, 0, 0, 0x0000_5555_6666_7000) {
        Ok(id) => {
            task_set_state(id, TaskStatus::Blocked);
            id
        }
        Err(_) => {
            task_terminate(parent_id);
            return TestResult::Fail;
        }
    };

    let child_guard = assert_some!(task_find_by_id(child_id), "child task lookup failed");

    assert_eq_test!(
        child_guard.tgid,
        parent_guard.tgid,
        "thread did not join parent thread-group"
    );
    assert_eq_test!(
        child_guard.fs_base(),
        0x0000_5555_6666_7000,
        "child TLS base not set by CLONE_SETTLS"
    );
    assert_eq_test!(
        parent_guard.fs_base(),
        0x0000_1111_2222_3000,
        "parent TLS base unexpectedly modified"
    );

    task_terminate(child_id);
    task_terminate(parent_id);
    TestResult::Pass
}

pub fn test_clone_then_fork_interaction() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(
        parent_id != INVALID_TASK_ID,
        "failed to create parent user task"
    );
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent task lookup failed");

    let thread_flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD;
    let thread_id = match task_clone(&parent_guard, None, thread_flags, 0, 0, 0, 0) {
        Ok(id) => {
            task_set_state(id, TaskStatus::Blocked);
            id
        }
        Err(_) => {
            task_terminate(parent_id);
            return TestResult::Fail;
        }
    };

    let fork_id = task_fork(&parent_guard, None);
    assert_test!(fork_id != INVALID_TASK_ID, "fork after clone failed");
    task_set_state(fork_id, TaskStatus::Blocked);

    let thread_guard = assert_some!(task_find_by_id(thread_id), "thread task lookup failed");
    let fork_guard = assert_some!(task_find_by_id(fork_id), "fork child task lookup failed");

    assert_eq_test!(thread_guard.tgid, parent_guard.tgid, "thread tgid mismatch");
    assert_eq_test!(
        fork_guard.tgid,
        fork_id,
        "fork child should be its own thread-group leader"
    );
    assert_eq_test!(
        fork_guard.parent_task_id(),
        parent_id,
        "fork child parent id mismatch"
    );

    task_terminate(fork_id);
    task_terminate(thread_id);
    task_terminate(parent_id);
    TestResult::Pass
}

pub fn test_futex_wait_mismatch_and_wake_no_waiters() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let uaddr = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_test!(
        user_copy_out(pid, uaddr, &1u32),
        "failed to initialize futex word"
    );

    let mut wait_frame = zero_frame();
    wait_frame.regs_mut().rdi = uaddr;
    wait_frame.regs_mut().rsi = FUTEX_WAIT;
    wait_frame.regs_mut().rdx = 2;
    wait_frame.regs_mut().r10 = 0;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_futex, &task_guard, &mut wait_frame)
    });
    assert_eq_test!(
        wait_frame.rax(),
        ERRNO_EAGAIN,
        "FUTEX_WAIT mismatch must return -EAGAIN"
    );

    let mut wake_frame = zero_frame();
    wake_frame.regs_mut().rdi = uaddr;
    wake_frame.regs_mut().rsi = FUTEX_WAKE;
    wake_frame.regs_mut().rdx = 1;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_futex, &task_guard, &mut wake_frame)
    });
    assert_eq_test!(
        wake_frame.rax(),
        0,
        "FUTEX_WAKE with no waiters must return 0"
    );

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_futex_lost_wakeup_regression() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let uaddr = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_test!(
        user_copy_out(pid, uaddr, &1u32),
        "failed to initialize futex word"
    );

    let mut wake_frame = zero_frame();
    wake_frame.regs_mut().rdi = uaddr;
    wake_frame.regs_mut().rsi = FUTEX_WAKE;
    wake_frame.regs_mut().rdx = 1;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_futex, &task_guard, &mut wake_frame)
    });
    assert_eq_test!(
        wake_frame.rax(),
        0,
        "initial FUTEX_WAKE should wake no waiters"
    );

    let mut wait_frame = zero_frame();
    wait_frame.regs_mut().rdi = uaddr;
    wait_frame.regs_mut().rsi = FUTEX_WAIT;
    wait_frame.regs_mut().rdx = 2;
    wait_frame.regs_mut().r10 = 0;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_futex, &task_guard, &mut wait_frame)
    });
    assert_eq_test!(
        wait_frame.rax(),
        ERRNO_EAGAIN,
        "post-wake mismatch must return -EAGAIN"
    );

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_futex_contention_path_stability() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let uaddr = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_test!(
        user_copy_out(pid, uaddr, &1u32),
        "failed to initialize futex word"
    );

    for i in 0..64u64 {
        let mut wake_frame = zero_frame();
        wake_frame.regs_mut().rdi = uaddr;
        wake_frame.regs_mut().rsi = FUTEX_WAKE;
        wake_frame.regs_mut().rdx = (i % 4) + 1;
        let _ = with_user_process_context(pid, || {
            crate::syscall::dispatch::dispatch_handler(syscall_futex, &task_guard, &mut wake_frame)
        });
        if wake_frame.rax() > wake_frame.rdx() {
            task_terminate(task_id);
            return TestResult::Fail;
        }

        let mut wait_frame = zero_frame();
        wait_frame.regs_mut().rdi = uaddr;
        wait_frame.regs_mut().rsi = FUTEX_WAIT;
        wait_frame.regs_mut().rdx = 2;
        wait_frame.regs_mut().r10 = 0;
        let _ = with_user_process_context(pid, || {
            crate::syscall::dispatch::dispatch_handler(syscall_futex, &task_guard, &mut wait_frame)
        });
        if wait_frame.rax() != ERRNO_EAGAIN {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    }

    task_terminate(task_id);
    TestResult::Pass
}

// Split out so the two halves' locals do not share a frame: combined they exceed the 2 KiB cap.
#[inline(never)]
fn sigreturn_refuses_a_poisoned_fpu_image(
    pid: slopos_fs::fileio::FdTable,
    task_id: u32,
    task_guard: &slopos_sched::task::TaskRef,
    user_frame: &mut UserContext,
    sigframe_addr: u64,
) -> TestResult {
    // A component XCR0 does not enable: `XRSTOR64` faults on it in ring 0, so
    // sigreturn must refuse the whole frame before committing any register.
    // The offset comes from the delivery path's own arithmetic: a restated
    // layout would silently stop poking the image at all.
    let poison_addr = crate::syscall::signal::sigframe_fpu_addr(sigframe_addr)
        .wrapping_add(slopos_ostd::task::XSTATE_BV_OFFSET as u64 + 7);
    assert_test!(
        user_copy_out(pid, poison_addr, &0x80u8),
        "failed to poison the frame's XSAVE image"
    );

    let handler_rip = 0x4003_0000;
    user_frame.regs_mut().rip = handler_rip;
    user_frame.regs_mut().rsp = sigframe_addr;

    make_task_current(task_id);
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigreturn,
            &task_guard,
            &mut *user_frame,
        )
    });
    // The next context switch restores the task's own save area, so the poison must not survive.
    let leftover = {
        let current = assert_some!(Current::get(), "current task after dispatch");
        current.task().with_fpu_bytes_mut(&current, |data| {
            data[slopos_ostd::task::XSTATE_BV_OFFSET + 7]
        })
    };
    park_bootstrap_on_current_cpu();

    assert_eq_test!(
        user_frame.rax(),
        slopos_abi::Errno::EFAULT.as_u64(),
        "a malformed FPU image did not fail rt_sigreturn"
    );
    assert_eq_test!(
        user_frame.rip(),
        handler_rip,
        "a rejected sigreturn moved RIP anyway"
    );
    assert_eq_test!(
        user_frame.rsp(),
        sigframe_addr,
        "a rejected sigreturn moved RSP anyway"
    );
    assert_eq_test!(
        leftover,
        0,
        "the rejected image was left in the task's save area"
    );

    TestResult::Pass
}

pub fn test_signal_install_deliver_and_sigreturn() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let page = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let new_action_addr = page;
    let old_action_addr = page + 128;

    let new_action = UserSigaction {
        sa_handler: 0x4001_0000,
        sa_flags: 0,
        sa_restorer: 0x4002_0000,
        sa_mask: sig_bit(SIGCHLD),
    };
    assert_test!(
        user_copy_out(pid, new_action_addr, &new_action),
        "failed to write new sigaction"
    );

    let mut action_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    action_frame.regs_mut().rdi = SIGUSR1 as u64;
    action_frame.regs_mut().rsi = new_action_addr;
    action_frame.regs_mut().rdx = old_action_addr;
    action_frame.regs_mut().r10 = core::mem::size_of::<SigSet>() as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigaction,
            &task_guard,
            &mut *action_frame,
        )
    });
    assert_eq_test!(action_frame.rax(), 0, "rt_sigaction failed");

    let old_action: UserSigaction = match user_copy_in(pid, old_action_addr) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(
        old_action.sa_handler,
        0,
        "initial old action should be SIG_DFL"
    );

    let stack_top = process_vm_get_stack_top(pid.process().expect("a live process"));
    let original_rsp = stack_top.wrapping_sub(0x200);
    let original_rip = 0x5000_1234;

    let mut kill_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    kill_frame.regs_mut().rdi = task_id as u64;
    kill_frame.regs_mut().rsi = SIGUSR1 as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &task_guard, &mut *kill_frame)
    });
    assert_eq_test!(kill_frame.rax(), 0, "kill(SIGUSR1) failed");

    let mut user_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    user_frame.regs_mut().rip = original_rip;
    user_frame.regs_mut().rsp = original_rsp;
    user_frame.regs_mut().rax = 0xAA55;
    user_frame.regs_mut().rbx = 0xBB66;
    deliver_pending_signal_as_current(task_id, pid, &user_frame);

    assert_eq_test!(
        user_frame.rip(),
        new_action.sa_handler,
        "signal handler RIP not installed"
    );
    assert_eq_test!(
        user_frame.rdi(),
        SIGUSR1 as u64,
        "signal number not passed in RDI"
    );

    let restorer_on_stack: u64 = match user_copy_in(pid, user_frame.rsp()) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(
        restorer_on_stack,
        new_action.sa_restorer,
        "signal restorer mismatch"
    );

    let sigframe_addr = user_frame.rsp().wrapping_add(8);
    let sigframe: SignalFrame = match user_copy_in(pid, sigframe_addr) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(
        sigframe.rip,
        original_rip,
        "saved RIP mismatch in signal frame"
    );
    assert_eq_test!(
        sigframe.rsp,
        original_rsp,
        "saved RSP mismatch in signal frame"
    );

    // Simulate the handler's `ret` popping the restorer.
    user_frame.regs_mut().rsp = user_frame.rsp().wrapping_add(8);
    // Sigreturn refuses a frame without the `Current` witness, so run it as
    // current like production.
    make_task_current(task_id);
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigreturn,
            &task_guard,
            &mut *user_frame,
        )
    });
    park_bootstrap_on_current_cpu();
    assert_eq_test!(
        user_frame.rip(),
        original_rip,
        "rt_sigreturn did not restore RIP"
    );
    assert_eq_test!(
        user_frame.rsp(),
        original_rsp,
        "rt_sigreturn did not restore RSP"
    );

    match sigreturn_refuses_a_poisoned_fpu_image(
        pid,
        task_id,
        &task_guard,
        &mut user_frame,
        sigframe_addr,
    ) {
        TestResult::Pass => {}
        other => {
            task_terminate(task_id);
            return other;
        }
    }
    task_terminate(task_id);
    TestResult::Pass
}

/// A synthetic user-mode `InterruptFrame` (`cs & 3 == 3`); heap-backed to keep
/// it off the test stack.
fn user_irq_frame(rip: u64, rsp: u64) -> KBox<slopos_ostd::irq::interrupt_frame::InterruptFrame> {
    let mut frame: KBox<slopos_ostd::irq::interrupt_frame::InterruptFrame> =
        KBox::zeroed().expect("alloc");
    frame.rip = rip;
    frame.rsp = rsp;
    frame.cs = 0x23; // user code selector (RPL 3)
    frame.ss = 0x1B; // user data selector (RPL 3)
    frame.rflags = 0x202; // IF + MBO
    frame
}

/// A regression in the path's bounds handling surfaces as a corrupted path in
/// userland, not as a fault.
pub fn test_task_cwd_round_trips_through_the_cell() -> TestResult {
    static LONGEST: [u8; slopos_ostd::task::CWD_MAX - 1] = [b'a'; slopos_ostd::task::CWD_MAX - 1];
    static TOO_LONG: [u8; slopos_ostd::task::CWD_MAX] = [b'a'; slopos_ostd::task::CWD_MAX];
    const MAX: usize = slopos_ostd::task::CWD_MAX;

    let _fixture = KernelTestScope::enter();

    let task_id = create_test_kernel_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    assert_test!(task_find_by_id(task_id).is_some(), "task lookup failed");
    make_task_current(task_id);

    let Some(current) = Current::get() else {
        task_terminate(task_id);
        return TestResult::Fail;
    };

    let initial_ok = current.task().with_cwd(|cwd| cwd == b"/\0".as_slice());
    assert_test!(initial_ok, "fresh task cwd is not \"/\"");

    // A kernel task has no context until its first `set_cwd`, which is
    // where it meets a failing allocator.
    slopos_ostd::task::fail_next_cwd_alloc_for_test();
    assert_test!(
        !current.task().set_cwd(&current, b"/usr/share"),
        "a failed cwd allocation must refuse the change"
    );
    let still_root = current.task().with_cwd(|cwd| cwd == b"/\0".as_slice());
    assert_test!(still_root, "a refused allocation moved the cwd anyway");

    assert_test!(
        current.task().set_cwd(&current, b"/usr/share"),
        "set_cwd rejected a path that fits"
    );
    let round_trip = current
        .task()
        .with_cwd(|cwd| cwd == b"/usr/share\0".as_slice());
    assert_test!(round_trip, "cwd did not round-trip through the cell");

    // `CWD_MAX` bytes leave no room for the NUL; one fewer is the longest
    // path that fits.
    assert_test!(
        !current.task().set_cwd(&current, &TOO_LONG),
        "set_cwd accepted a path with no room for its NUL"
    );
    let unchanged = current
        .task()
        .with_cwd(|cwd| cwd == b"/usr/share\0".as_slice());
    assert_test!(unchanged, "a rejected set_cwd still mutated the buffer");

    assert_test!(
        current.task().set_cwd(&current, &LONGEST),
        "set_cwd rejected the longest path that fits"
    );
    let longest_ok = current
        .task()
        .with_cwd(|cwd| cwd.len() == MAX && cwd[..MAX - 1] == LONGEST[..] && cwd[MAX - 1] == 0);
    assert_test!(longest_ok, "the longest cwd did not round-trip whole");

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_signal_delivery_on_irq_exit_dispatch() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let page = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    let action = UserSigaction {
        sa_handler: 0x4100_0000,
        sa_flags: 0,
        sa_restorer: 0x4200_0000,
        sa_mask: 0,
    };
    assert_test!(
        user_copy_out(pid, page, &action),
        "failed to write SIGINT action"
    );
    let mut install_frame = zero_frame();
    install_frame.regs_mut().rdi = SIGINT as u64;
    install_frame.regs_mut().rsi = page;
    install_frame.regs_mut().rdx = 0;
    install_frame.regs_mut().r10 = core::mem::size_of::<SigSet>() as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigaction,
            &task_guard,
            &mut install_frame,
        )
    });
    assert_eq_test!(install_frame.rax(), 0, "SIGINT install failed");

    // Raised directly; this is what `kill()` would leave pending.
    let _ = task::task_signal_raise(&*task_guard, sig_bit(SIGINT));

    // The IRQ-exit path resolves the task from PCR.current_task.
    make_task_current(task_id);

    let stack_top = process_vm_get_stack_top(pid.process().expect("a live process"));
    let original_rip = 0x5500_2222;
    let original_rsp = stack_top.wrapping_sub(0x200);
    let mut frame = user_irq_frame(original_rip, original_rsp);

    let frame_ptr = &mut *frame as *mut slopos_ostd::irq::interrupt_frame::InterruptFrame;
    let _ = with_user_process_context(pid, || deliver_pending_signal_on_irq_exit(frame_ptr));
    park_bootstrap_on_current_cpu();

    assert_eq_test!(
        frame.rip,
        action.sa_handler,
        "IRQ-exit RIP not redirected to handler"
    );
    assert_eq_test!(frame.rdi, SIGINT as u64, "signum not in RDI");
    assert_eq_test!(frame.rsi, 0, "RSI not zeroed");
    assert_eq_test!(frame.rdx, 0, "RDX not zeroed");

    // The restorer word sits at RSP and the `SignalFrame` at RSP + 8; what
    // follows is the delivery path's own business, so the expectation comes
    // from its arithmetic rather than a restated layout.
    let expected_frame_addr = crate::syscall::signal::sigframe_base_for_stack_top(original_rsp);
    assert_eq_test!(frame.rsp, expected_frame_addr, "handler RSP mismatch");
    assert_eq_test!(
        (frame.rsp + 8) % 16,
        0,
        "the handler must enter with rsp % 16 == 8 per SysV"
    );
    assert_test!(
        original_rsp.wrapping_sub(frame.rsp) >= crate::syscall::signal::SIGFRAME_TOTAL,
        "the pushed frame must leave room for every record it holds"
    );

    let restorer_on_stack: u64 = match user_copy_in(pid, frame.rsp) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(
        restorer_on_stack,
        action.sa_restorer,
        "restorer not on stack"
    );

    let sigframe_addr = frame.rsp.wrapping_add(8);
    let sigframe: SignalFrame = match user_copy_in(pid, sigframe_addr) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(sigframe.rip, original_rip, "saved RIP mismatch");
    assert_eq_test!(sigframe.rsp, original_rsp, "saved RSP mismatch");
    assert_eq_test!(sigframe.signum, SIGINT as u64, "signum mismatch in frame");

    let blocked = task_guard.signal_pending();
    assert_eq_test!(blocked, 0, "pending SIGINT bit should be cleared");

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_signal_delivery_on_irq_exit_kernel_frame_untouched() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    let _ = task::task_signal_raise(&*task_guard, sig_bit(SIGINT));
    make_task_current(task_id);

    let original_rip = 0xFFFF_8000_0001_0000;
    let original_rsp = 0xFFFF_8000_0002_0000;
    let mut frame = user_irq_frame(original_rip, original_rsp);
    // Kernel-mode return: CS RPL 0.
    frame.cs = 0x08;
    frame.ss = 0x10;

    let frame_ptr = &mut *frame as *mut slopos_ostd::irq::interrupt_frame::InterruptFrame;
    deliver_pending_signal_on_irq_exit(frame_ptr);
    park_bootstrap_on_current_cpu();

    assert_eq_test!(
        frame.rip,
        original_rip,
        "kernel-mode frame RIP must be untouched"
    );
    assert_eq_test!(
        frame.rsp,
        original_rsp,
        "kernel-mode frame RSP must be untouched"
    );
    assert_eq_test!(
        task_guard.signal_pending() & sig_bit(SIGINT),
        sig_bit(SIGINT),
        "pending SIGINT must remain when frame is kernel-mode"
    );

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_signal_delivery_on_irq_exit_copy_failure_rearms() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let page = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    let action = UserSigaction {
        sa_handler: 0x4100_0000,
        sa_flags: 0,
        sa_restorer: 0x4200_0000,
        sa_mask: 0,
    };
    assert_test!(
        user_copy_out(pid, page, &action),
        "failed to write SIGINT action"
    );
    let mut install_frame = zero_frame();
    install_frame.regs_mut().rdi = SIGINT as u64;
    install_frame.regs_mut().rsi = page;
    install_frame.regs_mut().rdx = 0;
    install_frame.regs_mut().r10 = core::mem::size_of::<SigSet>() as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigaction,
            &task_guard,
            &mut install_frame,
        )
    });
    assert_eq_test!(install_frame.rax(), 0, "SIGINT install failed");

    let _ = task::task_signal_raise(&*task_guard, sig_bit(SIGINT));
    make_task_current(task_id);

    let original_rip = 0x5500_3333;
    let original_rsp = 0x0000_3000_0000_0000; // valid user range, unmapped
    let mut frame = user_irq_frame(original_rip, original_rsp);

    let frame_ptr = &mut *frame as *mut slopos_ostd::irq::interrupt_frame::InterruptFrame;
    let _ = with_user_process_context(pid, || deliver_pending_signal_on_irq_exit(frame_ptr));
    park_bootstrap_on_current_cpu();

    assert_eq_test!(
        frame.rip,
        original_rip,
        "frame RIP must be untouched on copy failure"
    );
    assert_eq_test!(
        frame.rsp,
        original_rsp,
        "frame RSP must be untouched on copy failure"
    );
    assert_eq_test!(
        task_guard.signal_pending() & sig_bit(SIGINT),
        sig_bit(SIGINT),
        "pending SIGINT must be re-armed after copy_to_user failure"
    );

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_sigprocmask_block_then_unblock_delivery() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let page = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let set_addr = page;
    let old_addr = page + 128;
    let act_addr = page + 256;

    let action = UserSigaction {
        sa_handler: 0x4003_0000,
        sa_flags: 0,
        sa_restorer: 0x4004_0000,
        sa_mask: 0,
    };
    assert_test!(
        user_copy_out(pid, act_addr, &action),
        "failed to write action"
    );

    let mut install_frame = zero_frame_boxed();
    install_frame.regs_mut().rdi = SIGUSR1 as u64;
    install_frame.regs_mut().rsi = act_addr;
    install_frame.regs_mut().rdx = 0;
    install_frame.regs_mut().r10 = core::mem::size_of::<SigSet>() as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigaction,
            &task_guard,
            &mut *install_frame,
        )
    });
    assert_eq_test!(install_frame.rax(), 0, "sigaction install failed");

    let block_set: SigSet = sig_bit(SIGUSR1);
    assert_test!(
        user_copy_out(pid, set_addr, &block_set),
        "failed to write block set"
    );

    let mut block_frame = zero_frame_boxed();
    block_frame.regs_mut().rdi = SIG_SETMASK as u64;
    block_frame.regs_mut().rsi = set_addr;
    block_frame.regs_mut().rdx = old_addr;
    block_frame.regs_mut().r10 = core::mem::size_of::<SigSet>() as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigprocmask,
            &task_guard,
            &mut *block_frame,
        )
    });
    assert_eq_test!(block_frame.rax(), 0, "rt_sigprocmask(SIG_SETMASK) failed");

    let mut kill_frame = zero_frame_boxed();
    kill_frame.regs_mut().rdi = task_id as u64;
    kill_frame.regs_mut().rsi = SIGUSR1 as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &task_guard, &mut *kill_frame)
    });
    assert_eq_test!(kill_frame.rax(), 0, "kill(SIGUSR1) failed");

    let stack_top = process_vm_get_stack_top(pid.process().expect("a live process"));
    let mut user_frame = zero_frame_boxed();
    user_frame.regs_mut().rip = 0x6000_1111;
    user_frame.regs_mut().rsp = stack_top.wrapping_sub(0x200);
    deliver_pending_signal_as_current(task_id, pid, &user_frame);
    assert_eq_test!(
        user_frame.rip(),
        0x6000_1111,
        "blocked signal should not be delivered"
    );

    let mut unblock_frame = zero_frame_boxed();
    unblock_frame.regs_mut().rdi = SIG_UNBLOCK as u64;
    unblock_frame.regs_mut().rsi = set_addr;
    unblock_frame.regs_mut().rdx = 0;
    unblock_frame.regs_mut().r10 = core::mem::size_of::<SigSet>() as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigprocmask,
            &task_guard,
            &mut *unblock_frame,
        )
    });
    assert_eq_test!(unblock_frame.rax(), 0, "rt_sigprocmask(SIG_UNBLOCK) failed");

    deliver_pending_signal_as_current(task_id, pid, &user_frame);
    assert_eq_test!(
        user_frame.rip(),
        action.sa_handler,
        "unblocked pending signal was not delivered"
    );

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_sigchld_and_wait_interaction() -> TestResult {
    // SIGCHLD's default is Ignore, so an unblocked default-disposition parent
    // never accumulates the bit; one that blocked it (signalfd) must still pend.
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent");
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID, "task_fork failed");
    task_set_state(child_id, TaskStatus::Blocked);

    assert_test!(task_terminate(child_id), "failed to terminate child");

    let pending = parent_guard.signal_pending();
    assert_eq_test!(
        pending & sig_bit(SIGCHLD),
        0,
        "default-ignored SIGCHLD must be dropped at send, not pend"
    );

    parent_guard.set_signal_blocked(sig_bit(SIGCHLD));

    let child2_id = task_fork(&parent_guard, None);
    assert_test!(child2_id != INVALID_TASK_ID, "second task_fork failed");
    task_set_state(child2_id, TaskStatus::Blocked);

    assert_test!(
        task_terminate(child2_id),
        "failed to terminate second child"
    );

    let pending = parent_guard.signal_pending();
    assert_test!(
        (pending & sig_bit(SIGCHLD)) != 0,
        "parent missing SIGCHLD pending bit after child exit (SIGCHLD blocked)"
    );

    task_terminate(parent_id);
    TestResult::Pass
}

pub fn test_arch_prctl_set_get_fs_roundtrip() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let out_addr = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    let expected_fs = 0x0000_4000_5678_9000u64;
    let mut set_frame = zero_frame();
    set_frame.regs_mut().rdi = ARCH_SET_FS;
    set_frame.regs_mut().rsi = expected_fs;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_arch_prctl, &task_guard, &mut set_frame)
    });
    assert_eq_test!(set_frame.rax(), 0, "ARCH_SET_FS failed");

    let mut get_frame = zero_frame();
    get_frame.regs_mut().rdi = ARCH_GET_FS;
    get_frame.regs_mut().rsi = out_addr;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_arch_prctl, &task_guard, &mut get_frame)
    });
    assert_eq_test!(get_frame.rax(), 0, "ARCH_GET_FS failed");

    let got_fs: u64 = match user_copy_in(pid, out_addr) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(got_fs, expected_fs, "ARCH_GET_FS returned wrong value");

    let child_no_settls = match task_clone(
        &task_guard,
        None,
        CLONE_VM | CLONE_SIGHAND | CLONE_THREAD,
        0,
        0,
        0,
        0,
    ) {
        Ok(id) => id,
        Err(_) => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let child_guard = assert_some!(
        task_find_by_id(child_no_settls),
        "clone child lookup failed"
    );
    assert_eq_test!(
        child_guard.fs_base(),
        expected_fs,
        "clone without CLONE_SETTLS must inherit FS base"
    );

    task_terminate(child_no_settls);
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_pipe_write_read_basic() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    let payload = b"hello";
    let written = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(
        written as usize,
        payload.len(),
        "write returned wrong count"
    );

    let mut out = [0u8; 16];
    let nread = file_read_fd(
        pid,
        read_fd,
        &mut KernelIoBuf::new(&mut out[..payload.len()]),
    );
    assert_eq_test!(nread as usize, payload.len(), "read returned wrong count");
    assert_test!(&out[..payload.len()] == payload, "read payload mismatch");

    assert_eq_test!(file_close_fd(pid, write_fd), 0, "close write failed");
    assert_eq_test!(file_close_fd(pid, read_fd), 0, "close read failed");
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_pipe_eof_returns_zero() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    let payload = b"data";
    let written = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write failed");

    assert_eq_test!(file_close_fd(pid, write_fd), 0, "close write failed");

    let mut out = [0u8; 16];
    let nread = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut out));
    assert_eq_test!(nread as usize, payload.len(), "first read wrong count");
    assert_test!(
        &out[..payload.len()] == payload,
        "first read payload mismatch"
    );

    let eof = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut out));
    assert_eq_test!(eof, 0, "EOF read should return 0, not -1");

    assert_eq_test!(file_close_fd(pid, read_fd), 0, "close read failed");
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_pipe_broken_pipe() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    assert_eq_test!(file_close_fd(pid, read_fd), 0, "close read failed");

    let payload = b"orphan";
    let result = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(result, -32, "write to broken pipe should return EPIPE(-32)");

    assert_eq_test!(file_close_fd(pid, write_fd), 0, "close write failed");
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_pipe_multi_write_read() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    let a = b"aaa";
    let b = b"bbb";
    let w1 = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(a));
    assert_eq_test!(w1 as usize, a.len(), "first write failed");

    let w2 = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(b));
    assert_eq_test!(w2 as usize, b.len(), "second write failed");

    let mut out = [0u8; 16];
    let nread = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut out));
    assert_eq_test!(nread as usize, 6, "read should return all 6 bytes");
    assert_test!(&out[..6] == b"aaabbb", "accumulated data mismatch");

    assert_eq_test!(file_close_fd(pid, write_fd), 0, "close write failed");
    assert_eq_test!(file_close_fd(pid, read_fd), 0, "close read failed");
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_pipe_partial_read() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    let mut payload = [0u8; 100];
    for i in 0..100 {
        payload[i] = i as u8;
    }
    let written = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(&payload));
    assert_eq_test!(written as usize, 100, "write 100 bytes failed");

    let mut buf1 = [0u8; 50];
    let r1 = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut buf1));
    assert_eq_test!(r1 as usize, 50, "first partial read wrong count");
    assert_test!(
        &buf1[..] == &payload[..50],
        "first partial read data mismatch"
    );

    let mut buf2 = [0u8; 50];
    let r2 = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut buf2));
    assert_eq_test!(r2 as usize, 50, "second partial read wrong count");
    assert_test!(
        &buf2[..] == &payload[50..100],
        "second partial read data mismatch"
    );

    assert_eq_test!(file_close_fd(pid, write_fd), 0, "close write failed");
    assert_eq_test!(file_close_fd(pid, read_fd), 0, "close read failed");
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_pipe_buffer_full() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create (nonblock) failed"
    );

    let chunk = [0xABu8; 512];
    let mut total_written: usize = 0;
    for _ in 0..8 {
        let w = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(&chunk));
        assert_test!(w > 0, "write chunk failed while filling buffer");
        total_written += w as usize;
    }
    assert_eq_test!(total_written, 4096, "did not fill pipe buffer to 4096");

    let extra = [0xCDu8; 1];
    let over = file_write_fd(pid, write_fd, &mut KernelIoBufRef::new(&extra));
    assert_eq_test!(over, -11, "write to full pipe should return EAGAIN (-11)");

    let mut drain: KBox<[u8; 4096]> = KBox::zeroed().expect("alloc");
    let drained = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut *drain));
    assert_eq_test!(drained as usize, 4096, "drain read wrong count");

    let mut one = [0u8; 1];
    let empty_read = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut one));
    assert_eq_test!(
        empty_read,
        -11,
        "read from empty nonblock pipe should return EAGAIN (-11)"
    );

    assert_eq_test!(file_close_fd(pid, write_fd), 0, "close write failed");
    assert_eq_test!(file_close_fd(pid, read_fd), 0, "close read failed");
    task_terminate(task_id);
    TestResult::Pass
}

/// Exiting destroys the task's file table, so a peer reader observes EOF.
pub fn test_exit_current_task_releases_pipe_refs() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t1 = create_test_user_task();
    let t2 = create_test_user_task();
    assert_test!(
        t1 != INVALID_TASK_ID && t2 != INVALID_TASK_ID,
        "failed to create tasks"
    );

    let p1_guard = assert_some!(task_find_by_id(t1), "task1 lookup failed");
    let p2_guard = assert_some!(task_find_by_id(t2), "task2 lookup failed");

    let Some(pid1) = p1_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let Some(pid2) = p2_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid1, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    fileio_destroy_table_for_process(pid2.handle().expect("a user process"));
    assert_eq_test!(
        fileio_clone_table_for_process(pid1, pid2.handle().expect("a user process")),
        0,
        "file table clone failed"
    );

    assert_eq_test!(file_close_fd(pid2, write_fd), 0, "pid2 close write failed");

    // Current, so `task_terminate` takes the current-task cleanup path.
    make_task_current(t1);
    assert_test!(task::task_terminate(t1), "current-task terminate failed");
    park_bootstrap_on_current_cpu();

    let mut one = [0u8; 1];
    let r = file_read_fd(pid2, read_fd, &mut KernelIoBuf::new(&mut one));
    assert_eq_test!(r, 0, "reader should observe EOF after current task exit");

    assert_eq_test!(file_close_fd(pid2, read_fd), 0, "pid2 close read failed");
    task_terminate(t2);
    TestResult::Pass
}

/// Only exec strips close-on-exec descriptors, not fork (POSIX).
pub fn test_fork_clone_keeps_cloexec_fds() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t1 = create_test_user_task();
    let t2 = create_test_user_task();
    assert_test!(
        t1 != INVALID_TASK_ID && t2 != INVALID_TASK_ID,
        "failed to create tasks"
    );

    let p1_guard = assert_some!(task_find_by_id(t1), "task1 lookup failed");
    let p2_guard = assert_some!(task_find_by_id(t2), "task2 lookup failed");

    let Some(pid1) = p1_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let Some(pid2) = p2_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid1, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );
    assert_eq_test!(
        file_fcntl_fd(pid1, write_fd, F_SETFD, FD_CLOEXEC),
        0,
        "set cloexec failed"
    );

    fileio_destroy_table_for_process(pid2.handle().expect("a user process"));
    assert_eq_test!(
        fileio_clone_table_for_process(pid1, pid2.handle().expect("a user process")),
        0,
        "fork clone failed"
    );
    assert_eq_test!(
        file_close_fd(pid2, write_fd),
        0,
        "fork clone must keep cloexec descriptors"
    );
    assert_eq_test!(file_close_fd(pid2, read_fd), 0, "pid2 close read failed");

    assert_eq_test!(file_close_fd(pid1, write_fd), 0, "pid1 close write failed");
    assert_eq_test!(file_close_fd(pid1, read_fd), 0, "pid1 close read failed");
    task_terminate(t1);
    task_terminate(t2);
    TestResult::Pass
}

/// A SlopRing fd is process-private, so a fork-style clone leaves it behind.
/// The pipe fd beside it is the control: it must still be inherited, proving
/// the clone ran rather than failing wholesale.
pub fn test_ring_fd_not_inherited_by_fork() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t1 = create_test_user_task();
    let t2 = create_test_user_task();
    assert_test!(
        t1 != INVALID_TASK_ID && t2 != INVALID_TASK_ID,
        "failed to create tasks"
    );

    let p1_guard = assert_some!(task_find_by_id(t1), "task1 lookup failed");
    let p2_guard = assert_some!(task_find_by_id(t2), "task2 lookup failed");
    let Some(pid1) = p1_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let Some(pid2) = p2_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid1, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    let ring_fd = slopos_ring::ring_setup(pid1, 4, |_| Ok(()));
    assert_test!(ring_fd >= 0, "ring_setup failed: {}", ring_fd);

    fileio_destroy_table_for_process(pid2.handle().expect("a user process"));
    assert_eq_test!(
        fileio_clone_table_for_process(pid1, pid2.handle().expect("a user process")),
        0,
        "fork clone failed"
    );

    assert_test!(
        fileio_get_open_file_handle(pid2, ring_fd).is_none(),
        "fork must not carry the ring fd into the child"
    );
    assert_test!(
        fileio_get_open_file_handle(pid2, read_fd).is_some(),
        "fork must still inherit ordinary descriptors"
    );

    let _ = file_close_fd(pid2, read_fd);
    let _ = file_close_fd(pid2, write_fd);
    assert_eq_test!(file_close_fd(pid1, ring_fd), 0, "pid1 close ring failed");
    assert_eq_test!(file_close_fd(pid1, write_fd), 0, "pid1 close write failed");
    assert_eq_test!(file_close_fd(pid1, read_fd), 0, "pid1 close read failed");
    task_terminate(t1);
    task_terminate(t2);
    TestResult::Pass
}

/// The ring's user mapping does not survive an image replacement, so neither
/// does the descriptor naming it.
pub fn test_ring_fd_closed_on_exec() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t = create_test_user_task();
    assert_test!(t != INVALID_TASK_ID, "failed to create task");
    let p_guard = assert_some!(task_find_by_id(t), "task lookup failed");
    let Some(pid) = p_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let ring_fd = slopos_ring::ring_setup(pid, 4, |_| Ok(()));
    assert_test!(ring_fd >= 0, "ring_setup failed: {}", ring_fd);
    assert_test!(
        fileio_get_open_file_handle(pid, ring_fd).is_some(),
        "ring fd absent right after setup"
    );

    fileio_close_on_exec(pid);

    assert_test!(
        fileio_get_open_file_handle(pid, ring_fd).is_none(),
        "exec must tear the ring fd down"
    );
    assert_test!(
        fileio_get_open_file_handle(pid, 1).is_some(),
        "exec must keep descriptors without FD_CLOEXEC"
    );

    task_terminate(t);
    TestResult::Pass
}

pub fn test_spawn_empty_table_unless_actions() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t = create_test_user_task();
    assert_test!(t != INVALID_TASK_ID, "failed to create task");
    let p_guard = assert_some!(task_find_by_id(t), "task lookup failed");
    let Some(pid) = p_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    fileio_destroy_table_for_process(pid.handle().expect("a user process"));
    assert_eq_test!(
        fileio_create_empty_table_for_process(pid.handle().expect("a user process")),
        0,
        "create empty failed"
    );

    assert_test!(file_close_fd(pid, 0) != 0, "fd 0 should be absent");
    assert_test!(file_close_fd(pid, 1) != 0, "fd 1 should be absent");
    assert_test!(file_close_fd(pid, 2) != 0, "fd 2 should be absent");

    task_terminate(t);
    TestResult::Pass
}

pub fn test_spawn_clone_fd_shares_backing() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t1 = create_test_user_task();
    let t2 = create_test_user_task();
    assert_test!(
        t1 != INVALID_TASK_ID && t2 != INVALID_TASK_ID,
        "failed to create tasks"
    );
    let p1_guard = assert_some!(task_find_by_id(t1), "task1 lookup failed");
    let p2_guard = assert_some!(task_find_by_id(t2), "task2 lookup failed");
    let Some(pid1) = p1_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let Some(pid2) = p2_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid1, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    fileio_destroy_table_for_process(pid2.handle().expect("a user process"));
    assert_eq_test!(
        fileio_create_empty_table_for_process(pid2.handle().expect("a user process")),
        0,
        "create empty failed"
    );
    let actions = [FdAction::Clone {
        src_fd: write_fd,
        target_fd: 1,
    }];
    assert_test!(
        apply_fd_actions(pid1, pid2, &actions).is_ok(),
        "clone action failed"
    );

    assert_eq_test!(file_close_fd(pid1, write_fd), 0, "pid1 close write failed");
    let mut one = [0u8; 1];
    let r = file_read_fd(pid1, read_fd, &mut KernelIoBuf::new(&mut one));
    assert_test!(
        r != 0,
        "reader must not see EOF while child holds a write end"
    );

    assert_eq_test!(file_close_fd(pid2, 1), 0, "pid2 close write failed");
    let r2 = file_read_fd(pid1, read_fd, &mut KernelIoBuf::new(&mut one));
    assert_eq_test!(r2, 0, "reader should see EOF after every write end closes");

    assert_eq_test!(file_close_fd(pid1, read_fd), 0, "pid1 close read failed");
    task_terminate(t1);
    task_terminate(t2);
    TestResult::Pass
}

/// A failed spawn file action's errno reaches the spawner unchanged.
pub fn test_spawn_fd_action_reports_its_own_errno() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t1 = create_test_user_task();
    let t2 = create_test_user_task();
    assert_test!(
        t1 != INVALID_TASK_ID && t2 != INVALID_TASK_ID,
        "failed to create tasks"
    );
    let p1_guard = assert_some!(task_find_by_id(t1), "task1 lookup failed");
    let p2_guard = assert_some!(task_find_by_id(t2), "task2 lookup failed");
    let (Some(parent), Some(child)) = (
        p1_guard.process().as_deref().and_then(FdTable::of),
        p2_guard.process().as_deref().and_then(FdTable::of),
    ) else {
        return fail!("a task has no descriptor table");
    };
    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(parent, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    let past_the_table = [FdAction::Clone {
        src_fd: write_fd,
        target_fd: i32::MAX,
    }];
    let past = apply_fd_actions(parent, child, &past_the_table);
    fileio_destroy_table_for_process(child.handle().expect("a user process"));
    let into_nothing = [FdAction::Clone {
        src_fd: write_fd,
        target_fd: 1,
    }];
    let gone = apply_fd_actions(parent, child, &into_nothing);

    let _ = file_close_fd(parent, read_fd);
    let _ = file_close_fd(parent, write_fd);
    task_terminate(t1);
    task_terminate(t2);
    assert_eq_test!(
        past,
        Err(slopos_abi::Errno::EBADF),
        "a target past the table"
    );
    assert_eq_test!(gone, Err(slopos_abi::Errno::ESRCH), "a child with no table");
    TestResult::Pass
}

pub fn test_spawn_transfer_fd_moves() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t1 = create_test_user_task();
    let t2 = create_test_user_task();
    assert_test!(
        t1 != INVALID_TASK_ID && t2 != INVALID_TASK_ID,
        "failed to create tasks"
    );
    let p1_guard = assert_some!(task_find_by_id(t1), "task1 lookup failed");
    let p2_guard = assert_some!(task_find_by_id(t2), "task2 lookup failed");
    let Some(pid1) = p1_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let Some(pid2) = p2_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid1, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    fileio_destroy_table_for_process(pid2.handle().expect("a user process"));
    assert_eq_test!(
        fileio_create_empty_table_for_process(pid2.handle().expect("a user process")),
        0,
        "create empty failed"
    );
    let actions = [FdAction::Transfer {
        src_fd: write_fd,
        target_fd: 3,
    }];
    assert_test!(
        apply_fd_actions(pid1, pid2, &actions).is_ok(),
        "transfer action failed"
    );

    assert_test!(
        file_close_fd(pid1, write_fd) != 0,
        "parent slot must be emptied by transfer"
    );
    assert_eq_test!(
        file_close_fd(pid2, 3),
        0,
        "child must hold the transferred fd"
    );

    assert_eq_test!(file_close_fd(pid1, read_fd), 0, "pid1 close read failed");
    task_terminate(t1);
    task_terminate(t2);
    TestResult::Pass
}

pub fn test_spawn_actions_all_or_nothing() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t1 = create_test_user_task();
    let t2 = create_test_user_task();
    assert_test!(
        t1 != INVALID_TASK_ID && t2 != INVALID_TASK_ID,
        "failed to create tasks"
    );
    let p1_guard = assert_some!(task_find_by_id(t1), "task1 lookup failed");
    let p2_guard = assert_some!(task_find_by_id(t2), "task2 lookup failed");
    let Some(pid1) = p1_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let Some(pid2) = p2_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid1, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    fileio_destroy_table_for_process(pid2.handle().expect("a user process"));
    assert_eq_test!(
        fileio_create_empty_table_for_process(pid2.handle().expect("a user process")),
        0,
        "create empty failed"
    );

    // fd 99 is out of range.
    let actions = [
        FdAction::Transfer {
            src_fd: write_fd,
            target_fd: 0,
        },
        FdAction::Clone {
            src_fd: 99,
            target_fd: 1,
        },
    ];
    assert_test!(
        apply_fd_actions(pid1, pid2, &actions).is_err(),
        "a bad src fd must abort the action list"
    );

    // The aborted spawn tears the child table down.
    fileio_destroy_table_for_process(pid2.handle().expect("a user process"));
    let mut one = [0u8; 1];
    let r = file_read_fd(pid1, read_fd, &mut KernelIoBuf::new(&mut one));
    assert_test!(r != 0, "parent write end must survive the aborted transfer");
    assert_eq_test!(
        file_close_fd(pid1, write_fd),
        0,
        "parent slot must still hold the transferred-then-aborted fd"
    );

    assert_eq_test!(file_close_fd(pid1, read_fd), 0, "pid1 close read failed");
    task_terminate(t1);
    task_terminate(t2);
    TestResult::Pass
}

/// The spawn ABI reads `SpawnAttrs` by pointer (arg4). A bad pointer is EFAULT
/// before exec; a valid one reaches exec and reports the real load error.
pub fn test_spawn_path_rejects_bad_attrs() -> TestResult {
    use crate::syscall::handlers::syscall_spawn_path;
    use slopos_abi::spawn::SpawnAttrs;

    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let user_page = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let path = b"/bin/noent";
    assert_test!(
        user_copy_out(pid, user_page, path),
        "failed to write path into user memory"
    );
    let attrs = SpawnAttrs::new(slopos_abi::task::TaskPriority::Normal.as_u8(), 0);
    let attrs_addr = user_page + 512;
    assert_test!(
        user_copy_out(pid, attrs_addr, &attrs),
        "failed to write attrs into user memory"
    );

    let mut frame_bad = zero_frame();
    frame_bad.regs_mut().rdi = user_page; // path_ptr
    frame_bad.regs_mut().rsi = path.len() as u64; // path_len
    frame_bad.regs_mut().rdx = 0; // argv_ptr
    frame_bad.regs_mut().r10 = 0; // argc
    frame_bad.regs_mut().r8 = 0xDEAD_BEEF_CAFE_BABEu64; // attrs_ptr (garbage)
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_spawn_path, &task_guard, &mut frame_bad)
    });
    assert_eq_test!(
        frame_bad.rax(),
        slopos_abi::Errno::EFAULT.as_u64(),
        "garbage attrs pointer must return EFAULT"
    );

    let mut frame_ok = zero_frame();
    frame_ok.regs_mut().rdi = user_page;
    frame_ok.regs_mut().rsi = path.len() as u64;
    frame_ok.regs_mut().rdx = 0;
    frame_ok.regs_mut().r10 = 0;
    frame_ok.regs_mut().r8 = attrs_addr;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_spawn_path, &task_guard, &mut frame_ok)
    });
    let exec_no_entry = slopos_abi::Errno::ENOENT.raw() as u64;
    assert_eq_test!(
        frame_ok.rax(),
        exec_no_entry,
        "valid attrs with missing binary must reach exec and return NoEntry"
    );

    task_terminate(task_id);
    TestResult::Pass
}

/// A spawn request cannot name its own privileges. The calling task holds
/// `CAP_UNIVERSAL`, what any spawned program holds, which is the principal
/// under test.
pub fn test_spawn_path_rejects_privileged_flags() -> TestResult {
    use crate::syscall::handlers::syscall_spawn_path;
    use slopos_abi::spawn::SpawnAttrs;
    use slopos_abi::task::{SPAWN_RESERVED, TASK_FLAG_NEW_PGRP, TASK_FLAG_NO_PREEMPT};

    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let user_page = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    // A path that fails at VFS open, so no case can create a live task.
    let path = b"/bin/noent";
    assert_test!(
        user_copy_out(pid, user_page, path),
        "failed to write path into user memory"
    );
    let attrs_addr = user_page + 512;

    const NO_CONTEXT: u64 = u64::MAX;
    let spawn_with = |attrs: SpawnAttrs| -> u64 {
        if !user_copy_out(pid, attrs_addr, &attrs) {
            return NO_CONTEXT;
        }
        let mut frame = zero_frame();
        frame.regs_mut().rdi = user_page;
        frame.regs_mut().rsi = path.len() as u64;
        frame.regs_mut().rdx = 0;
        frame.regs_mut().r10 = 0;
        frame.regs_mut().r8 = attrs_addr;
        with_user_process_context(pid, || {
            crate::syscall::dispatch::dispatch_handler(syscall_spawn_path, &task_guard, &mut frame)
        })
        .map(|_| frame.rax())
        .unwrap_or(NO_CONTEXT)
    };
    let spawn = |priority: u8, flags: u16| spawn_with(SpawnAttrs::new(priority, flags));

    let eperm = slopos_abi::Errno::EPERM.as_u64();
    let einval = slopos_abi::Errno::EINVAL.as_u64();
    const NORMAL: u8 = 2;

    assert_eq_test!(
        spawn(NORMAL, TASK_FLAG_NO_PREEMPT),
        eperm,
        "spawning with NO_PREEMPT must be EPERM — it wedges a CPU"
    );

    // An undefined bit asks for nothing that exists.
    for bit in (0..16).map(|shift| 1u16 << shift) {
        if SPAWN_RESERVED & bit == 0 {
            continue;
        }
        let got = spawn(NORMAL, bit);
        if got != einval {
            klog_info!("reserved spawn flag {:#x} answered {:#x}", bit, got);
            task_terminate(task_id);
            return TestResult::Fail;
        }
    }
    assert_eq_test!(
        spawn(NORMAL, slopos_abi::task::TASK_FLAG_KERNEL_MODE),
        einval,
        "KERNEL_MODE must be diagnosed as EINVAL, not mislabelled NoMem"
    );
    // Ordering is a disclosure boundary: an EPERM would tell a prober that a
    // reserved bit means something.
    assert_eq_test!(
        spawn(
            NORMAL,
            (1 << SPAWN_RESERVED.trailing_zeros()) | TASK_FLAG_NO_PREEMPT
        ),
        einval,
        "a reserved bit must be answered before a privileged one"
    );

    assert_eq_test!(
        spawn(0, TASK_FLAG_USER_MODE),
        eperm,
        "High without SchedHigh must be EPERM"
    );
    assert_eq_test!(
        spawn(1, TASK_FLAG_USER_MODE),
        einval,
        "KernelIo must be EINVAL"
    );
    assert_eq_test!(spawn(4, TASK_FLAG_USER_MODE), einval, "Idle must be EINVAL");
    assert_eq_test!(
        spawn(5, TASK_FLAG_USER_MODE),
        einval,
        "an out-of-range tier must be EINVAL"
    );

    // Control: without it the table above would pass against a handler that
    // refused everything.
    assert_eq_test!(
        spawn(NORMAL, TASK_FLAG_USER_MODE | TASK_FLAG_NEW_PGRP),
        (-2i32) as u64,
        "user-settable flags must pass validation and reach exec"
    );

    task_terminate(task_id);
    TestResult::Pass
}

/// Without the caller-versus-target relation check, a `NO_PREEMPT` spinner
/// pinned per CPU wedges the machine. Sharing an address space is the boundary
/// — a sibling can already run code inside the target.
pub fn test_set_cpu_affinity_rejects_other_process() -> TestResult {
    use crate::syscall::handlers::{syscall_sched_getaffinity, syscall_sched_setaffinity};

    let _fixture = KernelTestScope::enter();

    let caller_id = create_test_user_task();
    assert_test!(caller_id != INVALID_TASK_ID, "failed to create caller task");
    let target_id = create_test_user_task();
    assert_test!(target_id != INVALID_TASK_ID, "failed to create target task");

    let caller = assert_some!(task_find_by_id(caller_id), "caller lookup failed");
    let target = assert_some!(task_find_by_id(target_id), "target lookup failed");
    assert_test!(
        caller.process_id != target.process_id,
        "the two fixture tasks must be in different processes"
    );

    let Some(caller_table) = caller.process().as_deref().and_then(FdTable::of) else {
        return TestResult::Fail;
    };
    let Some(mask_addr) = map_user_rw_page(caller_table) else {
        return TestResult::Fail;
    };
    let wrote =
        with_user_process_context(caller_table, || match UserPtr::<u32>::try_new(mask_addr) {
            Ok(ptr) => copy_to_user(ptr, &0x2u32).is_ok(),
            Err(_) => false,
        });
    if wrote != Some(true) {
        return TestResult::Fail;
    }

    let before = target.cpu_affinity();
    let eperm = slopos_abi::Errno::EPERM.as_u64();
    let mask_len = size_of::<u32>() as u64;

    // One frame, reused: a frame per case would put four live at once and push
    // this past the 2 KiB stack-frame ceiling.
    let mut frame = zero_frame();
    let mut call = |handler: crate::syscall::common::SyscallHandler, pid: u64| -> u64 {
        frame = zero_frame();
        frame.regs_mut().rdi = pid;
        frame.regs_mut().rsi = mask_len;
        frame.regs_mut().rdx = mask_addr;
        with_user_process_context(caller_table, || {
            crate::syscall::dispatch::dispatch_handler(handler, &caller, &mut frame);
        });
        frame.rax()
    };

    assert_eq_test!(
        call(syscall_sched_setaffinity, target_id as u64),
        eperm,
        "pinning another process's task must be EPERM"
    );
    assert_eq_test!(
        target.cpu_affinity(),
        before,
        "a refused sched_setaffinity must not have stamped the mask"
    );
    assert_eq_test!(
        call(syscall_sched_getaffinity, target_id as u64),
        eperm,
        "reading another process's affinity must be EPERM"
    );

    // Self still works, so this is a relation check and not a blanket refusal.
    assert_eq_test!(
        call(syscall_sched_setaffinity, 0),
        0,
        "pinning the caller's own task must work"
    );
    assert_eq_test!(
        caller.cpu_affinity(),
        0x2,
        "the caller's own affinity mask must have been stamped"
    );

    task_terminate(target_id);
    task_terminate(caller_id);
    TestResult::Pass
}

pub fn test_execve_resets_caught_signals_keeps_ignored() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t = create_test_user_task();
    assert_test!(t != INVALID_TASK_ID, "failed to create task");
    let p_guard = assert_some!(task_find_by_id(t), "task lookup failed");

    // SIGINT caught (custom handler), SIGTSTP ignored, SIGTERM default.
    p_guard.set_signal_action(
        (SIGINT - 1) as usize,
        SignalAction {
            handler: 0x4100_0000,
            mask: 0,
            flags: 0,
            restorer: 0,
        },
    );
    p_guard.set_signal_action(
        (SIGTSTP - 1) as usize,
        SignalAction {
            handler: SIG_IGN,
            mask: 0,
            flags: 0,
            restorer: 0,
        },
    );
    p_guard.set_signal_action((SIGTERM - 1) as usize, SignalAction::default());

    task::task_reset_caught_handlers(&p_guard);

    let ok = p_guard.signal_handler((SIGINT - 1) as usize) == Some(slopos_abi::signal::SIG_DFL)
        && p_guard.signal_handler((SIGTSTP - 1) as usize) == Some(SIG_IGN)
        && p_guard.signal_handler((SIGTERM - 1) as usize) == Some(slopos_abi::signal::SIG_DFL);

    task_terminate(t);
    if ok {
        TestResult::Pass
    } else {
        TestResult::Fail
    }
}

/// `sigdefault` (POSIX_SPAWN_SETSIGDEF) forces masked signals to SIG_DFL over
/// a caught handler or SIG_IGN.
pub fn test_sigdefault_forces_default_over_ignore() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let t = create_test_user_task();
    assert_test!(t != INVALID_TASK_ID, "failed to create task");
    let p_guard = assert_some!(task_find_by_id(t), "task lookup failed");

    p_guard.set_signal_action(
        (SIGINT - 1) as usize,
        SignalAction {
            handler: 0x4100_0000,
            mask: 0,
            flags: 0,
            restorer: 0,
        },
    );
    p_guard.set_signal_action(
        (SIGTSTP - 1) as usize,
        SignalAction {
            handler: SIG_IGN,
            mask: 0,
            flags: 0,
            restorer: 0,
        },
    );

    let mask = slopos_abi::signal::sig_bit(SIGINT) | slopos_abi::signal::sig_bit(SIGTSTP);
    task::task_default_signals_in_mask(&p_guard, mask);

    let ok = p_guard.signal_handler((SIGINT - 1) as usize) == Some(slopos_abi::signal::SIG_DFL)
        && p_guard.signal_handler((SIGTSTP - 1) as usize) == Some(slopos_abi::signal::SIG_DFL);

    task_terminate(t);
    if ok {
        TestResult::Pass
    } else {
        TestResult::Fail
    }
}

pub fn test_dev_tty_no_ctty_returns_enxio() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    assert_eq_test!(
        task_guard.controlling_tty(),
        None,
        "fresh task should have no controlling_tty"
    );

    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    make_task_current(task_id);
    let fd = file_open_for_process(pid, b"/dev/tty", O_RDONLY, &slopos_fs::vfs::Subject::KERNEL);
    park_bootstrap_on_current_cpu();

    assert_eq_test!(
        fd,
        -6,
        "open(/dev/tty) without ctty should return -6 (ENXIO)"
    );

    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_dev_tty_with_ctty_succeeds() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    let mut frame = zero_frame();
    frame.regs_mut().rdi = 0;
    frame.regs_mut().rsi = TIOCSCTTY;
    frame.regs_mut().rdx = 0;
    let _ = crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &task_guard, &mut frame);
    assert_eq_test!(frame.rax(), 0, "TIOCSCTTY should succeed");
    assert_eq_test!(
        task_guard.controlling_tty(),
        Some(TtyIndex(0)),
        "controlling_tty should be set after TIOCSCTTY"
    );

    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    make_task_current(task_id);
    let fd = file_open_for_process(pid, b"/dev/tty", O_RDONLY, &slopos_fs::vfs::Subject::KERNEL);
    park_bootstrap_on_current_cpu();

    assert_test!(fd >= 0, "open(/dev/tty) with ctty should succeed");

    if fd >= 0 {
        let _ = file_close_fd(pid, fd);
    }
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_setsid_then_dev_tty_returns_enxio() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent");
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");

    let mut frame = zero_frame();
    frame.regs_mut().rdi = 0;
    frame.regs_mut().rsi = TIOCSCTTY;
    frame.regs_mut().rdx = 0;
    let _ = crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &parent_guard, &mut frame);
    assert_eq_test!(frame.rax(), 0, "TIOCSCTTY should succeed");

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID, "failed to fork child");
    task_set_state(child_id, TaskStatus::Blocked);
    let child_guard = assert_some!(task_find_by_id(child_id), "child lookup failed");

    assert_eq_test!(
        child_guard.controlling_tty(),
        Some(TtyIndex(0)),
        "child should inherit controlling_tty from parent"
    );

    let mut setsid_frame = zero_frame();
    let _ =
        crate::syscall::dispatch::dispatch_handler(syscall_setsid, &child_guard, &mut setsid_frame);
    assert_eq_test!(
        child_guard.controlling_tty(),
        None,
        "setsid should clear controlling_tty"
    );

    let Some(child_pid) = child_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    make_task_current(child_id);
    let fd = file_open_for_process(
        child_pid,
        b"/dev/tty",
        O_RDONLY,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    park_bootstrap_on_current_cpu();

    assert_eq_test!(
        fd,
        -6,
        "open(/dev/tty) after setsid should return -6 (ENXIO)"
    );

    task_terminate(child_id);
    task_terminate(parent_id);
    TestResult::Pass
}

pub fn test_fork_child_inherits_dev_tty() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent");
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");

    let mut frame = zero_frame();
    frame.regs_mut().rdi = 0;
    frame.regs_mut().rsi = TIOCSCTTY;
    frame.regs_mut().rdx = 0;
    let _ = crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &parent_guard, &mut frame);
    assert_eq_test!(frame.rax(), 0, "TIOCSCTTY should succeed for parent");

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID, "failed to fork child");
    task_set_state(child_id, TaskStatus::Blocked);
    let child_guard = assert_some!(task_find_by_id(child_id), "child lookup failed");

    let parent_ctty = parent_guard.controlling_tty();
    let child_ctty = child_guard.controlling_tty();
    assert_eq_test!(
        parent_ctty,
        child_ctty,
        "child should inherit same controlling_tty as parent"
    );

    let Some(child_pid) = child_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    make_task_current(child_id);
    let fd = file_open_for_process(
        child_pid,
        b"/dev/tty",
        O_RDONLY,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    park_bootstrap_on_current_cpu();

    assert_test!(fd >= 0, "child open(/dev/tty) should succeed");

    if fd >= 0 {
        let _ = file_close_fd(child_pid, fd);
    }
    task_terminate(child_id);
    task_terminate(parent_id);
    TestResult::Pass
}

/// `vhangup` ends every process of the caller's session, so it takes
/// `ConsoleConfig`: without it the terminal is refused untouched, and the same
/// call from a holder hangs it up.
pub fn test_vhangup_needs_console_config() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let plain_id = create_test_user_task();
    let holder_id = create_test_user_task_holding(CAP_UNIVERSAL | Capability::ConsoleConfig.bit());
    let outcome = vhangup_body(plain_id, holder_id);
    for id in [plain_id, holder_id] {
        if id != INVALID_TASK_ID {
            task_terminate(id);
        }
    }
    return match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    };

    fn vhangup_body(plain_id: u32, holder_id: u32) -> Result<(), &'static str> {
        let plain = task_find_by_id(plain_id).ok_or("failed to create the plain task")?;
        let holder = task_find_by_id(holder_id).ok_or("failed to create the holder")?;
        let table_of = |task: &slopos_sched::task::TaskRef| {
            task.process()
                .as_deref()
                .and_then(FdTable::of)
                .ok_or("a user task has no fd table")
        };
        let (plain_table, holder_table) = (table_of(&plain)?, table_of(&holder)?);
        let master_fd = file_open_for_process(
            plain_table,
            b"/dev/ptmx",
            O_RDONLY,
            &slopos_fs::vfs::Subject::KERNEL,
        );
        if master_fd < 0 {
            return Err("ptmx open failed");
        }
        let Some(tty) = slopos_fs::fileio::file_get_tty_index(plain_table, master_fd) else {
            let _ = file_close_fd(plain_table, master_fd);
            return Err("the ptmx descriptor names no terminal");
        };
        plain.set_controlling_tty(Some(tty));
        holder.set_controlling_tty(Some(tty));
        let refused = dispatch_gated(&plain, plain_table, SYSCALL_VHANGUP, [0; 4]);
        let hung_up = dispatch_gated(&holder, holder_table, SYSCALL_VHANGUP, [0; 4]);
        let _ = file_close_fd(plain_table, master_fd);
        if refused != Some(slopos_abi::Errno::EPERM.as_u64()) {
            return Err("a task without ConsoleConfig hung up its terminal");
        }
        if hung_up != Some(0) {
            return Err("a ConsoleConfig holder could not hang up its terminal");
        }
        Ok(())
    }
}

/// A jobserver client trusts an inherited descriptor only after `fstat`
/// says it is a FIFO.
pub fn test_fstat_on_a_pipe_reports_a_fifo() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );
    for fd in [read_fd, write_fd] {
        let mut st = slopos_abi::fs::UserFsStat::default();
        assert_eq_test!(
            slopos_fs::fileio::file_fstat_fd(pid, fd, &mut st),
            0,
            "fstat on a pipe end failed"
        );
        assert_eq_test!(
            st.st_mode & slopos_abi::fs::S_IFMT,
            slopos_abi::fs::S_IFIFO,
            "a pipe end must stat as a FIFO"
        );
        assert_eq_test!(st.st_size, 0, "an empty pipe has nothing buffered");
    }
    let _ = file_close_fd(pid, write_fd);
    let _ = file_close_fd(pid, read_fd);
    task_terminate(task_id);
    TestResult::Pass
}

/// `F_DUPFD_CLOEXEC` is what `OwnedFd::try_clone` issues, so a jobserver
/// client's private copy of the token pipe has to arrive close-on-exec.
pub fn test_dupfd_cloexec_sets_the_flag_on_the_new_number() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    let floor = 12;
    let dup_fd = file_fcntl_fd(pid, read_fd, slopos_abi::syscall::F_DUPFD_CLOEXEC, floor);
    assert_test!(
        dup_fd >= floor as i64,
        "F_DUPFD_CLOEXEC must honour the floor"
    );
    assert_eq_test!(
        file_fcntl_fd(pid, dup_fd as i32, slopos_abi::syscall::F_GETFD, 0),
        FD_CLOEXEC as i64,
        "the new number must be close-on-exec"
    );
    assert_eq_test!(
        file_fcntl_fd(pid, read_fd, slopos_abi::syscall::F_GETFD, 0),
        0,
        "the source must keep its own flag"
    );
    let plain = file_fcntl_fd(pid, read_fd, slopos_abi::syscall::F_DUPFD, floor);
    assert_test!(plain >= floor as i64, "F_DUPFD must honour the floor");
    assert_eq_test!(
        file_fcntl_fd(pid, plain as i32, slopos_abi::syscall::F_GETFD, 0),
        0,
        "F_DUPFD starts the new number clear"
    );
    let _ = file_close_fd(pid, plain as i32);
    let _ = file_close_fd(pid, dup_fd as i32);
    let _ = file_close_fd(pid, write_fd);
    let _ = file_close_fd(pid, read_fd);
    task_terminate(task_id);
    TestResult::Pass
}

/// cloexec is per-fd-entry, not a property of the open file, so dup must not
/// copy it.
pub fn test_dup_does_not_copy_cloexec() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    assert_eq_test!(
        file_fcntl_fd(pid, write_fd, F_SETFD, FD_CLOEXEC),
        0,
        "set cloexec failed"
    );

    let dup_fd = file_dup_fd(pid, write_fd);
    assert_test!(dup_fd >= 0, "dup failed");

    assert_eq_test!(
        file_fcntl_fd(pid, write_fd, slopos_abi::syscall::F_GETFD, 0),
        FD_CLOEXEC as i64,
        "source fd must retain cloexec"
    );
    assert_eq_test!(
        file_fcntl_fd(pid, dup_fd, slopos_abi::syscall::F_GETFD, 0),
        0,
        "dup fd must NOT inherit cloexec"
    );

    let target = 20;
    assert_eq_test!(
        file_dup3_fd(pid, read_fd, target, FD_CLOEXEC as u32),
        target,
        "dup3 failed"
    );
    assert_eq_test!(
        file_fcntl_fd(pid, target, slopos_abi::syscall::F_GETFD, 0),
        FD_CLOEXEC as i64,
        "dup3 with O_CLOEXEC must set cloexec on the new fd"
    );
    assert_eq_test!(
        file_fcntl_fd(pid, read_fd, slopos_abi::syscall::F_GETFD, 0),
        0,
        "dup3 must not touch the source cloexec"
    );

    let _ = file_close_fd(pid, dup_fd);
    let _ = file_close_fd(pid, target);
    let _ = file_close_fd(pid, write_fd);
    let _ = file_close_fd(pid, read_fd);
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_close_twice_is_safe() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, 0, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    assert_eq_test!(
        file_close_fd(pid, write_fd),
        0,
        "first close should succeed"
    );
    assert_test!(
        file_close_fd(pid, write_fd) != 0,
        "second close of the same fd must fail (EBADF), not double-teardown"
    );

    let _ = file_close_fd(pid, read_fd);
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_close_while_dup_keeps_object_alive() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut read_fd = -1;
    let mut write_fd = -1;
    assert_eq_test!(
        file_pipe_create(pid, O_NONBLOCK as u32, &mut read_fd, &mut write_fd),
        0,
        "pipe create failed"
    );

    let write_dup = file_dup_fd(pid, write_fd);
    assert_test!(write_dup >= 0, "dup of write end failed");

    assert_eq_test!(
        file_close_fd(pid, write_fd),
        0,
        "close one write alias failed"
    );
    let mut buf = [0u8; 4];
    let r = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut buf));
    assert_eq_test!(
        r,
        ERRNO_EAGAIN as isize,
        "reader must NOT see EOF while a write alias is still open"
    );

    assert_eq_test!(
        file_close_fd(pid, write_dup),
        0,
        "close last write alias failed"
    );
    let eof = file_read_fd(pid, read_fd, &mut KernelIoBuf::new(&mut buf));
    assert_eq_test!(
        eof,
        0,
        "reader must see EOF after the LAST write alias closes"
    );

    let _ = file_close_fd(pid, read_fd);
    task_terminate(task_id);
    TestResult::Pass
}

/// What an ioctl holds of its terminal keeps the slot from the next terminal
/// allocated once the descriptor is closed under it; a bare index does not.
pub fn test_tty_pin_keeps_its_slot_from_the_next_terminal() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let ptmx = || {
        file_open_for_process(
            pid,
            b"/dev/ptmx",
            O_RDONLY,
            &slopos_fs::vfs::Subject::KERNEL,
        )
    };
    let index_of = |fd| slopos_fs::fileio::file_get_tty_index(pid, fd);

    let first = ptmx();
    let bare = index_of(first);
    let _ = file_close_fd(pid, first);
    let reused = ptmx();
    let unpinned_slot_is_reused = bare.is_some() && index_of(reused) == bare;
    let _ = file_close_fd(pid, reused);

    let held = ptmx();
    let pinned = slopos_fs::fileio::file_pin_tty(pid, held);
    let _ = file_close_fd(pid, held);
    let next = ptmx();
    let next_index = index_of(next);
    let kept = pinned
        .as_ref()
        .is_some_and(|pinned| next_index.is_some() && next_index != Some(pinned.index()));
    let _ = file_close_fd(pid, next);
    drop(pinned);
    task_terminate(task_id);

    assert_test!(
        unpinned_slot_is_reused,
        "a closed master's slot was not the next one given out: the control is void"
    );
    assert_test!(kept, "a pinned terminal's slot went to the next terminal");
    TestResult::Pass
}

/// The backing clone minted for the attempt drops exactly once inside the
/// failed install, and the live tty survives untouched.
pub fn test_open_tty_fd_emfile_no_double_teardown() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    // A PTY master gives a real, independently-tracked tty index.
    let master_fd = file_open_for_process(
        pid,
        b"/dev/ptmx",
        O_RDONLY,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    assert_test!(master_fd >= 0, "ptmx open failed");
    let Some(master_tty) = slopos_fs::fileio::file_get_tty_index(pid, master_fd) else {
        let _ = file_close_fd(pid, master_fd);
        task_terminate(task_id);
        return TestResult::Fail;
    };

    // Fill the fd table so the next install hits EMFILE.
    loop {
        let fd = file_dup_fd(pid, master_fd);
        if fd < 0 {
            break;
        }
    }

    // fd aliases share one `OpenFile`, so the count is the fd-table owner plus
    // this probe.
    let probe_backing = match slopos_kernel_services::syscall_services::tty::open_tty(master_tty) {
        Ok(b) => b,
        Err(_) => {
            let _ = file_close_fd(pid, master_fd);
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let before = slopos_ostd::KArc::strong_count(&probe_backing);

    // Mirror the syscall caller: mint a backing, then attempt the open with a
    // full table.
    let mint = match slopos_kernel_services::syscall_services::tty::open_tty(master_tty) {
        Ok(b) => b,
        Err(_) => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let probe = file_open_tty_fd(pid, master_tty, 0, mint);
    assert_test!(probe < 0, "open should fail with a full fd table");

    let after = slopos_ostd::KArc::strong_count(&probe_backing);
    assert_eq_test!(
        after,
        before,
        "backing strong count must return to baseline after a failed open"
    );
    assert_test!(
        slopos_kernel_services::syscall_services::tty::open_tty(master_tty).is_ok(),
        "tty must still be open after the failed install"
    );

    drop(probe_backing);
    let _ = file_close_fd(pid, master_fd);
    task_terminate(task_id);
    TestResult::Pass
}

/// Only opening (cloning the backing) and closing (dropping a clone) may move
/// a terminal's open count.
pub fn test_tty_ioctl_never_changes_open_state() -> TestResult {
    use slopos_kernel_services::syscall_services::tty as ttysvc;

    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let Some(pid) = task_find_by_id(task_id)
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    let master_fd = file_open_for_process(
        pid,
        b"/dev/ptmx",
        O_RDONLY,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    assert_test!(master_fd >= 0, "ptmx open failed");
    let Some(master_tty) = slopos_fs::fileio::file_get_tty_index(pid, master_fd) else {
        task_terminate(task_id);
        return TestResult::Fail;
    };

    let probe = match ttysvc::open_tty(master_tty) {
        Ok(b) => b,
        Err(_) => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let baseline = slopos_ostd::KArc::strong_count(&probe);

    // The ioctl surface the syscall handler dispatches to.
    if let Ok(t) = ttysvc::get_termios(master_tty) {
        let _ = ttysvc::set_termios(master_tty, &t);
    }
    if let Ok(ws) = ttysvc::get_winsize(master_tty) {
        let _ = ttysvc::set_winsize(master_tty, &ws);
    }
    let _ = ttysvc::get_pty_number(master_tty);
    let _ = ttysvc::set_pty_lock(master_tty, true);
    let _ = ttysvc::get_pty_lock(master_tty);
    let _ = ttysvc::set_pty_lock(master_tty, false);
    let _ = ttysvc::set_packet_mode(master_tty, true);
    let _ = ttysvc::set_packet_mode(master_tty, false);
    let _ = ttysvc::set_exclusive(master_tty, true);
    let _ = ttysvc::get_exclusive(master_tty);
    let _ = ttysvc::set_exclusive(master_tty, false);
    let _ = ttysvc::bytes_available(master_tty);
    let _ = ttysvc::tcflush(master_tty, 2);

    assert_eq_test!(
        slopos_ostd::KArc::strong_count(&probe),
        baseline,
        "ioctls must not change the tty open state"
    );

    drop(probe);
    let _ = file_close_fd(pid, master_fd);
    task_terminate(task_id);
    TestResult::Pass
}

/// In-flight SCM_RIGHTS custody shares the sender's open-file description
/// rather than minting a second reference to the terminal.
pub fn test_scm_rights_tty_balanced() -> TestResult {
    use slopos_kernel_services::syscall_services::tty as ttysvc;
    use slopos_net::unix_socket;

    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let Some(pid) = task_find_by_id(task_id)
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    let Some(pair) = RawUnixPair::create() else {
        return fail!("could not create connected pair");
    };
    let (srv, cli) = (pair.server, pair.client);

    let master_fd = file_open_for_process(
        pid,
        b"/dev/ptmx",
        O_RDONLY,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    assert_test!(master_fd >= 0, "ptmx open failed");
    let Some(master_tty) = slopos_fs::fileio::file_get_tty_index(pid, master_fd) else {
        task_terminate(task_id);
        return TestResult::Fail;
    };
    let probe = match ttysvc::open_tty(master_tty) {
        Ok(b) => b,
        Err(_) => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let baseline = slopos_ostd::KArc::strong_count(&probe);

    let mut files: slopos_ostd::KVec<slopos_fs::LeafFileRef> =
        slopos_ostd::KVec::with_capacity(1).expect("files vec alloc");
    let alias = slopos_fs::fileio_clone_file_ref(pid, master_fd).expect("clone_file_ref failed");
    let _ = files.push(
        slopos_fs::LeafFileRef::try_new(alias)
            .ok()
            .expect("a memfd is a leaf"),
    );
    let n = unix_socket::unix_sendmsg(srv, b"T", &mut files, slopos_ostd::process::quota::root());
    assert_test!(n == 1, "sendmsg returned {}", n);
    assert_eq_test!(
        slopos_ostd::KArc::strong_count(&probe),
        baseline,
        "in-flight custody must not mint a shadow tty reference"
    );

    let mut buf = [0u8; 4];
    let mut out: slopos_ostd::KVec<slopos_fs::FileRef> =
        slopos_ostd::KVec::with_capacity(1).expect("out vec alloc");
    let (bytes_read, n_fds) = unix_socket::unix_recvmsg(cli, &mut buf, &mut out, 1);
    assert_eq_test!(bytes_read, 1, "recvmsg byte count");
    assert_eq_test!(n_fds, 1, "recvmsg must deliver the tty fd");
    let recv_fd = slopos_fs::fileio_install_file_ref(pid, out.pop().expect("delivered file"));
    assert_test!(recv_fd >= 0, "install failed");
    assert_eq_test!(
        slopos_fs::fileio::file_get_tty_index(pid, recv_fd),
        Some(master_tty),
        "received fd must reference the same terminal"
    );

    let _ = file_close_fd(pid, recv_fd);
    assert_eq_test!(
        slopos_ostd::KArc::strong_count(&probe),
        baseline,
        "receiver close must be balanced against the shared description"
    );
    assert_test!(
        ttysvc::open_tty(master_tty).is_ok(),
        "sender's tty must still be open after the receiver closes"
    );

    drop(probe);
    let _ = file_close_fd(pid, master_fd);
    task_terminate(task_id);
    TestResult::Pass
}

/// Synthetic seekable backing for [`test_dup_shares_offset`]: a 64-byte "file"
/// whose content at offset `o` is the byte `o`. No filesystem dependency — the
/// stest phase runs before any disk is mounted.
struct SeekProbeOps;

const SEEK_PROBE_SIZE: u64 = 64;

impl slopos_abi::FileOps for SeekProbeOps {
    fn kind(&self) -> slopos_abi::FileKind {
        slopos_abi::FileKind::Regular
    }

    fn read(
        &self,
        _handle: usize,
        buf: &mut dyn slopos_abi::io::IoBufWrite,
        offset: u64,
        _flags: u32,
    ) -> isize {
        let mut written = 0usize;
        while written < buf.len() && offset + (written as u64) < SEEK_PROBE_SIZE {
            let byte = [(offset + written as u64) as u8];
            if buf.copy_in(written, &byte).is_err() {
                break;
            }
            written += 1;
        }
        written as isize
    }

    fn write(
        &self,
        _handle: usize,
        buf: &dyn slopos_abi::io::IoBufRead,
        _offset: u64,
        _flags: u32,
    ) -> isize {
        buf.len() as isize
    }

    fn seekable(&self) -> bool {
        true
    }

    fn size(&self, _handle: usize) -> Option<u64> {
        Some(SEEK_PROBE_SIZE)
    }
}

static SEEK_PROBE_OPS: SeekProbeOps = SeekProbeOps;

/// dup'd fds share one open file description, so they share the file offset
/// (POSIX).
pub fn test_dup_shares_offset() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        pid,
        &SEEK_PROBE_OPS,
        0,
        None,
        slopos_fs::fileio::FdFlags::NONE,
    );
    assert_test!(fd >= 0, "synthetic open failed");

    let dup = file_dup_fd(pid, fd);
    assert_test!(dup >= 0, "dup failed");

    let mut first = [0u8; 4];
    let r = file_read_fd(pid, fd, &mut KernelIoBuf::new(&mut first));
    assert_eq_test!(r as usize, first.len(), "read via original failed");
    assert_test!(first == [0, 1, 2, 3], "content at offset 0 mismatch");

    let pos = file_seek_fd(pid, dup, 0, slopos_abi::syscall::SEEK_CUR as u32);
    assert_eq_test!(
        pos,
        first.len() as i64,
        "dup must observe the shared offset advanced by the original's read"
    );

    let mut second = [0u8; 4];
    let r = file_read_fd(pid, dup, &mut KernelIoBuf::new(&mut second));
    assert_eq_test!(r as usize, second.len(), "read via dup failed");
    assert_test!(second == [4, 5, 6, 7], "dup read must continue the offset");

    let rewound = file_seek_fd(pid, dup, 0, slopos_abi::syscall::SEEK_SET as u32);
    assert_eq_test!(rewound, 0, "seek to start via dup failed");
    let mut again = [0u8; 4];
    let r = file_read_fd(pid, fd, &mut KernelIoBuf::new(&mut again));
    assert_eq_test!(r as usize, again.len(), "read after dup-rewind failed");
    assert_test!(
        again == [0, 1, 2, 3],
        "original must observe the rewind done via the dup"
    );

    let _ = file_close_fd(pid, dup);
    let _ = file_close_fd(pid, fd);
    task_terminate(task_id);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_syscall_lookup_invalid_number,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_syscall_lookup_empty_slot, suite = syscall_valid);
slopos_testing::stest!(
    name = test_adopted_numbers_are_linux_numbers,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_syscall_lookup_valid, suite = syscall_valid);
slopos_testing::stest!(
    name = test_process_syscall_lookup_valid,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_io_syscall_lookup_valid, suite = syscall_valid);
slopos_testing::stest!(
    name = test_private_range_does_not_alias_linux,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_fork_kernel_task, suite = syscall_valid);
slopos_testing::stest!(name = test_fork_terminated_parent, suite = syscall_valid);
slopos_testing::stest!(name = test_fork_blocked_parent, suite = syscall_valid);
slopos_testing::stest!(name = test_fork_cleanup_on_failure, suite = syscall_valid);
slopos_testing::stest!(name = test_user_ptr_null, suite = syscall_valid);
slopos_testing::stest!(name = test_user_ptr_kernel_address, suite = syscall_valid);
slopos_testing::stest!(name = test_user_ptr_misaligned, suite = syscall_valid);
slopos_testing::stest!(
    name = test_user_ptr_overflow_boundary,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_brk_extreme_values, suite = syscall_valid);
slopos_testing::stest!(name = test_memfd_create_boundaries, suite = syscall_valid);
slopos_testing::stest!(
    name = test_terminate_already_terminated,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_operations_on_terminated_task,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_fork_memory_pressure, suite = syscall_valid);
slopos_testing::stest!(name = test_task_id_wraparound, suite = syscall_valid);
slopos_testing::stest!(
    name = test_clone_thread_tls_isolation,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_clone_then_fork_interaction,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_futex_wait_mismatch_and_wake_no_waiters,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_futex_lost_wakeup_regression,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_futex_contention_path_stability,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_signal_install_deliver_and_sigreturn,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_task_cwd_round_trips_through_the_cell,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_signal_delivery_on_irq_exit_dispatch,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_signal_delivery_on_irq_exit_kernel_frame_untouched,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_signal_delivery_on_irq_exit_copy_failure_rearms,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_sigprocmask_block_then_unblock_delivery,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_sigchld_and_wait_interaction,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_arch_prctl_set_get_fs_roundtrip,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_pipe_poll_eof_baseline, suite = syscall_valid);
slopos_testing::stest!(name = test_pipe_write_read_basic, suite = syscall_valid);
slopos_testing::stest!(name = test_pipe_eof_returns_zero, suite = syscall_valid);
slopos_testing::stest!(name = test_pipe_broken_pipe, suite = syscall_valid);
slopos_testing::stest!(name = test_pipe_multi_write_read, suite = syscall_valid);
slopos_testing::stest!(name = test_pipe_partial_read, suite = syscall_valid);
slopos_testing::stest!(name = test_pipe_buffer_full, suite = syscall_valid);
slopos_testing::stest!(
    name = test_exit_current_task_releases_pipe_refs,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_fork_clone_keeps_cloexec_fds,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_ring_fd_not_inherited_by_fork,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_ring_fd_closed_on_exec, suite = syscall_valid);
slopos_testing::stest!(
    name = test_spawn_empty_table_unless_actions,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_spawn_clone_fd_shares_backing,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_spawn_fd_action_reports_its_own_errno,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_spawn_transfer_fd_moves, suite = syscall_valid);
slopos_testing::stest!(
    name = test_spawn_actions_all_or_nothing,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_dup_does_not_copy_cloexec, suite = syscall_valid);
slopos_testing::stest!(
    name = test_dupfd_cloexec_sets_the_flag_on_the_new_number,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_fstat_on_a_pipe_reports_a_fifo,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_close_twice_is_safe, suite = syscall_valid);
slopos_testing::stest!(
    name = test_close_while_dup_keeps_object_alive,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_tty_pin_keeps_its_slot_from_the_next_terminal,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_open_tty_fd_emfile_no_double_teardown,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_tty_ioctl_never_changes_open_state,
    suite = syscall_valid
);
slopos_testing::stest!(name = test_scm_rights_tty_balanced, suite = unix_scm_rights);
slopos_testing::stest!(name = test_dup_shares_offset, suite = syscall_valid);
slopos_testing::stest!(
    name = test_process_group_session_syscalls_baseline,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_kill_process_group_semantics,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_process_group_object_fork_and_setsid_identity,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_process_group_slot_survives_republication,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_process_group_session_dag_lifetime,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_tiocsctty_session_leader_acquires_ctty,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_tiocsctty_non_leader_rejected,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_open_dev_tty_with_o_noctty_preserves_flag,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_setsid_child_preserves_parent_controlling_tty,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_hangup_clears_all_session_controlling_ttys,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_pts_open_acquires_controlling_tty_without_o_noctty,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_pts_open_with_o_noctty_skips_controlling_tty_acquire,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_tty_poll_after_close_reuse_no_crossobject,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_vm_mmap_munmap_stress_baseline,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_spawn_path_rejects_bad_attrs,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_execve_resets_caught_signals_keeps_ignored,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_sigdefault_forces_default_over_ignore,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_dev_tty_no_ctty_returns_enxio,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_dev_tty_with_ctty_succeeds,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_setsid_then_dev_tty_returns_enxio,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_fork_child_inherits_dev_tty,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_vhangup_needs_console_config,
    suite = syscall_valid
);

slopos_testing::stest!(
    name = test_unix_socket_send_recv_basic,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_unix_socket_poll_after_send,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_unix_socket_poll_before_send,
    suite = syscall_valid
);

fn unix_create_connected_pair(table: FdTable) -> Option<(i32, i32)> {
    use slopos_net::unix_socket;
    use slopos_net::unix_socket_file_ops::UNIX_SOCKET_FILE_OPS;

    slopos_fs::vfs::vfs_init_builtin_filesystems().ok()?;
    let path = b"/tmp/test-sock";
    let _ = slopos_fs::vfs::vfs_unlink(path);

    let srv_handle = unix_socket::unix_create()?;
    if unix_socket::unix_bind(
        srv_handle,
        path,
        b"/",
        0o777,
        &slopos_fs::vfs::Subject::KERNEL,
    ) != 0
    {
        unix_socket::unix_close(srv_handle);
        return None;
    }
    if unix_socket::unix_listen(srv_handle, 4, slopos_ostd::process::Identity::KERNEL) != 0 {
        unix_socket::unix_close(srv_handle);
        return None;
    }
    unix_socket::unix_set_nonblocking(srv_handle, true);

    let cli_handle = unix_socket::unix_create()?;
    let connected = unix_socket::unix_connect(
        cli_handle,
        path,
        b"/",
        &slopos_fs::vfs::Subject::KERNEL,
        slopos_ostd::process::Identity::KERNEL,
        slopos_ostd::process::AccountId::NONE,
    );
    let _ = slopos_fs::vfs::vfs_unlink(path);
    if connected != 0 {
        unix_socket::unix_close(cli_handle);
        unix_socket::unix_close(srv_handle);
        return None;
    }

    let accepted_handle = match unix_socket::unix_accept(srv_handle) {
        Ok(h) => h,
        Err(_) => {
            unix_socket::unix_close(cli_handle);
            unix_socket::unix_close(srv_handle);
            return None;
        }
    };

    let srv_backing = slopos_net::unix_socket_file_ops::unix_socket_backing(
        accepted_handle,
        slopos_ostd::process::quota::root(),
    )?;
    let srv_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        table,
        &UNIX_SOCKET_FILE_OPS,
        accepted_handle.as_usize(),
        Some(srv_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );
    let cli_backing = slopos_net::unix_socket_file_ops::unix_socket_backing(
        cli_handle,
        slopos_ostd::process::quota::root(),
    )?;
    let cli_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        table,
        &UNIX_SOCKET_FILE_OPS,
        cli_handle.as_usize(),
        Some(cli_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );

    unix_socket::unix_close(srv_handle);

    if srv_fd < 0 || cli_fd < 0 {
        return None;
    }
    Some((srv_fd, cli_fd))
}

pub fn test_unix_socket_send_recv_basic() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "task creation failed");
    let Some(pid) = task_find_by_id(task_id)
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => return TestResult::Fail,
    };

    let payload = b"hello";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write wrong count");

    let mut out = [0u8; 16];
    let nread = file_read_fd(
        pid,
        cli_fd,
        &mut KernelIoBuf::new(&mut out[..payload.len()]),
    );
    assert_eq_test!(nread as usize, payload.len(), "read wrong count");
    assert_test!(&out[..payload.len()] == payload, "payload mismatch");

    assert_eq_test!(file_close_fd(pid, srv_fd), 0);
    assert_eq_test!(file_close_fd(pid, cli_fd), 0);
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_unix_socket_poll_after_send() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "task creation failed");
    let Some(pid) = task_find_by_id(task_id)
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => return TestResult::Fail,
    };

    let revents_before = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!((revents_before & POLLIN) == 0, "readable before send");

    let payload = b"test";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write wrong count");

    let revents_after = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!((revents_after & POLLIN) != 0, "NOT readable after send");

    assert_eq_test!(file_close_fd(pid, srv_fd), 0);
    assert_eq_test!(file_close_fd(pid, cli_fd), 0);
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_unix_socket_poll_before_send() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "task creation failed");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    make_task_current(task_id);
    let _waiter = assert_some!(slopos_ostd::sync::PollWaiter::new(), "arm poll token");

    let reg = slopos_fs::fileio::file_poll_register_fd(pid, cli_fd, POLLIN);
    assert_test!(
        reg.registered,
        "register must succeed when current_task owns the FD"
    );

    let payload = b"wake";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write wrong count");

    let revents = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!(
        (revents & POLLIN) != 0,
        "NOT readable after send with waiter"
    );

    slopos_fs::fileio::file_poll_unregister_fd(&reg);

    let mut out = [0u8; 16];
    let nread = file_read_fd(
        pid,
        cli_fd,
        &mut KernelIoBuf::new(&mut out[..payload.len()]),
    );
    assert_eq_test!(nread as usize, payload.len(), "read wrong count");

    assert_eq_test!(file_close_fd(pid, srv_fd), 0);
    assert_eq_test!(file_close_fd(pid, cli_fd), 0);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

/// A wait path that already CAS'd the task to `Blocked` under a queue's
/// SpinLock must make a concurrent `sleep_current_task_ms` CAS fail.
pub fn test_sleep_ms_cas_overwrites_wakeup() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));

    // Tasks are `Blocked` at creation; publish Ready then Running.
    assert_test!(task_set_state(task_id, TaskStatus::Ready));
    assert_test!(task_set_state(task_id, TaskStatus::Running));
    let blocked_cas = task_set_state_from_with_reason(
        task_id,
        TaskStatus::Running,
        TaskStatus::Blocked,
        BlockReason::IoWait,
    );
    assert_test!(blocked_cas);

    // A racing `sleep_current_task_ms` would now try CAS(Running, Blocked).
    let result = task_set_state_from_with_reason(
        task_id,
        TaskStatus::Running,
        TaskStatus::Blocked,
        BlockReason::Sleep,
    );

    let state = Some(task_guard.status()).unwrap_or(TaskStatus::Terminated);
    assert_eq_test!(state, TaskStatus::Blocked, "state stays Blocked");
    assert_test!(
        !result,
        "CAS(Running, Blocked) should fail when task is already Blocked"
    );

    let _ = task_set_state(task_id, TaskStatus::Ready);
    task_terminate(task_id);
    TestResult::Pass
}

/// A stale blocker retrying `CAS(Running, Blocked)` after a wake must fail.
pub fn test_block_current_task_toctou_allows_reblock() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));

    assert_test!(task_set_state(task_id, TaskStatus::Ready));
    assert_test!(task_set_state(task_id, TaskStatus::Running));
    // The wait-queue protocol commits Blocked under the queue lock.
    let cas_block = task_try_transition_from(task_id, TaskStatus::Running, TaskStatus::Blocked);
    assert_test!(cas_block);
    let cas_wake = task_try_transition_from(task_id, TaskStatus::Blocked, TaskStatus::Ready);
    assert_test!(cas_wake);

    let result = task_try_transition_from(task_id, TaskStatus::Running, TaskStatus::Blocked);
    let state = Some(task_guard.status()).unwrap_or(TaskStatus::Terminated);
    assert_eq_test!(state, TaskStatus::Ready, "state should still be Ready");
    assert_test!(!result, "CAS(Running, Blocked) should fail from Ready");

    task_terminate(task_id);
    TestResult::Pass
}

/// A waiter CAS-flips Running → Blocked under the queue lock; a racing producer
/// observes that and flips it to Ready.
pub fn test_wq_wrong_order_wakeup_lost() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));
    // Stand in for a published-then-blocked task; wakes refuse a nascent one.
    assert!(
        slopos_sched::scheduler::clear_nascent_for_test(task_id),
        "fixture task was not nascent"
    );

    assert_test!(task_set_state(task_id, TaskStatus::Ready));
    assert_test!(task_set_state(task_id, TaskStatus::Running));

    let cas_block = task_try_transition_from(task_id, TaskStatus::Running, TaskStatus::Blocked);
    assert_test!(cas_block);

    let result = unblock_task(&task_guard);
    assert_test!(result, "unblock_task should succeed from Blocked");

    let state = Some(task_guard.status()).unwrap_or(TaskStatus::Terminated);
    assert_eq_test!(
        state,
        TaskStatus::Ready,
        "wakeup transitions Blocked → Ready"
    );

    task_terminate(task_id);
    TestResult::Pass
}

/// `unblock_task` against a still-`Running` task — the producer's `wake_one`
/// beat the consumer into the queue lock — is a benign no-op.
pub fn test_wq_correct_order_wakeup_preserved() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));

    assert_test!(task_set_state(task_id, TaskStatus::Ready));
    assert_test!(task_set_state(task_id, TaskStatus::Running));

    let result = unblock_task(&task_guard);
    assert_test!(result, "unblock_task on Running task is a no-op");

    let state = Some(task_guard.status()).unwrap_or(TaskStatus::Terminated);
    assert_eq_test!(state, TaskStatus::Running, "state stays Running");

    task_terminate(task_id);
    TestResult::Pass
}

/// The wait-queue protocol relies on this asymmetry to detect a wake that
/// already won the race and skip the CAS that would re-sleep the task.
pub fn test_try_transition_from_rejects_wrong_state() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID);
    let task_guard = assert_some!(task_find_by_id(task_id));

    // Ready: a wake has already transitioned the task off Running.
    assert_test!(task_set_state(task_id, TaskStatus::Ready));

    let result = task_try_transition_from(task_id, TaskStatus::Running, TaskStatus::Blocked);
    assert_test!(
        !result,
        "try_transition_from(Running, Blocked) should fail from Ready"
    );

    assert_test!(task_set_state(task_id, TaskStatus::Running));
    let result2 = task_try_transition_from(task_id, TaskStatus::Running, TaskStatus::Blocked);
    assert_test!(
        result2,
        "try_transition_from(Running, Blocked) succeeds from Running"
    );
    let state2 = Some(task_guard.status()).unwrap_or(TaskStatus::Terminated);
    assert_eq_test!(state2, TaskStatus::Blocked, "state should be Blocked");

    task_terminate(task_id);
    TestResult::Pass
}

/// Exercises [`TaskState`]'s fused (status, reason, epoch) atomic directly.
pub fn test_task_state_fused_cas() -> TestResult {
    use slopos_sched::task_state::TaskState;

    let s = TaskState::invalid();
    s.force_set(TaskStatus::Running, BlockReason::None);
    let before = s.snapshot();
    assert_eq_test!(before.status, TaskStatus::Running);
    assert_eq_test!(before.reason, BlockReason::None);

    let r = s.try_transition(
        TaskStatus::Running,
        TaskStatus::Blocked,
        BlockReason::FutexWait,
    );
    let after = match r {
        Ok(view) => view,
        Err(_) => return TestResult::Fail,
    };
    assert_eq_test!(after.status, TaskStatus::Blocked);
    assert_eq_test!(after.reason, BlockReason::FutexWait);
    assert_test!(after.epoch != before.epoch, "epoch must advance");

    let err = s
        .try_transition(TaskStatus::Running, TaskStatus::Ready, BlockReason::None)
        .expect_err("wrong-expected CAS must fail");
    assert_eq_test!(err.status, TaskStatus::Blocked, "view returned on Err");

    let pre_bump = s.snapshot();
    s.bump_epoch();
    let post_bump = s.snapshot();
    assert_eq_test!(post_bump.status, pre_bump.status, "bump preserves status");
    assert_eq_test!(post_bump.reason, pre_bump.reason, "bump preserves reason");
    assert_test!(post_bump.epoch != pre_bump.epoch, "bump advances epoch");

    // Every defined pair, so the bit-field maxima on both axes are covered.
    let statuses = [
        TaskStatus::Invalid,
        TaskStatus::Ready,
        TaskStatus::Running,
        TaskStatus::Blocked,
        TaskStatus::Terminated,
    ];
    for st in statuses {
        for rn in BlockReason::ALL {
            s.force_set(st, rn);
            let v = s.snapshot();
            assert_eq_test!(v.status, st, "status roundtrip");
            assert_eq_test!(v.reason, rn, "reason roundtrip");
        }
    }

    // The u32::MAX → 0 wrap uses the same `wrapping_add(1)` as every other
    // increment, so 16 bumps mod 2^32 cover it.
    s.force_set(TaskStatus::Ready, BlockReason::None);
    let e0 = s.snapshot().epoch;
    for _ in 0..16 {
        s.bump_epoch();
    }
    let e1 = s.snapshot().epoch;
    assert_eq_test!(
        e1.wrapping_sub(e0),
        16,
        "16 bumps must advance epoch by 16 (mod 2^32)"
    );
    assert_eq_test!(
        s.snapshot().status,
        TaskStatus::Ready,
        "status preserved across bumps"
    );

    TestResult::Pass
}

/// The full kernel poll path end to end: WQ registration, readiness check,
/// `block_current_task_with_timeout`, and wakeup via `unix_send`.
pub fn test_unix_socket_poll_syscall_e2e() -> TestResult {
    use crate::syscall::fs::syscall_poll;
    use slopos_abi::syscall::UserPollFd;

    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task ptr");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let upage = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Skipped;
        }
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    let payload = b"e2e-test";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write failed");

    let pfd = UserPollFd {
        fd: cli_fd,
        events: POLLIN,
        revents: 0,
    };
    assert_test!(user_copy_out(pid, upage, &pfd), "copy pollfd to user");

    let mut frame = zero_frame_boxed();
    frame.regs_mut().rdi = upage; // pollfd array pointer
    frame.regs_mut().rsi = 1; // nfds
    frame.regs_mut().rdx = 5000; // timeout_ms; irrelevant, data is ready

    assert_test!(
        (file_poll_fd(pid, cli_fd, POLLIN) & POLLIN) != 0,
        "the fd must already be readable on entry, or a ready return says nothing"
    );
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_poll, &task_guard, &mut *frame)
    });

    assert_eq_test!(frame.rax(), 1, "poll should report 1 ready fd");

    let result_pfd = assert_some!(
        user_copy_in::<UserPollFd>(pid, upage),
        "poll must write revents back"
    );
    assert_test!(
        (result_pfd.revents & POLLIN) != 0,
        "poll should set POLLIN on readable socket"
    );

    let mut out = [0u8; 16];
    let _ = file_read_fd(
        pid,
        cli_fd,
        &mut KernelIoBuf::new(&mut out[..payload.len()]),
    );

    let pfd_empty = UserPollFd {
        fd: cli_fd,
        events: POLLIN,
        revents: 0,
    };
    assert_test!(user_copy_out(pid, upage, &pfd_empty), "copy empty pollfd");

    const POLL_TIMEOUT_MS: u64 = 100;
    let mut frame2 = zero_frame_boxed();
    frame2.regs_mut().rdi = upage;
    frame2.regs_mut().rsi = 1;
    frame2.regs_mut().rdx = POLL_TIMEOUT_MS;

    let start2 = slopos_kernel_services::platform::get_time_ms();
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_poll, &task_guard, &mut *frame2)
    });
    let elapsed2 = slopos_kernel_services::platform::get_time_ms().wrapping_sub(start2);

    assert_eq_test!(frame2.rax(), 0, "poll with no data should timeout");
    assert_test!(
        elapsed2 >= POLL_TIMEOUT_MS,
        "poll returned {} ms into a {} ms timeout",
        elapsed2,
        POLL_TIMEOUT_MS
    );

    let payload2 = b"OutputInfo-sim";
    let written2 = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload2));
    assert_eq_test!(written2 as usize, payload2.len(), "write2 failed");

    let pfd3 = UserPollFd {
        fd: cli_fd,
        events: POLLIN,
        revents: 0,
    };
    assert_test!(user_copy_out(pid, upage, &pfd3), "copy pollfd3");

    let mut frame3 = zero_frame_boxed();
    frame3.regs_mut().rdi = upage;
    frame3.regs_mut().rsi = 1;
    frame3.regs_mut().rdx = 10_000; // 10s timeout (mimics compositor wait_recv)

    assert_test!(
        (file_poll_fd(pid, cli_fd, POLLIN) & POLLIN) != 0,
        "the fd must already be readable on entry, or a ready return says nothing"
    );
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_poll, &task_guard, &mut *frame3)
    });

    assert_eq_test!(
        frame3.rax(),
        1,
        "poll with pre-buffered data must take the ready branch, not the timeout one \
         (compositor handshake pattern)"
    );

    file_close_fd(pid, srv_fd);
    file_close_fd(pid, cli_fd);
    task_terminate(task_id);
    TestResult::Pass
}

/// Catches an accept/send path that fails to make data visible to the client's
/// readiness check.
pub fn test_compositor_handshake_listen_accept_send_poll() -> TestResult {
    use slopos_net::unix_socket;
    use slopos_net::unix_socket_file_ops::UNIX_SOCKET_FILE_OPS;

    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let Some(pid) = task_find_by_id(task_id)
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    assert_test!(
        slopos_fs::vfs::vfs_init_builtin_filesystems().is_ok(),
        "mount the builtin filesystems"
    );
    let path = b"/tmp/compositor-handshake";
    let _ = slopos_fs::vfs::vfs_unlink(path);

    let listen_handle = unix_socket::unix_create().expect("listen socket create");
    assert_eq_test!(
        unix_socket::unix_bind(
            listen_handle,
            path,
            b"/",
            0o777,
            &slopos_fs::vfs::Subject::KERNEL
        ),
        0,
        "bind"
    );
    assert_eq_test!(
        unix_socket::unix_listen(listen_handle, 4, slopos_ostd::process::Identity::KERNEL),
        0,
        "listen"
    );
    unix_socket::unix_set_nonblocking(listen_handle, true);

    // Connect lands in the backlog; nothing has accepted yet.
    let cli_handle = unix_socket::unix_create().expect("client socket create");
    let rc = unix_socket::unix_connect(
        cli_handle,
        path,
        b"/",
        &slopos_fs::vfs::Subject::KERNEL,
        slopos_ostd::process::Identity::KERNEL,
        slopos_ostd::process::AccountId::NONE,
    );
    let _ = slopos_fs::vfs::vfs_unlink(path);
    assert_eq_test!(rc, 0, "connect");

    let cli_backing = slopos_net::unix_socket_file_ops::unix_socket_backing(
        cli_handle,
        slopos_ostd::process::quota::root(),
    )
    .expect("cli backing alloc");
    let cli_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        pid,
        &UNIX_SOCKET_FILE_OPS,
        cli_handle.as_usize(),
        Some(cli_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );
    assert_test!(cli_fd >= 0, "cli fd open");

    let revents0 = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!(
        (revents0 & POLLIN) == 0,
        "client should have no data before server accept+send"
    );

    let accepted_handle = unix_socket::unix_accept(listen_handle).expect("accept");

    let srv_backing = slopos_net::unix_socket_file_ops::unix_socket_backing(
        accepted_handle,
        slopos_ostd::process::quota::root(),
    )
    .expect("srv backing alloc");
    let srv_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        pid,
        &UNIX_SOCKET_FILE_OPS,
        accepted_handle.as_usize(),
        Some(srv_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );
    assert_test!(srv_fd >= 0, "srv fd open");

    // 16 bytes, the size of the compositor's `OutputInfo`.
    let payload = b"OutputInfo-simul";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "server write failed");

    let revents1 = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!(
        (revents1 & POLLIN) != 0,
        "client poll must see POLLIN after server send"
    );

    let mut out = [0u8; 32];
    let nread = file_read_fd(
        pid,
        cli_fd,
        &mut KernelIoBuf::new(&mut out[..payload.len()]),
    );
    assert_eq_test!(nread as usize, payload.len(), "read count");
    assert_test!(&out[..payload.len()] == payload, "payload mismatch");

    file_close_fd(pid, srv_fd);
    file_close_fd(pid, cli_fd);
    unix_socket::unix_close(listen_handle);
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_unix_send_wakes_blocked_poll_waiter() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    // Dispatch sets the task Running, the precondition for the Running →
    // Blocked CAS.
    make_task_current(task_id);
    let _waiter = assert_some!(slopos_ostd::sync::PollWaiter::new(), "arm poll token");

    // Register before checking readiness; that ordering is the whole point.
    let reg = slopos_fs::fileio::file_poll_register_fd(pid, cli_fd, POLLIN);
    assert_test!(reg.registered, "STEP1: register");
    let revents = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!((revents & POLLIN) == 0, "STEP1: no data before write");

    let cas_block = task_try_transition_from(task_id, TaskStatus::Running, TaskStatus::Blocked);
    assert_test!(cas_block, "STEP2: Running → Blocked");

    let payload = b"wake-test";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "STEP3: write");

    let state_after = Some(task_guard.status()).unwrap_or(TaskStatus::Terminated);
    assert_eq_test!(state_after, TaskStatus::Ready, "STEP4: Blocked → Ready");

    let revents_after = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!((revents_after & POLLIN) != 0, "STEP4: POLLIN");

    slopos_fs::fileio::file_poll_unregister_fd(&reg);
    file_close_fd(pid, srv_fd);
    file_close_fd(pid, cli_fd);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

fn socket_handle_for_fd(table: FdTable, fd: i32) -> Option<slopos_net::unix_socket::SocketHandle> {
    let (kind, raw, _mode) = fileio_get_open_file_handle(table, fd)?;
    (kind == slopos_abi::file_ops::FileKind::Socket)
        .then(|| slopos_net::unix_socket::SocketHandle::from_usize(raw))
}

/// Demonstrates the check-first-register-second race: the write publishes to a
/// queue nobody is on, so no `unblock_task` can run.
pub fn test_poll_fused_gap_demonstrates_race() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    let cli_handle = assert_some!(
        socket_handle_for_fd(pid, cli_fd),
        "client fd does not name a socket"
    );

    // `enqueue_current` operates on PCR.current_task, and registration needs a
    // live poll token.
    make_task_current(task_id);
    let _waiter = assert_some!(slopos_ostd::sync::PollWaiter::new(), "arm poll token");

    // Commit Blocked without first registering — the broken ordering.
    let cas_block = task_try_transition_from(task_id, TaskStatus::Running, TaskStatus::Blocked);
    assert_test!(cas_block, "STEP1: Running → Blocked");

    let revents = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!((revents & POLLIN) == 0, "no data yet");

    assert_eq_test!(
        slopos_net::unix_socket::unix_poll_waiter_count(cli_handle),
        0,
        "STEP2: nothing may be on the queue the write is about to publish to"
    );

    let payload = b"race-demo";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write");

    // Registering now is too late: the publish it needed has already happened.
    let reg = slopos_fs::fileio::file_poll_register_fd(pid, cli_fd, POLLIN);
    assert_test!(reg.registered, "STEP3: late registration");

    let _ = task_set_state(task_id, TaskStatus::Ready);
    slopos_fs::fileio::file_poll_unregister_fd(&reg);
    file_close_fd(pid, srv_fd);
    file_close_fd(pid, cli_fd);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

pub fn test_poll_fused_register_first_catches_wakeup() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    make_task_current(task_id);
    let _waiter = assert_some!(slopos_ostd::sync::PollWaiter::new(), "arm poll token");

    let cli_handle = assert_some!(
        socket_handle_for_fd(pid, cli_fd),
        "client fd does not name a socket"
    );
    let waiters_before = slopos_net::unix_socket::unix_poll_waiter_count(cli_handle);
    let reg = slopos_fs::fileio::file_poll_register_fd(pid, cli_fd, POLLIN);
    assert_test!(reg.registered, "register");
    assert_eq_test!(
        slopos_net::unix_socket::unix_poll_waiter_count(cli_handle),
        waiters_before + 1,
        "the waiter must be on the queue before the write publishes to it"
    );

    let cas_block = task_try_transition_from(task_id, TaskStatus::Running, TaskStatus::Blocked);
    assert_test!(cas_block, "Running → Blocked");

    let payload = b"race-fix";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write");

    let state = Some(task_guard.status()).unwrap_or(TaskStatus::Terminated);
    assert_eq_test!(state, TaskStatus::Ready, "wakeup preserved — Ready");

    let revents = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!((revents & POLLIN) != 0, "POLLIN");

    slopos_fs::fileio::file_poll_unregister_fd(&reg);
    file_close_fd(pid, srv_fd);
    file_close_fd(pid, cli_fd);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_sleep_ms_cas_overwrites_wakeup,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_block_current_task_toctou_allows_reblock,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_wq_wrong_order_wakeup_lost,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_wq_correct_order_wakeup_preserved,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_try_transition_from_rejects_wrong_state,
    suite = poll_wakeup_race
);
slopos_testing::stest!(name = test_task_state_fused_cas, suite = poll_wakeup_race);
slopos_testing::stest!(
    name = test_unix_socket_poll_syscall_e2e,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_compositor_handshake_listen_accept_send_poll,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_unix_send_wakes_blocked_poll_waiter,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_poll_fused_gap_demonstrates_race,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_poll_fused_register_first_catches_wakeup,
    suite = poll_wakeup_race
);

/// The register-then-block window: a wake aimed at a *registered but still
/// `Running`* waiter must survive to the block.
///
/// This is the gap `PollWaiter` exists to close, and the one the pre-fix tree
/// lost. Registration is correct here — the waiter is on the queue before the
/// write — but `poll` registers on N fds and only afterwards parks, so the
/// wake lands while the task is `Running`, where `wake_blocked_task` finds a
/// non-`Blocked` target and returns having done nothing.
///
/// Without the token this test fails at STEP3: the task parks and sleeps out
/// its budget with data waiting.
pub fn test_poll_wake_survives_register_to_block_gap() -> TestResult {
    use slopos_ostd::sync::PollWaiter;

    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    make_task_current(task_id);

    let waiter = assert_some!(PollWaiter::new(), "STEP1: claim the poll token");

    let reg = slopos_fs::fileio::file_poll_register_fd(pid, cli_fd, POLLIN);
    assert_test!(reg.registered, "STEP2: registered before the write");
    assert_test!(!task_guard.poll_pending(), "no wake has been delivered yet");

    assert_eq_test!(
        task_guard.status(),
        TaskStatus::Running,
        "the waiter has not parked yet"
    );
    let payload = b"gap-wake";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write");

    assert_test!(
        task_guard.poll_pending(),
        "STEP3: the wake must be recorded on the token, not dropped"
    );

    waiter.block(100);
    assert_eq_test!(
        task_guard.status(),
        TaskStatus::Running,
        "STEP4: block consumed the token instead of sleeping"
    );
    assert_test!(
        !task_guard.poll_pending(),
        "the token is consumed, not merely observed"
    );

    let revents = file_poll_fd(pid, cli_fd, POLLIN);
    assert_test!((revents & POLLIN) != 0, "POLLIN after the re-scan");

    drop(waiter);
    assert_test!(
        !task_guard.poll_armed(),
        "dropping the waiter disarms the token"
    );

    slopos_fs::fileio::file_poll_unregister_fd(&reg);
    file_close_fd(pid, srv_fd);
    file_close_fd(pid, cli_fd);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

/// A second `PollWaiter` cannot exist while the first is live, and the slot is
/// returned when it drops.
///
/// The single-slot invariant is what keeps a nested poll from sharing one
/// token with its parent — where the inner wait would consume a wake the outer
/// one is owed.
pub fn test_poll_waiter_slot_is_exclusive() -> TestResult {
    use slopos_ostd::sync::PollWaiter;

    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    make_task_current(task_id);

    assert_test!(!task_guard.poll_armed(), "slot starts free");
    let first = assert_some!(PollWaiter::new(), "first claim succeeds");
    assert_test!(task_guard.poll_armed(), "slot is armed");
    assert_test!(
        PollWaiter::new().is_none(),
        "a second claim must be refused, not silently share the slot"
    );

    drop(first);
    assert_test!(!task_guard.poll_armed(), "drop returns the slot");
    let second = assert_some!(PollWaiter::new(), "the slot is reusable after a drop");
    drop(second);

    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

/// A wake delivered after the waiter is dropped must not leave a token for the
/// *next* poll to consume.
///
/// Asterinas's `Waker::close`. Without it a stale token makes the following
/// `poll` skip its first block and spin one iteration for a readiness change
/// that was already reported to someone else.
pub fn test_poll_waiter_drop_discards_late_wake() -> TestResult {
    use slopos_ostd::sync::PollWaiter;

    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    make_task_current(task_id);

    let waiter = assert_some!(PollWaiter::new(), "claim");
    let reg = slopos_fs::fileio::file_poll_register_fd(pid, cli_fd, POLLIN);
    assert_test!(reg.registered, "registered");

    drop(waiter);
    assert_test!(!task_guard.poll_armed(), "disarmed");

    let payload = b"late";
    let written = file_write_fd(pid, srv_fd, &mut KernelIoBufRef::new(payload));
    assert_eq_test!(written as usize, payload.len(), "write");

    assert_test!(
        !task_guard.poll_pending(),
        "a wake with no armed token must leave nothing behind"
    );
    let next = assert_some!(PollWaiter::new(), "next poll claims a clean slot");
    assert_test!(
        !task_guard.poll_pending(),
        "the next poll must not inherit a stale token"
    );
    drop(next);

    slopos_fs::fileio::file_poll_unregister_fd(&reg);
    file_close_fd(pid, srv_fd);
    file_close_fd(pid, cli_fd);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

/// The poll bits must survive every ordinary state transition, since they share
/// one word with status, reason and epoch.
///
/// A `pack`/`unpack` round trip that dropped them would make the token vanish
/// on the next unrelated CAS — silently reintroducing the lost wake.
pub fn test_poll_bits_survive_state_transitions() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    let era = assert_some!(task_guard.poll_arm(), "arm");
    assert_test!(task_guard.poll_set_pending(era), "set pending");

    let epoch_before = task_guard.state_epoch();
    let _ = task_set_state(task_id, TaskStatus::Ready);
    let _ = task_set_state(task_id, TaskStatus::Running);
    assert_test!(
        task_guard.state_epoch() != epoch_before,
        "the transitions really happened"
    );

    assert_test!(task_guard.poll_armed(), "armed bit survived");
    assert_test!(task_guard.poll_pending(), "pending bit survived");

    task_guard.poll_disarm();
    assert_test!(!task_guard.poll_armed(), "disarm clears armed");
    assert_test!(!task_guard.poll_pending(), "disarm clears pending");
    assert_test!(
        !task_guard.poll_set_pending(era),
        "a wake against a disarmed task reports no token"
    );

    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_poll_wake_survives_register_to_block_gap,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_poll_waiter_slot_is_exclusive,
    suite = poll_wakeup_race
);
slopos_testing::stest!(
    name = test_poll_waiter_drop_discards_late_wake,
    suite = poll_wakeup_race
);

slopos_testing::stest!(
    name = test_poll_bits_survive_state_transitions,
    suite = poll_wakeup_race
);

/// A wake owed to a finished poll must not be consumed by the next poll.
///
/// `wake_one` pops the node under the queue lock and delivers *after* releasing
/// it. In that window the waiter can finish its poll, disarm, and a fresh poll
/// on the same task can arm. Against a single armed bit the late wake marks the
/// new poll's token, whose first `block` then returns without parking, having
/// consumed a wake it was never owed — poll reports nothing ready and spins.
///
/// The era is what refuses it. This test drives `poll_set_pending` with the era
/// captured at registration, which is exactly what `deliver_wake` does; against
/// a token that carries no generation it succeeds and this fails.
pub fn test_poll_token_generation_rejects_a_stale_era_wake() -> TestResult {
    use slopos_ostd::sync::PollWaiter;

    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    make_task_current(task_id);

    let first = assert_some!(PollWaiter::new(), "poll #1 claims");
    let stale_era = first.era();
    drop(first);
    assert_test!(!task_guard.poll_armed(), "poll #1 disarmed");

    let second = assert_some!(PollWaiter::new(), "poll #2 claims");
    assert_test!(
        second.era() != stale_era,
        "a fresh claim must not reuse the era a wake may still name"
    );

    assert_test!(
        !task_guard.poll_set_pending(stale_era),
        "a wake registered under poll #1 must not mark poll #2's token"
    );
    assert_test!(
        !task_guard.poll_pending(),
        "and must leave poll #2's token unsignalled"
    );

    assert_test!(
        task_guard.poll_set_pending(second.era()),
        "poll #2's own era is still accepted"
    );
    assert_test!(task_guard.poll_pending(), "its own wake is recorded");

    drop(second);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

/// A registration made with no poll token still queues, and is still woken.
///
/// The token makes a wake *durable* across the register-block gap; it is not a
/// precondition for being on a wait queue. Requiring one would silently stop
/// every non-poll registration path from queueing, leaving those callers
/// reachable only by timer.
pub fn test_registration_without_a_token_still_queues() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };

    make_task_current(task_id);
    assert_test!(
        !task_guard.poll_armed(),
        "this test is about the no-token path"
    );

    let cli_handle = assert_some!(
        socket_handle_for_fd(pid, cli_fd),
        "client fd names a socket"
    );
    let before = slopos_net::unix_socket::unix_poll_waiter_count(cli_handle);

    let reg = slopos_fs::fileio::file_poll_register_fd(pid, cli_fd, POLLIN);
    assert_test!(
        reg.registered,
        "registration must succeed without a poll token"
    );
    assert_eq_test!(
        slopos_net::unix_socket::unix_poll_waiter_count(cli_handle),
        before + 1,
        "and must actually be on the queue"
    );

    slopos_fs::fileio::file_poll_unregister_fd(&reg);
    file_close_fd(pid, srv_fd);
    file_close_fd(pid, cli_fd);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_poll_token_generation_rejects_a_stale_era_wake,
    suite = poll_wakeup_race
);

/// `poll_consume_or_block` must refuse a transition into `Blocked` that the
/// state machine forbids, exactly as `block_from` does.
///
/// It is the only fused block CAS in the tree, so an ungated one would be the
/// single path able to restore a task stamped terminal by a peer back into a
/// live status — which is how a task stops reaching deferred cleanup.
pub fn test_poll_block_refuses_an_illegal_transition() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "create task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    // `Blocked -> Blocked` is not a legal edge; `can_transition_to` rejects it.
    assert_test!(
        !TaskStatus::Blocked.can_transition_to(TaskStatus::Blocked),
        "premise: the state machine forbids this edge"
    );
    let _ = task_set_state(task_id, TaskStatus::Ready);
    let _ = task_set_state(task_id, TaskStatus::Running);
    assert_test!(task_guard.block(BlockReason::Sleep), "park the task");
    assert_eq_test!(task_guard.status(), TaskStatus::Blocked, "it is parked");

    let epoch_before = task_guard.state_epoch();
    let outcome = task_guard.poll_consume_or_block(TaskStatus::Blocked, BlockReason::Sleep);
    assert_test!(outcome.is_err(), "an illegal transition must be refused");
    assert_eq_test!(
        task_guard.state_epoch(),
        epoch_before,
        "a refusal must write nothing at all"
    );

    let _ = task_set_state(task_id, TaskStatus::Ready);
    let _ = task_set_state(task_id, TaskStatus::Running);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_poll_block_refuses_an_illegal_transition,
    suite = poll_wakeup_race
);

slopos_testing::stest!(
    name = test_registration_without_a_token_still_queues,
    suite = poll_wakeup_race
);

/// Raw socket handles rather than fd-table-installed `i32`s, for tests working
/// below the fd layer.
fn unix_create_connected_pair_raw() -> Option<(
    slopos_net::unix_socket::SocketHandle,
    slopos_net::unix_socket::SocketHandle,
)> {
    use slopos_net::unix_socket;

    slopos_fs::vfs::vfs_init_builtin_filesystems().ok()?;
    let path = b"/tmp/scm-rights-sock";
    let _ = slopos_fs::vfs::vfs_unlink(path);

    let srv = unix_socket::unix_create()?;
    if unix_socket::unix_bind(srv, path, b"/", 0o777, &slopos_fs::vfs::Subject::KERNEL) != 0 {
        unix_socket::unix_close(srv);
        return None;
    }
    if unix_socket::unix_listen(srv, 4, slopos_ostd::process::Identity::KERNEL) != 0 {
        unix_socket::unix_close(srv);
        return None;
    }
    unix_socket::unix_set_nonblocking(srv, true);

    let cli = unix_socket::unix_create()?;
    let connected = unix_socket::unix_connect(
        cli,
        path,
        b"/",
        &slopos_fs::vfs::Subject::KERNEL,
        slopos_ostd::process::Identity::KERNEL,
        slopos_ostd::process::AccountId::NONE,
    );
    let _ = slopos_fs::vfs::vfs_unlink(path);
    if connected != 0 {
        unix_socket::unix_close(cli);
        unix_socket::unix_close(srv);
        return None;
    }

    let accepted = match unix_socket::unix_accept(srv) {
        Ok(h) => h,
        Err(_) => {
            unix_socket::unix_close(cli);
            unix_socket::unix_close(srv);
            return None;
        }
    };
    unix_socket::unix_close(srv);
    // Non-blocking, so probing an empty FIFO returns EAGAIN instead of parking
    // the test on a wait queue with no scheduler context.
    unix_socket::unix_set_nonblocking(accepted, true);
    unix_socket::unix_set_nonblocking(cli, true);
    Some((accepted, cli))
}

// `MAX_UNIX_SOCKETS` is a fixed pool: a return path that skips the close costs the boot two slots.
struct RawUnixPair {
    server: slopos_net::unix_socket::SocketHandle,
    client: slopos_net::unix_socket::SocketHandle,
}

impl RawUnixPair {
    fn create() -> Option<Self> {
        let (server, client) = unix_create_connected_pair_raw()?;
        Some(Self { server, client })
    }
}

impl Drop for RawUnixPair {
    fn drop(&mut self) {
        slopos_net::unix_socket::unix_close(self.server);
        slopos_net::unix_socket::unix_close(self.client);
    }
}

struct OwnedFd {
    table: FdTable,
    fd: i32,
}

impl OwnedFd {
    fn new(table: FdTable, fd: i32) -> Option<Self> {
        (fd >= 0).then_some(Self { table, fd })
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        let _ = file_close_fd(self.table, self.fd);
    }
}

struct OwnedTask(u32);

impl OwnedTask {
    fn user() -> Option<Self> {
        let task_id = create_test_user_task();
        (task_id != INVALID_TASK_ID).then_some(Self(task_id))
    }

    fn id(&self) -> u32 {
        self.0
    }
}

impl Drop for OwnedTask {
    fn drop(&mut self) {
        task_terminate(self.0);
    }
}

/// SCM_RIGHTS atomicity: one `unix_sendmsg` carrying data and an fd delivers
/// both to the peer's next `unix_recvmsg`, or neither.
pub fn test_unix_scm_rights_atomic_delivery() -> TestResult {
    let _fixture = KernelTestScope::enter();
    use slopos_net::unix_socket;

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "task creation failed");
    let Some(pid) = task_find_by_id(task_id)
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    let Some(pair) = RawUnixPair::create() else {
        return fail!("could not create connected pair");
    };
    let (srv, cli) = (pair.server, pair.client);

    let (mfd_handle, mfd_ops, mfd_backing) =
        match slopos_mm::memfd::memfd_create(slopos_ostd::process::quota::root()) {
            Some(h) => h,
            None => return fail!("memfd_create failed"),
        };
    let mfd_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        pid,
        mfd_ops,
        mfd_handle,
        Some(mfd_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );
    assert_test!(mfd_fd >= 0, "memfd fd install failed");

    let mut files: slopos_ostd::KVec<slopos_fs::LeafFileRef> =
        slopos_ostd::KVec::with_capacity(1).expect("files vec alloc");
    let alias = slopos_fs::fileio_clone_file_ref(pid, mfd_fd).expect("clone_file_ref failed");
    let _ = files.push(
        slopos_fs::LeafFileRef::try_new(alias)
            .ok()
            .expect("a memfd is a leaf"),
    );

    let payload = b"ATOM";
    let n = unix_socket::unix_sendmsg(
        srv,
        payload,
        &mut files,
        slopos_ostd::process::quota::root(),
    );
    assert_test!(
        n == payload.len() as i32,
        "unix_sendmsg returned {} (expected {})",
        n,
        payload.len()
    );
    assert_test!(
        files.is_empty(),
        "unix_sendmsg must move the alias into the queue on success"
    );

    let mut buf = [0u8; 16];
    let mut out: slopos_ostd::KVec<slopos_fs::FileRef> =
        slopos_ostd::KVec::with_capacity(1).expect("out vec alloc");
    let (bytes_read, n_fds) = unix_socket::unix_recvmsg(cli, &mut buf, &mut out, 1);

    assert_eq_test!(bytes_read, payload.len() as i32, "recvmsg byte count");
    assert_eq_test!(n_fds, 1, "recvmsg must deliver the companion fd");
    assert_test!(&buf[..payload.len()] == payload, "recvmsg payload mismatch");

    let recv_fd = slopos_fs::fileio_install_file_ref(pid, out.pop().expect("delivered file"));
    assert_test!(recv_fd >= 0, "install of delivered file failed");
    let (kind, handle, _mode) =
        slopos_fs::fileio::fileio_get_open_file_handle(pid, recv_fd).expect("resolve recv fd");
    assert_test!(
        kind == slopos_abi::file_ops::FileKind::Memfd && handle == mfd_handle,
        "delivered fd must reference the sender's memfd (kind {:?}, handle {})",
        kind,
        handle
    );

    let _ = file_close_fd(pid, recv_fd);
    let _ = file_close_fd(pid, mfd_fd);
    task_terminate(task_id);
    pass!()
}

/// A `sendmsg` past `MAX_INFLIGHT_FDS` rejects with ENOMEM, leaving the aliases
/// with the caller and publishing nothing to the peer.
pub fn test_unix_scm_rights_anc_queue_full_no_partial() -> TestResult {
    let _fixture = KernelTestScope::enter();
    use slopos_net::unix_socket;

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "task creation failed");
    let Some(pid) = task_find_by_id(task_id)
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    let Some(pair) = RawUnixPair::create() else {
        return fail!("could not create connected pair");
    };
    let (srv, cli) = (pair.server, pair.client);

    let (mfd_handle, mfd_ops, mfd_backing) =
        match slopos_mm::memfd::memfd_create(slopos_ostd::process::quota::root()) {
            Some(p_guard) => p_guard,
            None => return fail!("memfd_create failed"),
        };
    let mfd_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        pid,
        mfd_ops,
        mfd_handle,
        Some(mfd_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );
    assert_test!(mfd_fd >= 0, "memfd fd install failed");

    const CAP: usize = 8;
    for _ in 0..CAP {
        let mut one: slopos_ostd::KVec<slopos_fs::LeafFileRef> =
            slopos_ostd::KVec::with_capacity(1).expect("fill vec alloc");
        let alias = slopos_fs::fileio_clone_file_ref(pid, mfd_fd).expect("fill clone failed");
        let _ = one.push(
            slopos_fs::LeafFileRef::try_new(alias)
                .ok()
                .expect("a memfd is a leaf"),
        );
        let n = unix_socket::unix_sendmsg(srv, &[], &mut one, slopos_ostd::process::quota::root());
        assert_test!(n >= 0, "fill push returned {}", n);
    }

    let mut overflow: slopos_ostd::KVec<slopos_fs::LeafFileRef> =
        slopos_ostd::KVec::with_capacity(1).expect("overflow vec alloc");
    let alias = slopos_fs::fileio_clone_file_ref(pid, mfd_fd).expect("overflow clone failed");
    let _ = overflow.push(
        slopos_fs::LeafFileRef::try_new(alias)
            .ok()
            .expect("a memfd is a leaf"),
    );
    let rc = unix_socket::unix_sendmsg(
        srv,
        b"X",
        &mut overflow,
        slopos_ostd::process::quota::root(),
    );
    assert_test!(rc == -12, "expected ENOMEM (-12), got {}", rc);
    assert_eq_test!(
        overflow.len(),
        1,
        "rejected send must leave the alias with the caller"
    );
    drop(overflow);

    // An empty data slice skips `unix_recv`, so the empty non-blocking FIFO
    // does not trip EAGAIN.
    let mut out: slopos_ostd::KVec<slopos_fs::FileRef> =
        slopos_ostd::KVec::with_capacity(16).expect("out vec alloc");
    let (anc_drain_bytes, n_fds) = unix_socket::unix_recvmsg(cli, &mut [], &mut out, 16);
    assert_eq_test!(n_fds, CAP, "peer must see all 8 fds, no overflow");
    assert_eq_test!(anc_drain_bytes, 0, "anc-drain returns zero data");

    let mut probe_buf = [0u8; 4];
    let probe = unix_socket::unix_recv(cli, &mut probe_buf);
    assert_test!(
        probe == 0 || probe == -11,
        "data FIFO must be empty (got {}); overflow 'X' leaked",
        probe
    );

    drop(out);
    let _ = file_close_fd(pid, mfd_fd);
    task_terminate(task_id);
    pass!()
}

/// A failed send leaves the alias with the caller, and the sender's own fd
/// keeps the file alive — no leak, no double teardown.
pub fn test_unix_scm_rights_error_returns_custody() -> TestResult {
    let _fixture = KernelTestScope::enter();
    use slopos_net::unix_socket;

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "task creation failed");
    let Some(pid) = task_find_by_id(task_id)
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    // Close the peer immediately so the next send sees EPIPE.
    let Some(pair) = RawUnixPair::create() else {
        return fail!("could not create connected pair");
    };
    let srv = pair.server;
    unix_socket::unix_close(pair.client);

    let (mfd_handle, mfd_ops, mfd_backing) =
        match slopos_mm::memfd::memfd_create(slopos_ostd::process::quota::root()) {
            Some(p_guard) => p_guard,
            None => return fail!("memfd_create failed"),
        };
    let mfd_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        pid,
        mfd_ops,
        mfd_handle,
        Some(mfd_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );
    assert_test!(mfd_fd >= 0, "memfd fd install failed");
    assert_test!(
        slopos_mm::memfd::memfd_ftruncate(mfd_handle, 4096, slopos_ostd::process::AccountId::NONE)
            .is_ok(),
        "ftruncate failed"
    );

    let mut files: slopos_ostd::KVec<slopos_fs::LeafFileRef> =
        slopos_ostd::KVec::with_capacity(1).expect("files vec alloc");
    let alias = slopos_fs::fileio_clone_file_ref(pid, mfd_fd).expect("clone_file_ref failed");
    let _ = files.push(
        slopos_fs::LeafFileRef::try_new(alias)
            .ok()
            .expect("a memfd is a leaf"),
    );
    let rc = unix_socket::unix_sendmsg(
        srv,
        b"DEAD",
        &mut files,
        slopos_ostd::process::quota::root(),
    );
    assert_test!(rc == -32, "expected EPIPE (-32), got {}", rc);
    assert_eq_test!(
        files.len(),
        1,
        "failed sendmsg must leave the alias with the caller"
    );

    drop(files);
    assert_test!(
        slopos_mm::memfd::memfd_size(mfd_handle) >= 4096,
        "memfd must survive the dropped alias while its fd is open"
    );
    let _ = file_close_fd(pid, mfd_fd);
    assert_test!(
        slopos_mm::memfd::memfd_size(mfd_handle) == 0,
        "memfd must be torn down after the last reference closes"
    );

    task_terminate(task_id);
    pass!()
}

slopos_testing::stest!(
    name = test_unix_scm_rights_atomic_delivery,
    suite = unix_scm_rights
);
slopos_testing::stest!(
    name = test_unix_scm_rights_anc_queue_full_no_partial,
    suite = unix_scm_rights
);
slopos_testing::stest!(
    name = test_unix_scm_rights_error_returns_custody,
    suite = unix_scm_rights
);

/// An in-flight `SCM_RIGHTS` descriptor is charged to the **sender** until it
/// stops being in flight: held by a `ConnectionPair` and by no descriptor
/// table, without the `Custody` axis it would count against nothing.
pub fn test_quota_custody_charges_the_sender() -> TestResult {
    let _fixture = KernelTestScope::enter();
    use slopos_abi::quota::ResourceKind;
    use slopos_net::unix_socket;
    use slopos_ostd::process::quota::stats;

    let Some(task) = OwnedTask::user() else {
        return fail!("task creation failed");
    };
    let Some(process) = task_find_by_id(task.id()).and_then(|task| task.process()) else {
        return TestResult::Fail;
    };
    let account = process.account();
    let Some(pid) = FdTable::of(&process) else {
        return TestResult::Fail;
    };

    let Some(pair) = RawUnixPair::create() else {
        return fail!("could not create connected pair");
    };

    let (mfd_handle, mfd_ops, mfd_backing) =
        match slopos_mm::memfd::memfd_create(slopos_ostd::process::quota::root()) {
            Some(triple) => triple,
            None => return fail!("memfd_create failed"),
        };
    let Some(mfd) = OwnedFd::new(
        pid,
        slopos_fs::fileio::fileio_open_fd_with_ops(
            pid,
            mfd_ops,
            mfd_handle,
            Some(mfd_backing),
            slopos_fs::fileio::FdFlags::NONE,
        ),
    ) else {
        return fail!("memfd fd install failed");
    };
    let mfd_fd = mfd.fd;

    let baseline = stats(account, ResourceKind::Custody).map_or(0, |s| s.used);

    // Queued but not received: held by the connection pair alone.
    const SENT: u32 = 3;
    for _ in 0..SENT {
        let mut one: slopos_ostd::KVec<slopos_fs::LeafFileRef> =
            slopos_ostd::KVec::with_capacity(1).expect("vec alloc");
        let alias = slopos_fs::fileio_clone_file_ref(pid, mfd_fd).expect("clone failed");
        let _ = one.push(
            slopos_fs::LeafFileRef::try_new(alias)
                .ok()
                .expect("a memfd is a leaf"),
        );
        let n = unix_socket::unix_sendmsg(pair.server, &[], &mut one, account);
        assert_test!(n >= 0, "send returned {}", n);
    }

    let in_flight = stats(account, ResourceKind::Custody).map_or(0, |s| s.used);
    if in_flight != baseline + SENT {
        return fail!(
            "custody {} with {} in flight, want {}",
            in_flight,
            SENT,
            baseline + SENT
        );
    }

    // Receiving moves each reference into the receiver's table, where custody
    // ends.
    let mut received: slopos_ostd::KVec<slopos_fs::FileRef> = slopos_ostd::KVec::new();
    let _ = unix_socket::unix_recvmsg(pair.client, &mut [0u8; 4], &mut received, SENT as usize);
    drop(received);

    let after = stats(account, ResourceKind::Custody).map_or(0, |s| s.used);
    if after != baseline {
        return fail!(
            "custody {} after receive, want the {} it started at",
            after,
            baseline
        );
    }
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_quota_custody_charges_the_sender,
    suite = unix_scm_rights
);

pub fn test_sig_default_action_table() -> TestResult {
    assert_test!(
        matches!(sig_default_action(SIGWINCH), SigDefault::Ignore),
        "SIGWINCH default must be Ignore"
    );
    assert_test!(
        matches!(sig_default_action(SIGCHLD), SigDefault::Ignore),
        "SIGCHLD default must be Ignore"
    );
    assert_test!(
        matches!(sig_default_action(SIGCONT), SigDefault::Continue),
        "SIGCONT default must be Continue"
    );
    for sig in [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU] {
        assert_test!(
            matches!(sig_default_action(sig), SigDefault::Stop),
            "job-control signal {} default must be Stop",
            sig
        );
    }
    for sig in [SIGHUP, SIGINT, SIGTERM, SIGUSR1] {
        assert_test!(
            matches!(sig_default_action(sig), SigDefault::Terminate),
            "signal {} default must be Terminate",
            sig
        );
    }
    // Send-time droppability is strictly the Ignore class: Stop/Continue stay
    // deliverable for real job control.
    assert_test!(
        sig_default_ignores(SIGWINCH),
        "SIGWINCH must be send-time droppable"
    );
    assert_test!(
        !sig_default_ignores(SIGTERM),
        "SIGTERM must not be send-time droppable"
    );
    assert_test!(
        !sig_default_ignores(SIGTSTP),
        "Stop-class must not be send-time droppable"
    );
    assert_test!(
        !sig_default_ignores(SIGCONT),
        "Continue-class must not be send-time droppable"
    );
    pass!()
}

pub fn test_signal_post_disposition_gate() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    // A fresh task has every action at SIG_DFL.
    assert_test!(
        !task::task_signal_post(&*task_guard, SIGWINCH),
        "default-ignored SIGWINCH must be dropped at send"
    );
    assert_eq_test!(
        task_guard.signal_pending(),
        0,
        "dropped signal must not pend"
    );

    assert_test!(
        task::task_signal_post(&*task_guard, SIGTERM),
        "SIGTERM must pend"
    );
    assert_eq_test!(
        task_guard.signal_pending(),
        sig_bit(SIGTERM),
        "SIGTERM pending bit expected"
    );
    task_guard.set_signal_pending(0);

    // Blocked pends regardless of disposition: a signalfd reader or a
    // later-installed handler may drain it.
    task_guard.set_signal_blocked(sig_bit(SIGWINCH));
    assert_test!(
        task::task_signal_post(&*task_guard, SIGWINCH),
        "blocked SIGWINCH must pend"
    );
    assert_eq_test!(
        task_guard.signal_pending(),
        sig_bit(SIGWINCH),
        "blocked SIGWINCH pending bit expected"
    );
    task_guard.set_signal_pending(0);
    task_guard.set_signal_blocked(0);

    task_guard.set_signal_action(
        (SIGWINCH - 1) as usize,
        SignalAction {
            handler: 0x4100_0000,
            mask: 0,
            flags: 0,
            restorer: 0x4200_0000,
        },
    );
    assert_test!(
        task::task_signal_post(&*task_guard, SIGWINCH),
        "handled SIGWINCH must pend"
    );
    task_guard.set_signal_pending(0);

    task_guard.set_signal_action(
        (SIGTERM - 1) as usize,
        SignalAction {
            handler: SIG_IGN,
            mask: 0,
            flags: 0,
            restorer: 0,
        },
    );
    assert_test!(
        !task::task_signal_post(&*task_guard, SIGTERM),
        "SIG_IGN SIGTERM must be dropped at send"
    );
    assert_eq_test!(
        task_guard.signal_pending(),
        0,
        "ignored SIGTERM must not pend"
    );

    task_terminate(task_id);
    pass!()
}

/// `kill(SIGWINCH)` against a default-disposition task succeeds per POSIX and
/// the target survives: dropped at the send site, discarded at delivery.
pub fn test_kill_default_ignored_sigwinch_target_survives() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut kill_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    kill_frame.regs_mut().rdi = task_id as u64;
    kill_frame.regs_mut().rsi = SIGWINCH as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &task_guard, &mut *kill_frame)
    });
    assert_eq_test!(kill_frame.rax(), 0, "kill(SIGWINCH) must succeed");
    assert_eq_test!(
        task_guard.signal_pending(),
        0,
        "SIGWINCH must be dropped at the send site"
    );

    // Raised directly, bypassing the send gate.
    let _ = task::task_signal_raise(&*task_guard, sig_bit(SIGWINCH));
    let original_rip = 0x5000_4321u64;
    let mut user_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    user_frame.regs_mut().rip = original_rip;
    deliver_pending_signal_as_current(task_id, pid, &user_frame);
    assert_eq_test!(
        user_frame.rip(),
        original_rip,
        "ignored delivery must not redirect RIP"
    );
    assert_eq_test!(
        task_guard.signal_pending(),
        0,
        "delivery must consume the ignored signal"
    );
    let state = Some(task_guard.status()).unwrap_or(TaskStatus::Terminated);
    assert_test!(
        state != TaskStatus::Zombie && state != TaskStatus::Terminated,
        "SIGWINCH must not terminate the target"
    );

    task_terminate(task_id);
    pass!()
}

slopos_testing::stest!(
    name = test_sig_default_action_table,
    suite = signal_dispositions
);
slopos_testing::stest!(
    name = test_signal_post_disposition_gate,
    suite = signal_dispositions
);
slopos_testing::stest!(
    name = test_kill_default_ignored_sigwinch_target_survives,
    suite = signal_dispositions
);

/// `task_create` writes `pgid = task_id` before registering, so a task is
/// registered, Blocked and `SchedPlacement::Nascent` when a group signal names
/// it: the kill must pend the signal without publishing it to a runqueue.
pub fn test_kill_process_group_reaches_nascent_task_without_publishing() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let caller_id = create_test_user_task();
    assert_test!(caller_id != INVALID_TASK_ID, "failed to create caller task");
    let caller_guard = assert_some!(task_find_by_id(caller_id), "caller lookup failed");
    let Some(caller_pid) = caller_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    // User-mode because a broadcast kill only ever names user tasks.
    let target_id = create_test_user_task();
    assert_test!(target_id != INVALID_TASK_ID, "failed to create target task");
    let target_guard = assert_some!(task_find_by_id(target_id), "target lookup failed");

    assert_eq_test!(
        target_guard.pgid(),
        target_id,
        "task_create must seed pgid = task_id for the group signal to reach it"
    );
    assert_eq_test!(
        target_guard.sched_placement(),
        SchedPlacement::Nascent,
        "a freshly created task must still be Nascent"
    );
    target_guard.set_signal_pending(0);

    let mut frame = zero_frame();
    frame.regs_mut().rdi = (-(target_id as i32) as i64) as u64;
    frame.regs_mut().rsi = SIGUSR1 as u64;
    let _ = with_user_process_context(caller_pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &caller_guard, &mut frame)
    });

    assert_eq_test!(
        frame.rax(),
        0,
        "kill(-pgid) must succeed for a task that exists, nascent or not"
    );
    assert_test!(
        (target_guard.signal_pending() & sig_bit(SIGUSR1)) != 0,
        "the signal must pend on the nascent target"
    );
    assert_eq_test!(
        target_guard.sched_placement(),
        SchedPlacement::Nascent,
        "the kill published a half-built task"
    );

    task_terminate(target_id);
    task_terminate(caller_id);
    TestResult::Pass
}

/// A forked child starts where its parent is and then owns its own working
/// directory: a shared context would make the child's `chdir` move the parent.
pub fn test_fork_child_inherits_and_then_diverges_from_parent_cwd() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent task");
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");

    make_task_current(parent_id);
    let seeded = Current::get().is_some_and(|current| {
        current.task().set_cwd(&current, b"/usr/share")
            && current
                .task()
                .with_cwd(|cwd| cwd == b"/usr/share\0".as_slice())
    });
    park_bootstrap_on_current_cpu();
    assert_test!(seeded, "could not seed the parent cwd");

    let child_id = task_fork(&parent_guard, None);
    assert_test!(child_id != INVALID_TASK_ID, "fork failed");
    task_set_state(child_id, TaskStatus::Blocked);

    make_task_current(child_id);
    let inherited = Current::get().is_some_and(|current| {
        current
            .task()
            .with_cwd(|cwd| cwd == b"/usr/share\0".as_slice())
    });
    let child_moved = Current::get().is_some_and(|current| {
        current.task().set_cwd(&current, b"/tmp")
            && current.task().with_cwd(|cwd| cwd == b"/tmp\0".as_slice())
    });
    park_bootstrap_on_current_cpu();

    make_task_current(parent_id);
    let parent_unchanged = Current::get().is_some_and(|current| {
        current
            .task()
            .with_cwd(|cwd| cwd == b"/usr/share\0".as_slice())
    });
    park_bootstrap_on_current_cpu();

    task_terminate(child_id);
    task_terminate(parent_id);

    assert_test!(inherited, "the child did not inherit the parent's cwd");
    assert_test!(child_moved, "the child could not change its own cwd");
    assert_test!(
        parent_unchanged,
        "the child's chdir moved the parent — the cwd context is shared, not copied"
    );
    TestResult::Pass
}

/// The working directory is per process: a `chdir` on any thread moves every
/// thread, and a `CLONE_FS` child shares it too, while a clone without either
/// gets a copy that diverges.
pub fn test_clone_shares_cwd_with_threads_and_clone_fs() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent task");
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");

    make_task_current(parent_id);
    let seeded =
        Current::get().is_some_and(|current| current.task().set_cwd(&current, b"/usr/share"));
    park_bootstrap_on_current_cpu();
    assert_test!(seeded, "could not seed the parent cwd");

    let clone_blocked = |flags: u64| match task_clone(&parent_guard, None, flags, 0, 0, 0, 0) {
        Ok(id) => {
            task_set_state(id, TaskStatus::Blocked);
            id
        }
        Err(_) => INVALID_TASK_ID,
    };
    let thread_id = clone_blocked(CLONE_VM | CLONE_SIGHAND | CLONE_THREAD);
    let fs_id = clone_blocked(CLONE_VM | CLONE_FS);
    let private_id = clone_blocked(CLONE_VM);
    let ids = [thread_id, fs_id, private_id];
    if ids.contains(&INVALID_TASK_ID) {
        for id in ids.into_iter().filter(|&id| id != INVALID_TASK_ID) {
            task_terminate(id);
        }
        task_terminate(parent_id);
        return TestResult::Fail;
    }

    make_task_current(thread_id);
    let moved = Current::get().is_some_and(|current| current.task().set_cwd(&current, b"/tmp"));
    park_bootstrap_on_current_cpu();

    let cwd_is = |id: u32, want: &[u8]| {
        task_find_by_id(id).is_some_and(|task| task.with_cwd(|cwd| cwd == want))
    };
    let parent_moved = cwd_is(parent_id, b"/tmp\0");
    let fs_moved = cwd_is(fs_id, b"/tmp\0");
    let private_kept = cwd_is(private_id, b"/usr/share\0");

    for id in ids {
        task_terminate(id);
    }
    task_terminate(parent_id);

    assert_test!(moved, "the thread could not chdir");
    assert_test!(parent_moved, "a thread's chdir did not move its process");
    assert_test!(fs_moved, "a CLONE_FS child does not share the cwd");
    assert_test!(private_kept, "a clone without CLONE_FS shares the cwd");
    TestResult::Pass
}

/// `sa_mask` is OR'd into the blocked set at delivery, so `rt_sigaction` must
/// filter the uncatchable signals out of it or a handler could block SIGKILL.
pub fn test_rt_sigaction_round_trips_every_field() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let page = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let new_addr = page;
    let old_addr = page + 128;
    let set_size = core::mem::size_of::<SigSet>() as u64;

    let installed = UserSigaction {
        sa_handler: 0x4321_0000,
        sa_flags: SA_RESTART | SA_NODEFER,
        sa_restorer: 0x8765_0000,
        sa_mask: sig_bit(SIGCHLD) | sig_bit(SIGKILL) | sig_bit(SIGSTOP),
    };
    assert_test!(
        user_copy_out(pid, new_addr, &installed),
        "failed to write the new sigaction"
    );

    let mut install = zero_frame_boxed();
    install.regs_mut().rdi = SIGUSR1 as u64;
    install.regs_mut().rsi = new_addr;
    install.regs_mut().rdx = 0;
    install.regs_mut().r10 = set_size;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_rt_sigaction, &task_guard, &mut *install)
    });
    assert_eq_test!(install.rax(), 0, "install failed");

    // A null `new` reads back without disturbing anything.
    let mut query = zero_frame_boxed();
    query.regs_mut().rdi = SIGUSR1 as u64;
    query.regs_mut().rsi = 0;
    query.regs_mut().rdx = old_addr;
    query.regs_mut().r10 = set_size;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_rt_sigaction, &task_guard, &mut *query)
    });
    assert_eq_test!(query.rax(), 0, "query-only rt_sigaction failed");

    let read_back: UserSigaction = match user_copy_in(pid, old_addr) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(
        read_back.sa_handler,
        installed.sa_handler,
        "sa_handler did not round-trip"
    );
    assert_eq_test!(
        read_back.sa_flags,
        installed.sa_flags,
        "sa_flags did not round-trip"
    );
    assert_eq_test!(
        read_back.sa_restorer,
        installed.sa_restorer,
        "sa_restorer did not round-trip"
    );
    assert_eq_test!(
        read_back.sa_mask,
        sig_bit(SIGCHLD),
        "sa_mask must keep catchable signals and drop SIGKILL/SIGSTOP"
    );

    let mut other = zero_frame_boxed();
    other.regs_mut().rdi = SIGTERM as u64;
    other.regs_mut().rsi = 0;
    other.regs_mut().rdx = old_addr;
    other.regs_mut().r10 = set_size;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_rt_sigaction, &task_guard, &mut *other)
    });
    assert_eq_test!(other.rax(), 0, "query of SIGTERM failed");
    let untouched: UserSigaction = match user_copy_in(pid, old_addr) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(
        untouched.sa_handler,
        SIG_DFL,
        "installing on one signal disturbed another — the action index is off by one"
    );

    let mut bad_size = zero_frame_boxed();
    bad_size.regs_mut().rdi = SIGUSR1 as u64;
    bad_size.regs_mut().rsi = 0;
    bad_size.regs_mut().rdx = old_addr;
    bad_size.regs_mut().r10 = set_size + 1;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigaction,
            &task_guard,
            &mut *bad_size,
        )
    });
    assert_eq_test!(
        bad_size.rax(),
        slopos_abi::Errno::EINVAL.as_u64(),
        "a wrong sigsetsize must be EINVAL"
    );

    let mut uncatchable = zero_frame_boxed();
    uncatchable.regs_mut().rdi = SIGKILL as u64;
    uncatchable.regs_mut().rsi = new_addr;
    uncatchable.regs_mut().rdx = 0;
    uncatchable.regs_mut().r10 = set_size;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_rt_sigaction,
            &task_guard,
            &mut *uncatchable,
        )
    });
    assert_eq_test!(
        uncatchable.rax(),
        slopos_abi::Errno::EINVAL.as_u64(),
        "installing a handler for SIGKILL must be EINVAL"
    );

    // A handler with no restorer cannot return.
    let no_restorer = UserSigaction {
        sa_handler: 0x4444_0000,
        sa_flags: 0,
        sa_restorer: 0,
        sa_mask: 0,
    };
    assert_test!(
        user_copy_out(pid, new_addr, &no_restorer),
        "failed to write the restorer-less sigaction"
    );
    let mut missing = zero_frame_boxed();
    missing.regs_mut().rdi = SIGUSR2 as u64;
    missing.regs_mut().rsi = new_addr;
    missing.regs_mut().rdx = 0;
    missing.regs_mut().r10 = set_size;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_rt_sigaction, &task_guard, &mut *missing)
    });
    assert_eq_test!(
        missing.rax(),
        slopos_abi::Errno::EINVAL.as_u64(),
        "a catching handler with no restorer must be EINVAL"
    );

    task_terminate(task_id);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_kill_process_group_reaches_nascent_task_without_publishing,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_fork_child_inherits_and_then_diverges_from_parent_cwd,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_clone_shares_cwd_with_threads_and_clone_fs,
    suite = syscall_valid
);
/// The handler indexes `[SignalActionCell; NSIG]` with `signum - 1`, and reads
/// `old_act` before every other validation.
pub fn test_rt_sigaction_bounds_signum_at_nsig() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let page = match map_user_rw_page(pid) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    let old_addr = page + 128;
    let set_size = core::mem::size_of::<SigSet>() as u64;

    // Query-only (`new == 0`, `old != 0`) is the shortest path to the table
    // read. A failed process-VM activation yields the sentinel, not a pass.
    const NO_CONTEXT: u64 = u64::MAX;
    let query = |signum: u64| -> u64 {
        let mut frame = zero_frame();
        frame.regs_mut().rdi = signum;
        frame.regs_mut().rsi = 0;
        frame.regs_mut().rdx = old_addr;
        frame.regs_mut().r10 = set_size;
        with_user_process_context(pid, || {
            crate::syscall::dispatch::dispatch_handler(
                syscall_rt_sigaction,
                &task_guard,
                &mut frame,
            )
        })
        .map(|_| frame.rax())
        .unwrap_or(NO_CONTEXT)
    };

    let einval = slopos_abi::Errno::EINVAL.as_u64();

    // An off-by-one in the other direction would make this EINVAL.
    assert_eq_test!(
        query(NSIG as u64),
        0,
        "signal NSIG is the last table slot and must be queryable"
    );
    let at_nsig: UserSigaction = match user_copy_in(pid, old_addr) {
        Some(v) => v,
        None => {
            task_terminate(task_id);
            return TestResult::Fail;
        }
    };
    assert_eq_test!(
        at_nsig.sa_handler,
        SIG_DFL,
        "the last table slot must read back as SIG_DFL"
    );

    assert_eq_test!(
        query(NSIG as u64 + 1),
        einval,
        "signum NSIG+1 has no table slot and must be EINVAL"
    );
    assert_eq_test!(query(32), 0, "the first realtime signal must be queryable");
    // `rt_sigaction` has no kill(2)-style existence-probe meaning for 0.
    assert_eq_test!(query(0), einval, "signum 0 must be EINVAL");

    task_terminate(task_id);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_rt_sigaction_round_trips_every_field,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_rt_sigaction_bounds_signum_at_nsig,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_spawn_path_rejects_privileged_flags,
    suite = syscall_valid
);
slopos_testing::stest!(
    name = test_set_cpu_affinity_rejects_other_process,
    suite = syscall_valid
);

/// Setting and clearing any of the 64 pending bits through the public writers
/// never marks the task killed, nor clears the mark once set.
pub fn test_kill_flag_is_outside_every_signal_word() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");

    task_guard.set_signal_blocked(u64::MAX);
    task_guard.set_signal_pending(u64::MAX);
    let _ = task_guard.raise_signal_pending(u64::MAX);
    let marked_by_signals = task_guard.is_killed();
    task_guard.set_signal_pending(0);

    let first = task::task_kill_and_wake(&*task_guard);
    task_guard.set_signal_pending(0);
    let _ = task_guard.clear_signal_pending(u64::MAX);
    task_guard.set_signal_blocked(0);
    let survived = task_guard.is_killed();
    let pending_after = task_guard.signal_pending();

    task_terminate(task_id);
    assert_test!(
        !marked_by_signals,
        "a full signal word marked the task killed"
    );
    assert_test!(first, "the first kill did not report the marking");
    assert_test!(survived, "clearing every signal cleared the kill flag");
    assert_eq_test!(pending_after, 0, "the kill flag reads as a pending signal");
    pass!()
}

slopos_testing::stest!(
    name = test_kill_flag_is_outside_every_signal_word,
    suite = syscall_signal
);

fn broadcast_spared_pending(sender_id: u32, signum: u8) -> slopos_ostd::KVec<(u32, SigSet)> {
    use crate::syscall::signal::{Sender, signal_may_name, signal_permitted};

    let mut spared = slopos_ostd::KVec::new();
    let Some(sender) = task_find_by_id(sender_id).map(|task| Sender::of(&task)) else {
        return spared;
    };
    task::task_for_each_active(|target| {
        if target.task_id == sender_id {
            return;
        }
        let nameable =
            signal_may_name(target.flags) && signal_permitted(&sender, target, u64::from(signum));
        if !nameable {
            let _ = spared.push((target.task_id, target.signal_pending()));
        }
    });
    spared
}

fn spared_pending_moved(spared: &slopos_ostd::KVec<(u32, SigSet)>) -> Option<u32> {
    spared.iter().find_map(|(task_id, before)| {
        let now = task_find_by_id(*task_id).map_or(*before, |target| target.signal_pending());
        (now != *before).then_some(*task_id)
    })
}

/// A broadcast `kill` never names a kernel task: the SIGKILL path is not
/// signal-gated, so a fanout would tear down a driver thread and its IRQ line.
pub fn test_broadcast_kill_spares_kernel_tasks() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let kernel_id = create_test_kernel_task();
    assert_test!(kernel_id != INVALID_TASK_ID, "failed to create kernel task");
    let user_id = create_test_user_task();
    assert_test!(user_id != INVALID_TASK_ID, "failed to create user task");
    let user_guard = assert_some!(task_find_by_id(user_id), "task lookup failed");
    let Some(pid) = user_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let spared = broadcast_spared_pending(user_id, SIGTERM);
    assert_test!(
        spared.iter().any(|(task_id, _)| *task_id == kernel_id),
        "the kernel task must be in the set the broadcast may not name"
    );

    let mut kill_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    kill_frame.regs_mut().rdi = (-1i64) as u64;
    kill_frame.regs_mut().rsi = SIGTERM as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &user_guard, &mut *kill_frame)
    });

    if let Some(task_id) = spared_pending_moved(&spared) {
        return fail!(
            "a broadcast kill pended a signal on task {}, which it may not name",
            task_id
        );
    }

    let mut named_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    named_frame.regs_mut().rdi = kernel_id as u64;
    named_frame.regs_mut().rsi = SIGKILL as u64;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &user_guard, &mut *named_frame)
    });
    assert_eq_test!(
        named_frame.rax(),
        slopos_abi::Errno::ESRCH.as_u64(),
        "kill() must not name a kernel task"
    );
    assert_test!(
        task_find_by_id(kernel_id).is_some(),
        "a named SIGKILL tore down a kernel task"
    );

    task_terminate(kernel_id);
    task_terminate(user_id);
    pass!()
}

slopos_testing::stest!(
    name = test_broadcast_kill_spares_kernel_tasks,
    suite = syscall_signal
);

/// A task may not signal one holding a capability it does not hold itself:
/// the capability mask is the whole privilege model, the relation POSIX puts
/// on uids.
pub fn test_kill_refuses_a_more_privileged_target() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let plain_id = create_test_user_task();
    assert_test!(plain_id != INVALID_TASK_ID, "failed to create user task");
    let privileged_id = create_test_user_task_holding(
        CAP_UNIVERSAL | Capability::DisplaySeat.bit() | Capability::InputSeat.bit(),
    );
    assert_test!(
        privileged_id != INVALID_TASK_ID,
        "failed to create privileged task"
    );

    let plain_guard = assert_some!(task_find_by_id(plain_id), "task lookup failed");
    let Some(plain_pid) = plain_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let privileged_guard = assert_some!(task_find_by_id(privileged_id), "task lookup failed");
    let Some(privileged_pid) = privileged_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut up: KBox<UserContext> = KBox::zeroed().expect("alloc");
    up.regs_mut().rdi = privileged_id as u64;
    up.regs_mut().rsi = SIGTERM as u64;
    let _ = with_user_process_context(plain_pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &plain_guard, &mut *up)
    });
    assert_eq_test!(
        up.rax(),
        slopos_abi::Errno::EPERM.as_u64(),
        "an unprivileged task named a seat-holding one"
    );
    assert_eq_test!(
        privileged_guard.signal_pending(),
        0,
        "a refused kill still pended a signal"
    );

    // `kill(pid, 0)` is the existence-and-permission probe, so it answers the
    // permission question too.
    let mut probe: KBox<UserContext> = KBox::zeroed().expect("alloc");
    probe.regs_mut().rdi = privileged_id as u64;
    probe.regs_mut().rsi = 0;
    let _ = with_user_process_context(plain_pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &plain_guard, &mut *probe)
    });
    assert_eq_test!(
        probe.rax(),
        slopos_abi::Errno::EPERM.as_u64(),
        "kill(pid, 0) reported a target the caller may not signal as reachable"
    );

    let mut down: KBox<UserContext> = KBox::zeroed().expect("alloc");
    down.regs_mut().rdi = plain_id as u64;
    down.regs_mut().rsi = SIGTERM as u64;
    let _ = with_user_process_context(privileged_pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &privileged_guard, &mut *down)
    });
    assert_eq_test!(down.rax(), 0, "a privileged sender was refused a peer");
    assert_test!(
        plain_guard.signal_pending() != 0,
        "a permitted kill pended nothing"
    );

    drop(plain_guard);
    drop(privileged_guard);
    task_terminate(plain_id);
    task_terminate(privileged_id);
    pass!()
}

/// The broadcast arm applies the same relation to every target it collects.
pub fn test_broadcast_kill_spares_privileged_tasks() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let sender_id = create_test_user_task();
    assert_test!(sender_id != INVALID_TASK_ID, "failed to create user task");
    let peer_id = create_test_user_task();
    assert_test!(peer_id != INVALID_TASK_ID, "failed to create peer task");
    let privileged_id = create_test_user_task_holding(CAP_UNIVERSAL | Capability::NetAdmin.bit());
    assert_test!(
        privileged_id != INVALID_TASK_ID,
        "failed to create privileged task"
    );

    let sender_guard = assert_some!(task_find_by_id(sender_id), "task lookup failed");
    let Some(sender_pid) = sender_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let spared = broadcast_spared_pending(sender_id, SIGTERM);
    assert_test!(
        spared.iter().any(|(task_id, _)| *task_id == privileged_id),
        "the privileged task must be in the set the broadcast may not name"
    );

    let mut frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    frame.regs_mut().rdi = (-1i64) as u64;
    frame.regs_mut().rsi = SIGTERM as u64;
    let _ = with_user_process_context(sender_pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &sender_guard, &mut *frame)
    });

    if let Some(task_id) = spared_pending_moved(&spared) {
        return fail!(
            "a broadcast kill reached task {}, which it may not name",
            task_id
        );
    }

    let peer_guard = assert_some!(task_find_by_id(peer_id), "peer task vanished");
    assert_test!(
        peer_guard.signal_pending() != 0,
        "a broadcast kill missed an equally-privileged peer"
    );
    drop(peer_guard);

    drop(sender_guard);
    task_terminate(sender_id);
    task_terminate(peer_id);
    task_terminate(privileged_id);
    pass!()
}

/// Only the parent reaps: a stranger's wait would take the exit code and leave
/// the real parent with `ECHILD`.
pub fn test_waitpid_refuses_a_task_that_is_not_a_child() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let child_id = create_test_user_task();
    assert_test!(child_id != INVALID_TASK_ID, "failed to create child task");
    let stranger_id = create_test_user_task();
    assert_test!(
        stranger_id != INVALID_TASK_ID,
        "failed to create stranger task"
    );

    let stranger_guard = assert_some!(task_find_by_id(stranger_id), "task lookup failed");
    let Some(stranger_pid) = stranger_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    // WNOHANG so the permitted case reports "alive, nothing to reap" rather
    // than blocking on a task that never exits.
    let mut frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    frame.regs_mut().rdi = child_id as u64;
    frame.regs_mut().rdx = slopos_abi::signal::WNOHANG as u64;
    let _ = with_user_process_context(stranger_pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_wait4, &stranger_guard, &mut *frame)
    });
    assert_eq_test!(
        frame.rax(),
        slopos_abi::Errno::ECHILD.as_u64(),
        "a non-parent was allowed to wait on a foreign task"
    );

    // From the real parent, the same call gets past the relation check.
    {
        let child_guard = assert_some!(task_find_by_id(child_id), "child task vanished");
        child_guard.set_parent_task_id(stranger_id);
    }
    let mut parent_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    parent_frame.regs_mut().rdi = child_id as u64;
    parent_frame.regs_mut().rdx = slopos_abi::signal::WNOHANG as u64;
    let _ = with_user_process_context(stranger_pid, || {
        crate::syscall::dispatch::dispatch_handler(
            syscall_wait4,
            &stranger_guard,
            &mut *parent_frame,
        )
    });
    assert_eq_test!(parent_frame.rax(), 0, "the parent's own wait was refused");

    drop(stranger_guard);
    task_terminate(child_id);
    task_terminate(stranger_id);
    pass!()
}

slopos_testing::stest!(
    name = test_kill_refuses_a_more_privileged_target,
    suite = syscall_signal
);
slopos_testing::stest!(
    name = test_broadcast_kill_spares_privileged_tasks,
    suite = syscall_signal
);
slopos_testing::stest!(
    name = test_waitpid_refuses_a_task_that_is_not_a_child,
    suite = syscall_signal
);

/// The kill flag sits outside the deliverable range, so `claim_pending_signal`
/// never sees it and something on the way back to CPL3 has to act on it.
pub fn test_killed_task_exits_at_return_to_user() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create user task");
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    assert_test!(
        !task_guard.is_killed(),
        "a fresh task must not be marked for death"
    );
    assert_test!(
        task::task_kill_and_wake(&*task_guard),
        "the first mark must report that it did the marking"
    );
    assert_test!(
        !task::task_kill_and_wake(&*task_guard),
        "a second mark must report that the task was already marked"
    );
    assert_test!(task_guard.is_killed(), "the mark must be observable");

    assert_test!(
        !task::task_has_deliverable_signal(&*task_guard),
        "the kill bit must not read as a deliverable signal"
    );

    let mut user_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    user_frame.regs_mut().rip = 0x5000_1111;
    deliver_pending_signal_as_current(task_id, pid, &user_frame);

    let status = task_guard.status();
    assert_test!(
        status == TaskStatus::Zombie || status == TaskStatus::Terminated,
        "a marked task must not return to userland"
    );

    drop(task_guard);
    task_terminate(task_id);
    pass!()
}

slopos_testing::stest!(
    name = test_killed_task_exits_at_return_to_user,
    suite = syscall_signal
);

/// SIGKILL marks its target and lets it exit from its own context, so
/// destructors run on the victim's own stack; the exit code is `128 + signal`
/// per POSIX.
pub fn test_sigkill_marks_the_target_and_exits_with_the_signal() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let victim_id = create_test_user_task();
    assert_test!(victim_id != INVALID_TASK_ID, "failed to create the victim");
    let victim = assert_some!(task_find_by_id(victim_id), "victim lookup failed");
    let Some(victim_pid) = victim
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let caller_id = create_test_user_task();
    assert_test!(caller_id != INVALID_TASK_ID, "failed to create the caller");
    let caller = assert_some!(task_find_by_id(caller_id), "caller lookup failed");
    let Some(caller_pid) = caller
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let mut frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    frame.regs_mut().rdi = victim_id as u64;
    frame.regs_mut().rsi = SIGKILL as u64;
    let _ = with_user_process_context(caller_pid, || {
        crate::syscall::dispatch::dispatch_handler(syscall_kill, &caller, &mut *frame)
    });
    assert_eq_test!(frame.rax(), 0, "kill(SIGKILL) must succeed");

    assert_test!(victim.is_killed(), "SIGKILL must mark the target for death");
    assert_test!(
        (victim.signal_pending() & sig_bit(SIGKILL)) != 0,
        "SIGKILL must also pend as an ordinary signal, which carries the exit code"
    );
    let status = victim.status();
    assert_test!(
        status != TaskStatus::Zombie && status != TaskStatus::Terminated,
        "the caller must not tear the victim down from its own CPU"
    );

    let mut victim_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    deliver_pending_signal_as_current(victim_id, victim_pid, &victim_frame);
    victim_frame.regs_mut().rax = 0;

    let status = victim.status();
    assert_test!(
        status == TaskStatus::Zombie || status == TaskStatus::Terminated,
        "the victim must exit at its own boundary"
    );
    assert_eq_test!(
        victim.exit_code.load(core::sync::atomic::Ordering::Acquire),
        128 + SIGKILL as u32,
        "a signalled exit reports 128 + the signal"
    );

    drop(victim);
    drop(caller);
    task_terminate(victim_id);
    task_terminate(caller_id);
    pass!()
}

slopos_testing::stest!(
    name = test_sigkill_marks_the_target_and_exits_with_the_signal,
    suite = syscall_signal
);

/// One layout table feeds every TTY and the compositor's input path, so
/// installing one is console administration — `loadkeys`, not `setxkbmap`.
pub fn test_keymap_load_requires_console_config() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let plain_id = create_test_user_task();
    assert_test!(plain_id != INVALID_TASK_ID, "failed to create user task");
    let admin_id = create_test_user_task_holding(CAP_UNIVERSAL | Capability::ConsoleConfig.bit());
    assert_test!(admin_id != INVALID_TASK_ID, "failed to create admin task");

    let plain_guard = assert_some!(task_find_by_id(plain_id), "task lookup failed");
    let Some(plain_pid) = plain_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };
    let admin_guard = assert_some!(task_find_by_id(admin_id), "task lookup failed");
    let Some(admin_pid) = admin_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return TestResult::Fail;
    };

    let Some(user_buf) = map_user_rw_page(plain_pid) else {
        return fail!("could not map a user page");
    };

    let mut plain_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    plain_frame.regs_mut().rdi = user_buf;
    plain_frame.regs_mut().rsi = 16;
    // Through the table entry, not the bare handler: the capability check
    // lives in the dispatcher, so calling the handler directly would prove
    // nothing about what userland can reach.
    let keymap_entry = assert_some!(
        crate::syscall::handlers::syscall_lookup(slopos_abi::syscall::SYSCALL_KEYMAP_LOAD),
        "keymap_load is not registered"
    );
    let _ = with_user_process_context(plain_pid, || {
        crate::syscall::dispatch::dispatch_entry(keymap_entry, &plain_guard, &mut *plain_frame)
    });
    assert_eq_test!(
        plain_frame.rax(),
        slopos_abi::Errno::EPERM.as_u64(),
        "an unprivileged task installed a keyboard layout"
    );

    // The privileged caller is stopped by the validator instead: a different
    // refusal is what proves the gate is the only thing between them.
    let Some(admin_buf) = map_user_rw_page(admin_pid) else {
        return fail!("could not map a user page");
    };
    let mut admin_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    admin_frame.regs_mut().rdi = admin_buf;
    admin_frame.regs_mut().rsi = 16;
    let _ = with_user_process_context(admin_pid, || {
        crate::syscall::dispatch::dispatch_entry(keymap_entry, &admin_guard, &mut *admin_frame)
    });
    assert_test!(
        admin_frame.rax() != slopos_abi::Errno::EPERM.as_u64(),
        "console administration was refused the syscall"
    );

    drop(plain_guard);
    drop(admin_guard);
    task_terminate(plain_id);
    task_terminate(admin_id);
    pass!()
}

slopos_testing::stest!(
    name = test_keymap_load_requires_console_config,
    suite = syscall_core
);

/// `process_list` reports only tasks that can still run code: a `Zombie` has no
/// address space, no descriptor table and no placement — it is an exit receipt.
pub fn test_process_list_excludes_exited_tasks() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let caller_id = create_test_user_task_holding(CAP_UNIVERSAL | Capability::SysInspect.bit());
    assert_test!(caller_id != INVALID_TASK_ID, "failed to create caller task");
    let caller_guard = assert_some!(task_find_by_id(caller_id), "caller lookup failed");
    let Some(caller_pid) = caller_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return fail!("caller has no fd table");
    };

    let victim_id = create_test_user_task();
    assert_test!(victim_id != INVALID_TASK_ID, "failed to create victim task");
    // A live parent is what lands the exit in `Zombie` rather than `Terminated`.
    {
        let victim_guard = assert_some!(task_find_by_id(victim_id), "victim lookup failed");
        victim_guard.set_parent_task_id(caller_id);
    }

    let listed = |pid: FdTable, buf_va: u64, max: u64| -> u64 {
        let mut frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
        frame.regs_mut().rdi = buf_va;
        frame.regs_mut().rsi = max;
        let _ = with_user_process_context(pid, || {
            crate::syscall::dispatch::dispatch_handler(
                crate::syscall::core_handlers::syscall_process_list,
                &caller_guard,
                &mut *frame,
            )
        });
        frame.rax()
    };

    let Some(buf) = map_user_rw_page(caller_pid) else {
        return fail!("could not map a user page");
    };
    let capacity = (4096 / core::mem::size_of::<slopos_abi::syscall::UserTaskEntry>()) as u64;

    let contains = |count: u64, want: u32| -> bool {
        (0..count).any(|i| {
            let addr = buf + i * core::mem::size_of::<slopos_abi::syscall::UserTaskEntry>() as u64;
            let Ok(ptr) = UserPtr::<slopos_abi::syscall::UserTaskEntry>::try_new(addr) else {
                return false;
            };
            with_user_process_context(caller_pid, || {
                copy_from_user(ptr)
                    .map(|e| e.task_id == want)
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        })
    };

    let before = listed(caller_pid, buf, capacity);
    assert_test!(
        contains(before, victim_id),
        "a live task was missing from process_list"
    );

    task_terminate(victim_id);
    let status = task_find_by_id(victim_id).map(|t| t.status());
    assert_eq_test!(
        status,
        Some(TaskStatus::Zombie),
        "the victim did not become a Zombie, so the test proves nothing"
    );

    let after = listed(caller_pid, buf, capacity);
    assert_test!(
        !contains(after, victim_id),
        "an exited task was reported by process_list"
    );

    drop(caller_guard);
    task_terminate(caller_id);
    pass!()
}

/// Enumeration is universal, as Linux's `/proc` is: an unprivileged caller is
/// shown a task it may not signal and a kernel task, each with its uid.
pub fn test_process_list_reports_every_task() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let plain_id = create_test_user_task();
    assert_test!(plain_id != INVALID_TASK_ID, "failed to create plain task");
    let plain_guard = assert_some!(task_find_by_id(plain_id), "plain lookup failed");
    let Some(plain_pid) = plain_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return fail!("plain caller has no fd table");
    };

    let privileged_id = create_test_user_task_holding(
        CAP_UNIVERSAL | Capability::DisplaySeat.bit() | Capability::InputSeat.bit(),
    );
    assert_test!(
        privileged_id != INVALID_TASK_ID,
        "failed to create privileged task"
    );
    let owned = task_find_by_id(privileged_id)
        .and_then(|task| task.process())
        .map(|process| process.change_cred(|cred| cred.set_resuid([4242; 3], true)));
    assert_test!(
        owned == Some(Ok(())),
        "could not give the privileged task another uid"
    );

    let Some(buf) = map_user_rw_page(plain_pid) else {
        return fail!("could not map a user page");
    };
    let capacity = (4096 / core::mem::size_of::<slopos_abi::syscall::UserTaskEntry>()) as u64;

    let mut frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    frame.regs_mut().rdi = buf;
    frame.regs_mut().rsi = capacity;
    let _ = with_user_process_context(plain_pid, || {
        crate::syscall::dispatch::dispatch_handler(
            crate::syscall::core_handlers::syscall_process_list,
            &plain_guard,
            &mut *frame,
        )
    });
    let (mut itself, mut other_uid, mut kernel_task) = (false, false, false);
    for i in 0..frame.rax().min(capacity) {
        let addr = buf + i * core::mem::size_of::<slopos_abi::syscall::UserTaskEntry>() as u64;
        let Ok(ptr) = UserPtr::<slopos_abi::syscall::UserTaskEntry>::try_new(addr) else {
            continue;
        };
        let Some(Ok(entry)) = with_user_process_context(plain_pid, || copy_from_user(ptr)) else {
            continue;
        };
        itself |= entry.task_id == plain_id;
        other_uid |= entry.task_id == privileged_id && entry.uid == 4242;
        kernel_task |=
            task_find_by_id(entry.task_id).is_some_and(|t| t.flags & TASK_FLAG_USER_MODE == 0);
    }

    drop(plain_guard);
    task_terminate(plain_id);
    task_terminate(privileged_id);
    assert_test!(itself, "a task could not see itself");
    assert_test!(
        other_uid,
        "a task it may not signal was hidden, or reported without its uid"
    );
    assert_test!(kernel_task, "a kernel task was hidden");
    pass!()
}

/// `kconsole` prints every task and CPU, so a task outside `SysInspect` is
/// refused before anything is queued, informational key or not.
pub fn test_kconsole_needs_sys_inspect() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let plain_id = create_test_user_task();
    assert_test!(plain_id != INVALID_TASK_ID, "failed to create plain task");
    let inspector_id = create_test_user_task_holding(CAP_UNIVERSAL | Capability::SysInspect.bit());
    assert_test!(
        inspector_id != INVALID_TASK_ID,
        "failed to create inspector"
    );
    let plain_guard = assert_some!(task_find_by_id(plain_id), "plain lookup failed");
    let inspector_guard = assert_some!(task_find_by_id(inspector_id), "inspector lookup failed");
    let Some(plain_pid) = plain_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return fail!("plain caller has no fd table");
    };
    let Some(inspector_pid) = inspector_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return fail!("inspector has no fd table");
    };
    let entry = assert_some!(
        crate::syscall::handlers::syscall_lookup(slopos_abi::syscall::SYSCALL_KCONSOLE),
        "kconsole is not registered"
    );

    let help_runs = slopos_ostd::kconsole::runs(b'h');
    let mut frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    frame.regs_mut().rdi = u64::from(b'h');
    let _ = with_user_process_context(plain_pid, || {
        crate::syscall::dispatch::dispatch_entry(entry, &plain_guard, &mut *frame)
    });
    let answered = frame.rax();
    let runs_after = slopos_ostd::kconsole::runs(b'h');

    // A key no byte can name: past the gate, the handler answers ENOENT
    // without queueing anything.
    let mut control: KBox<UserContext> = KBox::zeroed().expect("alloc");
    control.regs_mut().rdi = 0x100;
    let _ = with_user_process_context(inspector_pid, || {
        crate::syscall::dispatch::dispatch_entry(entry, &inspector_guard, &mut *control)
    });
    let control_answered = control.rax();

    drop(plain_guard);
    drop(inspector_guard);
    task_terminate(plain_id);
    task_terminate(inspector_id);
    assert_eq_test!(
        answered,
        slopos_abi::Errno::EPERM.as_u64(),
        "a task without SysInspect ran kconsole"
    );
    assert_eq_test!(
        runs_after,
        help_runs,
        "a refused kconsole call still queued its command"
    );
    assert_eq_test!(
        control_answered,
        slopos_abi::Errno::ENOENT.as_u64(),
        "a SysInspect holder was not let past the gate"
    );
    pass!()
}

slopos_testing::stest!(
    name = test_process_list_excludes_exited_tasks,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_process_list_reports_every_task,
    suite = syscall_core
);
slopos_testing::stest!(name = test_kconsole_needs_sys_inspect, suite = syscall_core);

/// Dispatch through the table entry, so the capability gate is in the path.
/// `None` when the call could not be staged.
fn dispatch_gated(
    task: &slopos_sched::task::TaskRef,
    table: FdTable,
    sysno: u64,
    args: [u64; 4],
) -> Option<u64> {
    let entry = syscall_lookup(sysno)?;
    let mut frame = zero_frame_boxed();
    frame.regs_mut().rdi = args[0];
    frame.regs_mut().rsi = args[1];
    frame.regs_mut().rdx = args[2];
    frame.regs_mut().r10 = args[3];
    with_user_process_context(table, || {
        crate::syscall::dispatch::dispatch_entry(entry, task, &mut frame)
    })?;
    Some(frame.rax())
}

/// What an ordinary task reaches: `caps_drop`, `process_list`, `sys_info` and
/// `net_query` need nothing; `kconsole` and `prof_ctl` need `SysInspect`; the
/// four network-control calls need `NetAdmin`. Every refusal is beside a
/// holder of exactly the missing capability being let through, with
/// arguments the handler rejects before it changes anything.
pub fn test_dispatch_gates_follow_the_capability_mask() -> TestResult {
    use slopos_abi::syscall::{
        SYSCALL_CAPS_DROP, SYSCALL_KCONSOLE, SYSCALL_NET_ADDR_CTL, SYSCALL_NET_IFACE_CTL,
        SYSCALL_NET_QUERY, SYSCALL_NET_RESOLVER_SET, SYSCALL_NET_ROUTE_CTL, SYSCALL_PROCESS_LIST,
        SYSCALL_PROF_CTL,
    };

    let _fixture = KernelTestScope::enter();

    let plain_id = create_test_user_task();
    let inspector_id = create_test_user_task_holding(CAP_UNIVERSAL | Capability::SysInspect.bit());
    let admin_id = create_test_user_task_holding(CAP_UNIVERSAL | Capability::NetAdmin.bit());
    let outcome = dispatch_gates_body(plain_id, inspector_id, admin_id);
    for id in [plain_id, inspector_id, admin_id] {
        if id != INVALID_TASK_ID {
            task_terminate(id);
        }
    }
    return match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    };

    /// What one principal must be answered.
    #[derive(Clone, Copy)]
    enum Want {
        Is(u64),
        Not(u64),
        Within(u64, u64),
        Skip,
    }

    fn dispatch_gates_body(
        plain_id: u32,
        inspector_id: u32,
        admin_id: u32,
    ) -> Result<(), &'static str> {
        let lookup = |id: u32| {
            let task = task_find_by_id(id).ok_or("failed to create a user task")?;
            let table = task
                .process()
                .as_deref()
                .and_then(FdTable::of)
                .ok_or("a user task has no fd table")?;
            Ok::<_, &'static str>((task, table))
        };
        /// Placeholder for the ordinary task's mapped page, above any user address.
        const BUF: u64 = u64::MAX - 0xfff;
        const ENTRIES: u64 =
            (4096 / core::mem::size_of::<slopos_abi::syscall::UserTaskEntry>()) as u64;
        const EPERM: Want = Want::Is(slopos_abi::Errno::EPERM.as_u64());
        const EINVAL: Want = Want::Is(slopos_abi::Errno::EINVAL.as_u64());
        const PASSED: Want = Want::Not(slopos_abi::Errno::EPERM.as_u64());
        const SKIP: Want = Want::Skip;
        // Columns: the ordinary task, the SysInspect holder, the NetAdmin
        // holder. Only the ordinary task's table holds `BUF`.
        const ROWS: &[(u64, [u64; 4], [Want; 3])] = &[
            (
                SYSCALL_CAPS_DROP,
                [0; 4],
                [Want::Is(CAP_UNIVERSAL), SKIP, SKIP],
            ),
            (
                SYSCALL_PROCESS_LIST,
                [BUF, ENTRIES, 0, 0],
                [Want::Within(1, ENTRIES), SKIP, SKIP],
            ),
            (SYSCALL_SYS_INFO, [BUF, 0, 0, 0], [Want::Is(0), SKIP, SKIP]),
            (SYSCALL_NET_QUERY, [u32::MAX as u64, 0, 0, 0], [EINVAL; 3]),
            (
                SYSCALL_KCONSOLE,
                [0x100, 0, 0, 0],
                [EPERM, Want::Is(slopos_abi::Errno::ENOENT.as_u64()), EPERM],
            ),
            (
                SYSCALL_PROF_CTL,
                [u64::MAX, 0, 0, 0],
                [EPERM, PASSED, EPERM],
            ),
            (
                SYSCALL_NET_IFACE_CTL,
                [0, u32::MAX as u64, 0, 0],
                [EPERM, EPERM, EINVAL],
            ),
            (SYSCALL_NET_ADDR_CTL, [0; 4], [EPERM, EPERM, EINVAL]),
            (SYSCALL_NET_ROUTE_CTL, [0; 4], [EPERM, EPERM, EINVAL]),
            (SYSCALL_NET_RESOLVER_SET, [0; 4], [EPERM, EPERM, EINVAL]),
        ];

        let principals = [lookup(plain_id)?, lookup(inspector_id)?, lookup(admin_id)?];
        let buf = map_user_rw_page(principals[0].1).ok_or("could not map a user page")?;
        for (sysno, args, wants) in ROWS {
            let args = args.map(|arg| if arg == BUF { buf } else { arg });
            for ((task, table), want) in principals.iter().zip(wants) {
                if matches!(want, Want::Skip) {
                    continue;
                }
                let got = dispatch_gated(task, *table, *sysno, args)
                    .ok_or("could not dispatch the call")?;
                let ok = match *want {
                    Want::Is(v) => got == v,
                    Want::Not(v) => got != v,
                    Want::Within(lo, hi) => (lo..=hi).contains(&got),
                    Want::Skip => true,
                };
                if !ok {
                    klog_info!(
                        "syscall {:#x} answered {:#x} to a task holding {:#x}",
                        sysno,
                        got,
                        slopos_ostd::task::ops::task_caps(task)
                    );
                    return Err("a capability gate answered against the caller's mask");
                }
            }
        }
        Ok(())
    }
}

slopos_testing::stest!(
    name = test_dispatch_gates_follow_the_capability_mask,
    suite = syscall_core
);

/// `caps_get` answers an ordinary caller any user task's mask, which is what
/// the signal rule weighs, and names no kernel task.
pub fn test_caps_get_reads_any_user_task() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let held = CAP_UNIVERSAL | Capability::SysInspect.bit();
    let plain_id = create_test_user_task();
    let holder_id = create_test_user_task_holding(held);
    let outcome = caps_get_body(plain_id, holder_id, held);
    for id in [plain_id, holder_id] {
        if id != INVALID_TASK_ID {
            task_terminate(id);
        }
    }
    return match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    };

    fn caps_get_body(plain_id: u32, holder_id: u32, held: u64) -> Result<(), &'static str> {
        use slopos_abi::syscall::SYSCALL_CAPS_GET;
        let task = task_find_by_id(plain_id).ok_or("failed to create a user task")?;
        let table = task
            .process()
            .as_deref()
            .and_then(FdTable::of)
            .ok_or("a user task has no fd table")?;
        let esrch = slopos_abi::Errno::ESRCH.as_u64();
        let mut kernel_task = None;
        slopos_sched::task::task_for_each_active(|task| {
            let user = task.flags & slopos_abi::task::TASK_FLAG_USER_MODE != 0;
            if kernel_task.is_none() && !user && !matches!(task.task_id, 0 | INVALID_TASK_ID) {
                kernel_task = Some(task.task_id);
            }
        });
        let kernel_task = kernel_task.ok_or("no kernel task is running")?;
        let cases = [
            (u64::from(holder_id), held),
            (u64::from(plain_id), CAP_UNIVERSAL),
            (u64::from(kernel_task), esrch),
            (0, esrch),
            (u64::from(INVALID_TASK_ID), esrch),
            ((1 << 32) | u64::from(holder_id), esrch),
        ];
        for (pid, want) in cases {
            let got = dispatch_gated(&task, table, SYSCALL_CAPS_GET, [pid, 0, 0, 0])
                .ok_or("could not dispatch the call")?;
            if got != want {
                klog_info!("caps_get({:#x}) answered {:#x}, want {:#x}", pid, got, want);
                return Err("caps_get answered other than the task's mask");
            }
        }
        Ok(())
    }
}

slopos_testing::stest!(
    name = test_caps_get_reads_any_user_task,
    suite = syscall_core
);

pub fn test_process_memory_reports_the_caller() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let task_id = create_test_user_task();
    let outcome = process_memory_body(task_id);
    if task_id != INVALID_TASK_ID {
        task_terminate(task_id);
    }
    return match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    };

    fn process_memory_body(task_id: u32) -> Result<(), &'static str> {
        use slopos_abi::syscall::{SYSCALL_PROCESS_MEMORY, UserProcessMemory};
        const ENTRY: u64 = core::mem::size_of::<UserProcessMemory>() as u64;
        const ENTRIES: u64 = 4096 / ENTRY;

        let task = task_find_by_id(task_id).ok_or("failed to create a user task")?;
        let table = task
            .process()
            .as_deref()
            .and_then(FdTable::of)
            .ok_or("a user task has no fd table")?;
        let buf = map_user_rw_page(table).ok_or("could not map a user page")?;
        let count = dispatch_gated(&task, table, SYSCALL_PROCESS_MEMORY, [buf, ENTRIES, 0, 0])
            .ok_or("could not dispatch the call")?;
        if count == 0 || count >= ENTRIES {
            klog_info!("process_memory answered {:#x}", count);
            return Err("process_memory listed no process, or filled the page");
        }
        let mut entries = slopos_ostd::KVec::<UserProcessMemory>::new();
        for i in 0..count {
            let entry: UserProcessMemory =
                user_copy_in(table, buf + i * ENTRY).ok_or("could not read an entry back")?;
            if entries
                .iter()
                .any(|seen| seen.process_id == entry.process_id)
            {
                return Err("process_memory listed a process twice");
            }
            entries.push(entry).map_err(|_| "entry alloc")?;
        }
        let caller = entries
            .iter()
            .find(|entry| entry.process_id == task.process_id)
            .ok_or("process_memory did not list the caller")?;
        if caller.resident_pages == 0 {
            return Err("the caller's mapped page is not resident");
        }
        if caller.peak_resident_pages < caller.resident_pages {
            return Err("the peak is below what is resident now");
        }
        Ok(())
    }
}

slopos_testing::stest!(
    name = test_process_memory_reports_the_caller,
    suite = syscall_core
);

/// `caps_drop` is total and process-wide: it never fails, takes exactly what
/// it names from every thread of the process, and a thread registered after
/// the drop is born without it even if its creator's mask had not yet been
/// narrowed when it was copied.
pub fn test_caps_drop_is_total_and_process_wide() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let held = CAP_UNIVERSAL | Capability::NetAdmin.bit() | Capability::RawBlock.bit();
    let leader_id = create_test_user_task_holding(held);
    if leader_id == INVALID_TASK_ID {
        return fail!("failed to create the leader");
    }
    let mut threads = [INVALID_TASK_ID; 2];
    let outcome = caps_drop_body(leader_id, held, &mut threads);
    for id in threads.into_iter().chain([leader_id]) {
        if id != INVALID_TASK_ID {
            task_terminate(id);
        }
    }
    return match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    };

    fn caps_drop_body(
        leader_id: u32,
        held: u64,
        threads: &mut [u32; 2],
    ) -> Result<(), &'static str> {
        use slopos_ostd::task::ops::{task_caps, task_set_caps};
        use slopos_sched::task::process_drop_caps;

        let net = Capability::NetAdmin.bit();
        let leader = task_find_by_id(leader_id).ok_or("leader vanished")?;
        let spawn_thread = |slot: &mut u32| {
            let flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD;
            let id = task_clone(&leader, None, flags, 0, 0, 0, 0)
                .map_err(|_| "could not clone a thread")?;
            *slot = id;
            task_set_state(id, TaskStatus::Blocked);
            task_find_by_id(id).ok_or("a cloned thread vanished")
        };
        let sibling = spawn_thread(&mut threads[0])?;
        if task_caps(&sibling) != held {
            return Err("a thread did not start with its creator's mask");
        }

        let kept = held & !net;
        if process_drop_caps(&leader, net) != kept {
            return Err("dropping a held bit did not answer the remaining mask");
        }
        if task_caps(&leader) != kept || task_caps(&sibling) != kept {
            return Err("a dropped bit survived on a thread of the process");
        }
        let recorded = leader.process().map_or(0, |process| process.dropped_caps());
        if recorded & net == 0 {
            return Err("the process did not record the drop");
        }

        for (mask, what) in [
            (Capability::Power.bit(), "an unheld bit"),
            (!CAP_MASK_ALL, "bits no capability names"),
            (net, "the same bit twice"),
            (0, "nothing"),
        ] {
            if process_drop_caps(&leader, mask) != kept || task_caps(&sibling) != kept {
                klog_info!("dropping {} changed what the process holds", what);
                return Err("a drop took something it did not name");
            }
        }

        // As if the clone copied the creator's mask before the drop landed:
        // only registration stands between the new thread and the bit.
        task_set_caps(&leader, held);
        let late = spawn_thread(&mut threads[1])?;
        task_set_caps(&leader, kept);
        if task_caps(&late) != kept {
            return Err("a thread registered after the drop was not born without it");
        }

        if process_drop_caps(&leader, u64::MAX) != 0 {
            return Err("dropping every bit left something held");
        }
        if task_caps(&sibling) != 0 || task_caps(&late) != 0 {
            return Err("dropping every bit spared a thread");
        }
        Ok(())
    }
}

slopos_testing::stest!(
    name = test_caps_drop_is_total_and_process_wide,
    suite = syscall_core
);

/// `waitpid(-1)` reaps whichever child exited, without being told which.
pub fn test_waitpid_any_reaps_an_unnamed_child() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent task");
    let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");
    let Some(parent_pid) = parent_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return fail!("parent has no fd table");
    };

    // POSIX spells "nothing ready" as a zero return, not an error, and a
    // supervisor loop keys on the difference from `ECHILD`.
    let wait_any = |options: u64| -> u64 {
        let mut frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
        frame.regs_mut().rdi = u32::MAX as u64;
        frame.regs_mut().rdx = options;
        let _ = with_user_process_context(parent_pid, || {
            crate::syscall::dispatch::dispatch_handler(syscall_wait4, &parent_guard, &mut *frame)
        });
        frame.rax()
    };

    assert_eq_test!(
        wait_any(slopos_abi::signal::WNOHANG as u64),
        slopos_abi::Errno::ECHILD.as_u64(),
        "wait-any with no children must be ECHILD"
    );

    let child_id = create_test_user_task();
    assert_test!(child_id != INVALID_TASK_ID, "failed to create child task");
    assert_test!(
        slopos_sched::task::task_set_parent(child_id, parent_id),
        "could not parent the child"
    );

    assert_eq_test!(
        wait_any(slopos_abi::signal::WNOHANG as u64),
        0,
        "wait-any with a live child must report nothing ready, not ECHILD"
    );

    task_terminate(child_id);
    assert_eq_test!(
        task_find_by_id(child_id).map(|t| t.status()),
        Some(TaskStatus::Zombie),
        "the child did not become a Zombie"
    );

    let rc = wait_any(slopos_abi::signal::WNOHANG as u64);
    assert_test!(
        rc != 0 && rc != slopos_abi::Errno::ECHILD.as_u64(),
        "wait-any did not reap an exited child"
    );
    assert_test!(
        !matches!(
            task_find_by_id(child_id).map(|t| t.status()),
            Some(TaskStatus::Zombie)
        ),
        "the child stayed a Zombie after being reaped"
    );

    drop(parent_guard);
    task_terminate(parent_id);
    pass!()
}

/// An explicit `SIGCHLD = SIG_IGN` parent gets no zombies (POSIX
/// `SA_NOCLDWAIT`). SlopOS maps SIGCHLD's *default* action to Ignore, so keying
/// the skip on the effective disposition would leave `waitpid` nothing to reap.
pub fn test_sigchld_ignore_skips_the_zombie_state() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let exit_status_of = |handler: u64| -> Option<TaskStatus> {
        let parent_id = create_test_user_task();
        if parent_id == INVALID_TASK_ID {
            return None;
        }
        {
            let parent_guard = task_find_by_id(parent_id)?;
            parent_guard.set_signal_action(
                (SIGCHLD - 1) as usize,
                SignalAction {
                    handler,
                    mask: 0,
                    flags: 0,
                    restorer: 0,
                },
            );
        }
        let child_id = create_test_user_task();
        if child_id == INVALID_TASK_ID {
            return None;
        }
        if !slopos_sched::task::task_set_parent(child_id, parent_id) {
            return None;
        }
        task_terminate(child_id);
        let status = task_find_by_id(child_id).map(|t| t.status());
        task_terminate(parent_id);
        status
    };

    assert_eq_test!(
        exit_status_of(SIG_DFL),
        Some(TaskStatus::Zombie),
        "a default-disposition parent lost its child's exit status"
    );

    // An explicit SIG_IGN declares the parent will never reap, so a receipt
    // would be held forever.
    assert_test!(
        !matches!(exit_status_of(SIG_IGN), Some(TaskStatus::Zombie)),
        "a SIG_IGN parent still accumulated a zombie"
    );

    pass!()
}

/// Each unreaped receipt pins a `Task`, a 32 KiB kernel stack, a 16 KiB data
/// stack and a registry slot, so an unbounded set ends in spawn failure.
pub fn test_zombie_budget_is_enforced_per_parent() -> TestResult {
    let _fixture = KernelTestScope::enter();

    // `budget + 1` consecutive spawns share a registry and allocator with earlier tests.
    task::task_graveyard_drain();
    slopos_ostd::sync::rcu_barrier();

    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent task");

    let budget = slopos_sched::task::MAX_ZOMBIES_PER_PARENT;
    let mut spawned = 0usize;
    for _ in 0..(budget + 8) {
        let child_id = create_test_user_task();
        if child_id == INVALID_TASK_ID {
            break;
        }
        if !slopos_sched::task::task_set_parent(child_id, parent_id) {
            task_terminate(child_id);
            break;
        }
        task_terminate(child_id);
        spawned += 1;
    }
    if spawned <= budget {
        klog_info!(
            "zombie budget: {} of the {} children needed could be created; the budget \
             was never reached, so this run observed nothing",
            spawned,
            budget + 1
        );
        task_terminate(parent_id);
        return TestResult::Skipped;
    }

    let held = {
        let parent_guard = assert_some!(task_find_by_id(parent_id), "parent lookup failed");
        parent_guard.children_len()
    };
    assert_test!(
        held <= budget,
        "a parent retained more unreaped children than the budget allows"
    );

    task_terminate(parent_id);
    pass!()
}

/// A person's zombie holds one of their tasks until it is reaped, beside
/// every parent's budget: what they leave unreaped stays within their share.
pub fn test_a_person_s_zombie_holds_their_task_until_the_reap() -> TestResult {
    use slopos_abi::quota::ResourceKind;
    use slopos_ostd::process::Cred;
    use slopos_ostd::process::quota::{person_account, stats};
    let _fixture = KernelTestScope::enter();
    task::task_graveyard_drain();
    slopos_ostd::sync::rcu_barrier();

    let uid = slopos_abi::fs::SESSION_UID;
    let person = person_account(uid);
    let held = || stats(person, ResourceKind::Task).map_or(0, |s| s.used);
    let parent_id = create_test_user_task();
    assert_test!(parent_id != INVALID_TASK_ID, "failed to create parent task");
    let before = held();
    let user_entry = slopos_sched::task::task_entry_from_kernel_va(PROCESS_CODE_START_VA as u64);
    let child = task::task_build_in(
        b"PersonZombie",
        user_entry,
        ptr::null_mut(),
        1,
        TASK_FLAG_USER_MODE,
        person,
    )
    .and_then(task::task_commit);
    let Some(child) = child else {
        task_terminate(parent_id);
        return fail!("failed to create the person's task");
    };
    let child_id = child.task_id;
    let made_theirs = child
        .process()
        .is_some_and(|process| process.change_cred(|_| Ok(Cred::of(uid, uid))).is_ok());
    let parented = slopos_sched::task::task_set_parent(child_id, parent_id);
    let live = held();
    task_terminate(child_id);
    let zombie = held();
    let charged = child.status() == TaskStatus::Zombie && child.has_zombie_charge();
    drop(child);
    task_terminate(parent_id);
    let reaped = held();
    assert_test!(made_theirs && parented, "the child is not the person's");
    assert_eq_test!(live, before + 1, "the live task is the person's");
    assert_test!(charged, "the zombie holds no task of the person's");
    assert_eq_test!(zombie, live, "the zombie keeps the task its process held");
    assert_eq_test!(reaped, before, "the reap gives it back");
    pass!()
}

slopos_testing::stest!(
    name = test_a_person_s_zombie_holds_their_task_until_the_reap,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_waitpid_any_reaps_an_unnamed_child,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_sigchld_ignore_skips_the_zombie_state,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_zombie_budget_is_enforced_per_parent,
    suite = syscall_core
);

/// An AF_UNIX socket fd must not travel through SCM_RIGHTS.
///
/// Passing a socket into its own pair builds a reference cycle nothing
/// collects: the endpoint's slot is freed only when the last `FileRef` drops,
/// and the queue holding that reference is owned by the endpoint itself. Each
/// cycle permanently leaks socket slots until AF_UNIX — and therefore the
/// compositor connection — is denied to every process.
pub fn test_unix_scm_rights_refuses_socket_fd() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let Some(task) = OwnedTask::user() else {
        return fail!("task creation failed");
    };
    let Some(pid) = task_find_by_id(task.id())
        .and_then(|task| task.process())
        .as_deref()
        .and_then(FdTable::of)
    else {
        return TestResult::Fail;
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => return fail!("could not create connected pair"),
    };
    let _srv = OwnedFd::new(pid, srv_fd);
    let _cli = OwnedFd::new(pid, cli_fd);

    let alias = slopos_fs::fileio_clone_file_ref(pid, cli_fd).expect("clone_file_ref failed");
    let refused = slopos_fs::LeafFileRef::try_new(alias);
    let is_refused = refused.is_err();
    drop(refused.err());

    assert_test!(
        is_refused,
        "an AF_UNIX socket must not be accepted for ancillary transfer"
    );
    pass!()
}

/// The same refusal must cover a ring, which the socket-only rule misses.
///
/// A ring's in-flight rows own a `FileRef` each, so a ring passed over
/// AF_UNIX while holding an in-flight reference to that same socket closes
/// exactly the cycle the socket rule was written to prevent. This is the
/// vector io_uring spent five years discovering.
pub fn test_unix_scm_rights_refuses_ring_fd() -> TestResult {
    use slopos_abi::file_ops::{FdContainment, FileKind, file_kind_containment};

    assert_test!(
        file_kind_containment(FileKind::Ring) == FdContainment::Container,
        "a ring owns in-flight file references and must not be transferable"
    );
    assert_test!(
        file_kind_containment(FileKind::Socket) == FdContainment::Container,
        "a socket owns ancillary file references"
    );
    assert_test!(
        file_kind_containment(FileKind::Memfd) == FdContainment::Leaf,
        "a memfd owns no descriptions and must stay transferable"
    );
    pass!()
}

slopos_testing::stest!(
    name = test_unix_scm_rights_refuses_socket_fd,
    suite = syscall_net
);
slopos_testing::stest!(
    name = test_unix_scm_rights_refuses_ring_fd,
    suite = syscall_net
);

/// Byte offsets of one user page's `sendmsg`/`recvmsg` scratch. Every slot is
/// 8-aligned, which `MsgHdr`, `CmsgHdr` and `UserIovec` all require, and the
/// two data slots per direction are 64 bytes apart so a kernel that read one
/// segment and ran off its end would copy padding rather than the other half.
struct MsgScratch {
    iov: u64,
    head: u64,
    tail: u64,
    ctl: u64,
    hdr: u64,
}

impl MsgScratch {
    const fn at(base: u64) -> Self {
        Self {
            iov: base,
            head: base + 0x40,
            tail: base + 0x80,
            ctl: base + 0xc0,
            hdr: base + 0x100,
        }
    }
}

fn write_user_bytes(table: FdTable, addr: u64, data: &[u8]) -> bool {
    let Ok(bytes) = slopos_ostd::user::ptr::UserBytes::try_new(addr, data.len()) else {
        return false;
    };
    with_user_process_context(table, || {
        slopos_mm::user_copy::copy_bytes_to_user(bytes, data).is_ok()
    })
    .unwrap_or(false)
}

fn read_user_bytes(table: FdTable, addr: u64, out: &mut [u8]) -> bool {
    let Ok(bytes) = slopos_ostd::user::ptr::UserBytes::try_new(addr, out.len()) else {
        return false;
    };
    with_user_process_context(table, || {
        slopos_mm::user_copy::copy_bytes_from_user(bytes, out).is_ok()
    })
    .unwrap_or(false)
}

/// Stage the send side: two non-adjacent 4-byte segments and one `SCM_RIGHTS`
/// item naming `fd`.
#[inline(never)]
fn stage_sendmsg(table: FdTable, s: &MsgScratch, fd: i32) -> bool {
    use slopos_abi::fs::UserIovec;
    use slopos_abi::syscall::{
        CMSG_DATA_OFFSET, CmsgHdr, MsgHdr, SCM_RIGHTS, SOL_SOCKET, cmsg_len,
    };

    let iov = [
        UserIovec {
            iov_base: s.head,
            iov_len: 4,
        },
        UserIovec {
            iov_base: s.tail,
            iov_len: 4,
        },
    ];
    let cmsg = CmsgHdr {
        cmsg_len: cmsg_len(core::mem::size_of::<i32>()) as u64,
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
    };
    let hdr = MsgHdr {
        msg_iov: s.iov,
        msg_iovlen: 2,
        msg_control: s.ctl,
        msg_controllen: cmsg_len(core::mem::size_of::<i32>()) as u64,
        ..MsgHdr::default()
    };

    user_copy_out(table, s.iov, &iov)
        && write_user_bytes(table, s.head, b"HEAD")
        && write_user_bytes(table, s.tail, b"TAIL")
        && user_copy_out(table, s.ctl, &cmsg)
        && user_copy_out(table, s.ctl + CMSG_DATA_OFFSET as u64, &fd)
        && user_copy_out(table, s.hdr, &hdr)
}

/// Stage the receive side: a 3-byte segment and a 5-byte one, 64 bytes apart,
/// plus a control buffer with room for the kernel's whole `SCM_MAX_FDS` cap.
#[inline(never)]
fn stage_recvmsg(table: FdTable, s: &MsgScratch) -> bool {
    use slopos_abi::fs::UserIovec;
    use slopos_abi::syscall::{MsgHdr, SCM_MAX_FDS, cmsg_space};

    let iov = [
        UserIovec {
            iov_base: s.head,
            iov_len: 3,
        },
        UserIovec {
            iov_base: s.tail,
            iov_len: 5,
        },
    ];
    let hdr = MsgHdr {
        msg_iov: s.iov,
        msg_iovlen: 2,
        msg_control: s.ctl,
        msg_controllen: cmsg_space(SCM_MAX_FDS * core::mem::size_of::<i32>()) as u64,
        ..MsgHdr::default()
    };
    user_copy_out(table, s.iov, &iov) && user_copy_out(table, s.hdr, &hdr)
}

/// `sendmsg`/`recvmsg` over Linux's `msghdr`: a real iovec array the kernel
/// must walk, and a 16-byte `cmsghdr` whose payload starts at +16.
///
/// Three offsets are under test: `msg_iov` at 16, `msg_controllen` at 40, and
/// `CMSG_DATA` at +16 rather than +12. Splitting the payload across two
/// non-adjacent segments is what tells a real walk from a header that carries
/// one segment inline — a kernel that honoured only `msg_iov[0]` would pass a
/// one-segment test and fail this. The delivered descriptor is resolved back
/// to the sender's memfd, so a control buffer read at the wrong offset cannot
/// pass by luck.
pub fn test_sendmsg_recvmsg_linux_layouts() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let Some(task) = OwnedTask::user() else {
        return fail!("task creation failed");
    };
    let task_guard = assert_some!(task_find_by_id(task.id()), "task lookup failed");
    let Some(pid) = task_guard.process().as_deref().and_then(FdTable::of) else {
        return fail!("no fd table");
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => return fail!("could not create connected pair"),
    };
    let _srv = OwnedFd::new(pid, srv_fd);
    let _cli = OwnedFd::new(pid, cli_fd);

    // A memfd is a leaf description, so it is the one kind the ancillary path
    // accepts, and its handle is what identifies the delivered fd below.
    let (mfd_handle, mfd_ops, mfd_backing) =
        match slopos_mm::memfd::memfd_create(slopos_ostd::process::quota::root()) {
            Some(h) => h,
            None => return fail!("memfd_create failed"),
        };
    let mfd_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        pid,
        mfd_ops,
        mfd_handle,
        Some(mfd_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );
    let Some(_mfd) = OwnedFd::new(pid, mfd_fd) else {
        return fail!("memfd fd install failed");
    };

    let Some(page) = map_user_rw_page(pid) else {
        return fail!("could not map a user page");
    };
    let send = MsgScratch::at(page);
    let recv = MsgScratch::at(page + 0x800);
    assert_test!(
        stage_sendmsg(pid, &send, mfd_fd) && stage_recvmsg(pid, &recv),
        "could not stage the message headers"
    );

    let mut frame = zero_frame_boxed();
    frame.regs_mut().rdi = srv_fd as u64;
    frame.regs_mut().rsi = send.hdr;
    frame.regs_mut().rdx = 0;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            crate::syscall::net_handlers::syscall_sendmsg,
            &task_guard,
            &mut *frame,
        )
    });
    assert_eq_test!(frame.rax(), 8, "sendmsg must gather both segments");

    frame.regs_mut().rdi = cli_fd as u64;
    frame.regs_mut().rsi = recv.hdr;
    frame.regs_mut().rdx = 0;
    let _ = with_user_process_context(pid, || {
        crate::syscall::dispatch::dispatch_handler(
            crate::syscall::net_handlers::syscall_recvmsg,
            &task_guard,
            &mut *frame,
        )
    });
    assert_eq_test!(frame.rax(), 8, "recvmsg must scatter into both segments");

    let check = verify_recvmsg_payload(pid, &recv);
    if check.is_failure() {
        return check;
    }
    verify_recvmsg_control(pid, &recv, mfd_handle)
}

/// The data half of [`test_sendmsg_recvmsg_linux_layouts`], split out because
/// its assertions' format temporaries put the whole test past the 2 KiB frame
/// cap the `stack-sizes` ELF gate enforces.
#[inline(never)]
fn verify_recvmsg_payload(table: FdTable, recv: &MsgScratch) -> TestResult {
    use slopos_abi::syscall::MsgHdr;
    use slopos_abi::syscall::cmsg_space;

    let mut got = [0u8; 8];
    assert_test!(
        read_user_bytes(table, recv.head, &mut got[..3])
            && read_user_bytes(table, recv.tail, &mut got[3..]),
        "could not read the received segments back"
    );
    assert_test!(
        &got == b"HEADTAIL",
        "the payload did not land split across both receive segments"
    );

    let out_hdr: MsgHdr = assert_some!(user_copy_in(table, recv.hdr), "msghdr readback");
    assert_eq_test!(
        out_hdr.msg_controllen,
        cmsg_space(core::mem::size_of::<i32>()) as u64,
        "msg_controllen must report one item's CMSG_SPACE"
    );
    assert_eq_test!(out_hdr.msg_flags, 0, "nothing was truncated");
    assert_eq_test!(out_hdr.msg_namelen, 0, "AF_UNIX recv reports no address");
    pass!()
}

/// The ancillary half: the `cmsghdr` shape and that `CMSG_DATA` at +16 holds
/// the sender's own memfd rather than whatever a wrong offset would read.
#[inline(never)]
fn verify_recvmsg_control(table: FdTable, recv: &MsgScratch, mfd_handle: usize) -> TestResult {
    use slopos_abi::syscall::cmsg_len;
    use slopos_abi::syscall::{CMSG_DATA_OFFSET, CmsgHdr, SCM_RIGHTS, SOL_SOCKET};

    let out_cmsg: CmsgHdr = assert_some!(user_copy_in(table, recv.ctl), "cmsghdr readback");
    assert_eq_test!(
        out_cmsg.cmsg_len,
        cmsg_len(core::mem::size_of::<i32>()) as u64,
        "cmsg_len must be CMSG_LEN(sizeof(int))"
    );
    assert_eq_test!(out_cmsg.cmsg_level, SOL_SOCKET, "cmsg_level");
    assert_eq_test!(out_cmsg.cmsg_type, SCM_RIGHTS, "cmsg_type");

    let delivered: i32 = assert_some!(
        user_copy_in(table, recv.ctl + CMSG_DATA_OFFSET as u64),
        "fd readback"
    );
    let Some(_delivered) = OwnedFd::new(table, delivered) else {
        return fail!("no descriptor at CMSG_DATA (+{})", CMSG_DATA_OFFSET);
    };
    let (kind, handle, _mode) = assert_some!(
        fileio_get_open_file_handle(table, delivered),
        "delivered fd does not resolve"
    );
    assert_test!(
        kind == slopos_abi::file_ops::FileKind::Memfd && handle == mfd_handle,
        "the descriptor at CMSG_DATA must be the sender's memfd (kind {:?}, handle {})",
        kind,
        handle
    );
    pass!()
}

slopos_testing::stest!(
    name = test_sendmsg_recvmsg_linux_layouts,
    suite = syscall_net
);

/// Dispatch one `msghdr` syscall and answer the raw `rax`. Split out so the
/// register frame and the handler's own locals stay out of the caller's frame.
#[inline(never)]
fn dispatch_msg_syscall(
    table: FdTable,
    task: &slopos_sched::task::TaskRef,
    handler: crate::syscall::common::SyscallHandler,
    fd: i32,
    hdr: u64,
) -> u64 {
    let mut frame = zero_frame_boxed();
    frame.regs_mut().rdi = fd as u64;
    frame.regs_mut().rsi = hdr;
    frame.regs_mut().rdx = 0;
    let _ = with_user_process_context(table, || {
        crate::syscall::dispatch::dispatch_handler(handler, task, &mut *frame)
    });
    frame.rax()
}

/// Stage a send whose control buffer holds *two* `SCM_RIGHTS` items, each
/// naming one descriptor, plus one 4-byte data segment.
///
/// The second item sits one `CMSG_ALIGN(cmsg_len)` on from the first — the
/// padded stride `CMSG_NXTHDR` walks by, 24 bytes for a one-descriptor item,
/// not its unpadded 20-byte `cmsg_len`.
#[inline(never)]
fn stage_two_item_send(table: FdTable, s: &MsgScratch, fds: &[i32; 2]) -> bool {
    use slopos_abi::fs::UserIovec;
    use slopos_abi::syscall::{
        CMSG_DATA_OFFSET, CmsgHdr, MsgHdr, SCM_RIGHTS, SOL_SOCKET, cmsg_len, cmsg_space,
    };

    let stride = cmsg_space(core::mem::size_of::<i32>()) as u64;
    let iov = [UserIovec {
        iov_base: s.head,
        iov_len: 4,
    }];
    let cmsg = CmsgHdr {
        cmsg_len: cmsg_len(core::mem::size_of::<i32>()) as u64,
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
    };
    let hdr = MsgHdr {
        msg_iov: s.iov,
        msg_iovlen: 1,
        msg_control: s.ctl,
        msg_controllen: 2 * stride,
        ..MsgHdr::default()
    };

    user_copy_out(table, s.iov, &iov)
        && write_user_bytes(table, s.head, b"TWOS")
        && user_copy_out(table, s.ctl, &cmsg)
        && user_copy_out(table, s.ctl + CMSG_DATA_OFFSET as u64, &fds[0])
        && user_copy_out(table, s.ctl + stride, &cmsg)
        && user_copy_out(table, s.ctl + stride + CMSG_DATA_OFFSET as u64, &fds[1])
        && user_copy_out(table, s.hdr, &hdr)
}

/// Both items' descriptors arrived, in one item, and both are the sender's
/// memfd.
#[inline(never)]
fn verify_two_item_control(table: FdTable, recv: &MsgScratch, mfd_handle: usize) -> TestResult {
    use slopos_abi::syscall::{CMSG_DATA_OFFSET, CmsgHdr, cmsg_len};

    let out_cmsg: CmsgHdr = assert_some!(user_copy_in(table, recv.ctl), "cmsghdr readback");
    // A handler that read the first `cmsghdr` and stopped reports one
    // descriptor here, not two.
    assert_eq_test!(
        out_cmsg.cmsg_len,
        cmsg_len(2 * core::mem::size_of::<i32>()) as u64,
        "both items' descriptors must arrive as one CMSG_LEN(2 * sizeof(int)) item"
    );

    let delivered: [i32; 2] = assert_some!(
        user_copy_in(table, recv.ctl + CMSG_DATA_OFFSET as u64),
        "fd pair readback"
    );
    let Some(_first) = OwnedFd::new(table, delivered[0]) else {
        return fail!("no descriptor for the first control item");
    };
    let Some(_second) = OwnedFd::new(table, delivered[1]) else {
        return fail!("no descriptor for the second control item");
    };
    for fd in delivered {
        let Some((kind, handle, _mode)) = fileio_get_open_file_handle(table, fd) else {
            return fail!("delivered fd {} does not resolve", fd);
        };
        if kind != slopos_abi::file_ops::FileKind::Memfd || handle != mfd_handle {
            return fail!("fd {} is not the sender's memfd (kind {:?})", fd, kind);
        }
    }
    pass!()
}

/// A control buffer with two `SCM_RIGHTS` items delivers both descriptors.
///
/// `scm_rights_fds` walks with `cmsg_nxthdr` rather than reading the first
/// header and stopping, and this is the only test that tells the two apart:
/// every other one stages a single item, which both shapes handle. Both items
/// name the same memfd, so one description is enough to identify what arrived.
pub fn test_sendmsg_walks_every_cmsg_item() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let Some(task) = OwnedTask::user() else {
        return fail!("task creation failed");
    };
    let task_guard = assert_some!(task_find_by_id(task.id()), "task lookup failed");
    let Some(pid) = task_guard.process().as_deref().and_then(FdTable::of) else {
        return fail!("no fd table");
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => return fail!("could not create connected pair"),
    };
    let _srv = OwnedFd::new(pid, srv_fd);
    let _cli = OwnedFd::new(pid, cli_fd);

    let (mfd_handle, mfd_ops, mfd_backing) =
        match slopos_mm::memfd::memfd_create(slopos_ostd::process::quota::root()) {
            Some(h) => h,
            None => return fail!("memfd_create failed"),
        };
    let mfd_fd = slopos_fs::fileio::fileio_open_fd_with_ops(
        pid,
        mfd_ops,
        mfd_handle,
        Some(mfd_backing),
        slopos_fs::fileio::FdFlags::NONE,
    );
    let Some(_mfd) = OwnedFd::new(pid, mfd_fd) else {
        return fail!("memfd fd install failed");
    };

    let Some(page) = map_user_rw_page(pid) else {
        return fail!("could not map a user page");
    };
    let send = MsgScratch::at(page);
    let recv = MsgScratch::at(page + 0x800);
    assert_test!(
        stage_two_item_send(pid, &send, &[mfd_fd, mfd_fd]) && stage_recvmsg(pid, &recv),
        "could not stage the message headers"
    );

    assert_eq_test!(
        dispatch_msg_syscall(
            pid,
            &task_guard,
            crate::syscall::net_handlers::syscall_sendmsg,
            srv_fd,
            send.hdr
        ),
        4,
        "sendmsg must accept a two-item control buffer"
    );
    assert_eq_test!(
        dispatch_msg_syscall(
            pid,
            &task_guard,
            crate::syscall::net_handlers::syscall_recvmsg,
            cli_fd,
            recv.hdr
        ),
        4,
        "recvmsg must return the data that travelled with them"
    );
    verify_two_item_control(pid, &recv, mfd_handle)
}

slopos_testing::stest!(
    name = test_sendmsg_walks_every_cmsg_item,
    suite = syscall_net
);

/// One malformed control buffer and the refusal `sendmsg` must answer for it.
struct CmsgCase {
    controllen: u64,
    cmsg_len: u64,
    level: i32,
    ctype: i32,
    want: slopos_abi::Errno,
    why: &'static str,
}

/// Every refusal `scm_rights_fds` can reach, each from an ordinary
/// `sendmsg(2)` with a well-formed data segment.
///
/// The descriptor payload is left as the mapped page's zeros: every case must
/// be refused before a descriptor number is read at all, so none of them
/// depends on what fd 0 happens to be.
const CMSG_REFUSALS: &[CmsgCase] = &[
    CmsgCase {
        controllen: 24,
        cmsg_len: 8,
        level: slopos_abi::syscall::SOL_SOCKET,
        ctype: slopos_abi::syscall::SCM_RIGHTS,
        want: slopos_abi::Errno::EINVAL,
        why: "a cmsg_len below the 16-byte header",
    },
    CmsgCase {
        controllen: 24,
        cmsg_len: 40,
        level: slopos_abi::syscall::SOL_SOCKET,
        ctype: slopos_abi::syscall::SCM_RIGHTS,
        want: slopos_abi::Errno::EINVAL,
        why: "an item declaring more than the buffer holds",
    },
    CmsgCase {
        controllen: 24,
        cmsg_len: 20,
        level: slopos_abi::syscall::IPPROTO_TCP,
        ctype: slopos_abi::syscall::SCM_RIGHTS,
        want: slopos_abi::Errno::EINVAL,
        why: "a cmsg_level other than SOL_SOCKET",
    },
    CmsgCase {
        controllen: 24,
        cmsg_len: 20,
        level: slopos_abi::syscall::SOL_SOCKET,
        // 2 is Linux's `SCM_CREDENTIALS`: the unimplemented type a real
        // caller is likeliest to reach for.
        ctype: 2,
        want: slopos_abi::Errno::EINVAL,
        why: "a cmsg_type this kernel does not implement",
    },
    CmsgCase {
        controllen: slopos_abi::syscall::cmsg_len(
            (slopos_abi::syscall::SCM_MAX_FDS + 1) * core::mem::size_of::<i32>(),
        ) as u64,
        cmsg_len: slopos_abi::syscall::cmsg_len(
            (slopos_abi::syscall::SCM_MAX_FDS + 1) * core::mem::size_of::<i32>(),
        ) as u64,
        level: slopos_abi::syscall::SOL_SOCKET,
        ctype: slopos_abi::syscall::SCM_RIGHTS,
        want: slopos_abi::Errno::EINVAL,
        why: "one more descriptor than SCM_MAX_FDS",
    },
    CmsgCase {
        controllen: (slopos_mm::user_msghdr::SCM_CONTROLLEN_MAX + 1) as u64,
        cmsg_len: 20,
        level: slopos_abi::syscall::SOL_SOCKET,
        ctype: slopos_abi::syscall::SCM_RIGHTS,
        want: slopos_abi::Errno::ENOBUFS,
        why: "a control buffer one byte past SCM_CONTROLLEN_MAX",
    },
];

/// Stage one [`CmsgCase`]: a single 4-byte data segment and a control buffer
/// holding exactly the case's `cmsghdr`.
#[inline(never)]
fn stage_cmsg_case(table: FdTable, s: &MsgScratch, case: &CmsgCase) -> bool {
    use slopos_abi::fs::UserIovec;
    use slopos_abi::syscall::{CmsgHdr, MsgHdr};

    let iov = [UserIovec {
        iov_base: s.head,
        iov_len: 4,
    }];
    let cmsg = CmsgHdr {
        cmsg_len: case.cmsg_len,
        cmsg_level: case.level,
        cmsg_type: case.ctype,
    };
    let hdr = MsgHdr {
        msg_iov: s.iov,
        msg_iovlen: 1,
        msg_control: s.ctl,
        msg_controllen: case.controllen,
        ..MsgHdr::default()
    };

    user_copy_out(table, s.iov, &iov)
        && write_user_bytes(table, s.head, b"DATA")
        && user_copy_out(table, s.ctl, &cmsg)
        && user_copy_out(table, s.hdr, &hdr)
}

#[inline(never)]
fn run_cmsg_refusal_cases(
    table: FdTable,
    task: &slopos_sched::task::TaskRef,
    fd: i32,
    s: &MsgScratch,
) -> TestResult {
    for case in CMSG_REFUSALS {
        if !stage_cmsg_case(table, s, case) {
            return fail!("could not stage {}", case.why);
        }
        let rax = dispatch_msg_syscall(
            table,
            task,
            crate::syscall::net_handlers::syscall_sendmsg,
            fd,
            s.hdr,
        );
        if rax != case.want.as_u64() {
            return fail!(
                "{} answered {}, want {}",
                case.why,
                rax as i64,
                case.want.as_u64() as i64
            );
        }
    }
    pass!()
}

/// Every control-buffer refusal on the `sendmsg` path, including the cap that
/// bounds the walk itself.
///
/// Each case is a control buffer a process can hand the kernel today, and each
/// refusal branch is the only thing between it and a descriptor number read
/// out of a length the caller chose. The `ENOBUFS` case is the walk's bound:
/// without it, `msg_controllen` alone decides how many `copy_from_user`s of a
/// `cmsghdr` one `sendmsg` performs.
pub fn test_sendmsg_refuses_malformed_cmsg() -> TestResult {
    let _fixture = KernelTestScope::enter();

    let Some(task) = OwnedTask::user() else {
        return fail!("task creation failed");
    };
    let task_guard = assert_some!(task_find_by_id(task.id()), "task lookup failed");
    let Some(pid) = task_guard.process().as_deref().and_then(FdTable::of) else {
        return fail!("no fd table");
    };

    let (srv_fd, cli_fd) = match unix_create_connected_pair(pid) {
        Some(pair) => pair,
        None => return fail!("could not create connected pair"),
    };
    let _srv = OwnedFd::new(pid, srv_fd);
    let _cli = OwnedFd::new(pid, cli_fd);

    let Some(page) = map_user_rw_page(pid) else {
        return fail!("could not map a user page");
    };
    let send = MsgScratch::at(page);
    run_cmsg_refusal_cases(pid, &task_guard, srv_fd, &send)
}

slopos_testing::stest!(
    name = test_sendmsg_refuses_malformed_cmsg,
    suite = syscall_net
);

/// A custody ceiling reached part way through an `SCM_RIGHTS` batch fails the
/// whole send.
///
/// `unix_sendmsg` promises all-or-nothing ancillary delivery, and the
/// `MAX_INFLIGHT_FDS` pre-check does not model the sender's custody charge, so
/// a commit loop that refused one descriptor alone would drop it, report the
/// byte count anyway, and count it in the peer wake. With headroom for one of
/// two descriptors, that shape returns a byte count and leaves `files` empty;
/// the batch reservation makes it `ENOMEM` with both aliases still the
/// caller's.
pub fn test_unix_scm_rights_custody_refusal_is_atomic() -> TestResult {
    use slopos_abi::quota::{QuotaMode, ResourceKind};
    use slopos_net::unix_socket;
    use slopos_ostd::process::quota::{NO_LIMIT, quota_mode, set_limit, set_quota_mode, stats};

    let _fixture = KernelTestScope::enter();

    let Some(task) = OwnedTask::user() else {
        return fail!("task creation failed");
    };
    let Some(process) = task_find_by_id(task.id()).and_then(|task| task.process()) else {
        return fail!("no process");
    };
    let account = process.account();
    let Some(pid) = FdTable::of(&process) else {
        return fail!("no fd table");
    };

    let Some(pair) = RawUnixPair::create() else {
        return fail!("could not create connected pair");
    };

    let (mfd_handle, mfd_ops, mfd_backing) =
        match slopos_mm::memfd::memfd_create(slopos_ostd::process::quota::root()) {
            Some(triple) => triple,
            None => return fail!("memfd_create failed"),
        };
    let Some(mfd) = OwnedFd::new(
        pid,
        slopos_fs::fileio::fileio_open_fd_with_ops(
            pid,
            mfd_ops,
            mfd_handle,
            Some(mfd_backing),
            slopos_fs::fileio::FdFlags::NONE,
        ),
    ) else {
        return fail!("memfd fd install failed");
    };

    let mut files: slopos_ostd::KVec<slopos_fs::LeafFileRef> =
        match slopos_ostd::KVec::with_capacity(2) {
            Ok(v) => v,
            Err(_) => return fail!("alias vec alloc"),
        };
    for _ in 0..2 {
        let Some(alias) = slopos_fs::fileio_clone_file_ref(pid, mfd.fd) else {
            return fail!("clone failed");
        };
        let Ok(leaf) = slopos_fs::LeafFileRef::try_new(alias) else {
            return fail!("a memfd is a leaf");
        };
        if files.push(leaf).is_err() {
            return fail!("alias push failed");
        }
    }

    let before = stats(account, ResourceKind::Custody).map_or(0, |s| s.used);
    let saved_limit = stats(account, ResourceKind::Custody).map_or(NO_LIMIT, |s| s.limit);
    // A ceiling only refuses under `Enforce`; `Warn` grants and counts, which
    // would exercise the commit loop with a charge that succeeded.
    let saved_mode = quota_mode();
    set_quota_mode(QuotaMode::Enforce);
    set_limit(account, ResourceKind::Custody, before + 1);
    let rc = unix_socket::unix_sendmsg(pair.server, b"X", &mut files, account);
    set_limit(account, ResourceKind::Custody, saved_limit);
    set_quota_mode(saved_mode);

    assert_eq_test!(
        rc,
        -12,
        "a batch that cannot be charged whole must be ENOMEM"
    );
    assert_eq_test!(
        files.len(),
        2,
        "a refused send leaves every alias with the caller"
    );
    let after = stats(account, ResourceKind::Custody).map_or(0, |s| s.used);
    assert_eq_test!(
        after,
        before,
        "a refused batch charges nothing: a queued descriptor would still be held"
    );
    pass!()
}

slopos_testing::stest!(
    name = test_unix_scm_rights_custody_refusal_is_atomic,
    suite = unix_scm_rights
);

/// Stage `mount(2)`'s three C-string arguments in one user page, answering the
/// (target, fstype) user addresses. `source` is the empty string at the page's
/// base, which is what every fstype but `ext2`, `ext3` and `ext4` expects.
#[inline(never)]
fn stage_mount_args(
    table: FdTable,
    user_buf: u64,
    target: &[u8],
    fstype: &[u8],
) -> Option<(u64, u64)> {
    let target_at = user_buf + 8;
    let fstype_at = user_buf + 8 + 256;
    let mut staged = [0u8; 8 + 256 + 32];
    staged[8..8 + target.len()].copy_from_slice(target);
    staged[8 + 256..8 + 256 + fstype.len()].copy_from_slice(fstype);
    let Ok(bytes) = slopos_ostd::user::ptr::UserBytes::try_new(user_buf, staged.len()) else {
        return None;
    };
    let ok = with_user_process_context(table, || {
        slopos_mm::user_copy::copy_bytes_to_user(bytes, &staged).is_ok()
    })
    .unwrap_or(false);
    ok.then_some((target_at, fstype_at))
}

/// Grafting a filesystem onto the namespace is `Capability::Mount`, and the
/// dispatcher is the only thing that checks it — so this goes through the
/// table entry rather than the handler.
pub fn test_mount_requires_the_mount_capability() -> TestResult {
    let _fixture = KernelTestScope::enter();

    // The kernel-test phase runs before the boot step that mounts the builtin
    // filesystems, so `/tmp` is a mount point only once this has run.
    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("the VFS is unavailable");
    }

    let plain_id = create_test_user_task();
    assert_test!(plain_id != INVALID_TASK_ID, "failed to create user task");
    let granted_id = create_test_user_task_holding(CAP_UNIVERSAL | Capability::Mount.bit());
    assert_test!(granted_id != INVALID_TASK_ID, "failed to create mount task");

    let plain_guard = assert_some!(task_find_by_id(plain_id), "task lookup failed");
    let Some(plain_pid) = plain_guard.process().as_deref().and_then(FdTable::of) else {
        return TestResult::Fail;
    };
    let granted_guard = assert_some!(task_find_by_id(granted_id), "task lookup failed");
    let Some(granted_pid) = granted_guard.process().as_deref().and_then(FdTable::of) else {
        return TestResult::Fail;
    };

    let mount_entry = assert_some!(
        syscall_lookup(slopos_abi::syscall::SYSCALL_MOUNT),
        "mount is not registered"
    );

    // `/tmp` is already a mount point, so a caller holding the capability is
    // refused by the mount logic instead: a *different* refusal is what proves
    // the gate is the only thing between the two callers.
    let Some(plain_buf) = map_user_rw_page(plain_pid) else {
        return fail!("could not map a user page");
    };
    let Some((plain_target, plain_fstype)) =
        stage_mount_args(plain_pid, plain_buf, b"/tmp", b"ramfs")
    else {
        return fail!("could not stage the mount arguments");
    };
    let mut plain_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    plain_frame.regs_mut().rdi = plain_buf;
    plain_frame.regs_mut().rsi = plain_target;
    plain_frame.regs_mut().rdx = plain_fstype;
    plain_frame.regs_mut().r10 = 0;
    let _ = with_user_process_context(plain_pid, || {
        crate::syscall::dispatch::dispatch_entry(mount_entry, &plain_guard, &mut *plain_frame)
    });
    assert_eq_test!(
        plain_frame.rax(),
        slopos_abi::Errno::EPERM.as_u64(),
        "an unprivileged task reached mount(2)"
    );

    let Some(granted_buf) = map_user_rw_page(granted_pid) else {
        return fail!("could not map a user page");
    };
    let Some((granted_target, granted_fstype)) =
        stage_mount_args(granted_pid, granted_buf, b"/tmp", b"ramfs")
    else {
        return fail!("could not stage the mount arguments");
    };
    let mut granted_frame: KBox<UserContext> = KBox::zeroed().expect("alloc");
    granted_frame.regs_mut().rdi = granted_buf;
    granted_frame.regs_mut().rsi = granted_target;
    granted_frame.regs_mut().rdx = granted_fstype;
    granted_frame.regs_mut().r10 = 0;
    let _ = with_user_process_context(granted_pid, || {
        crate::syscall::dispatch::dispatch_entry(mount_entry, &granted_guard, &mut *granted_frame)
    });
    assert_eq_test!(
        granted_frame.rax(),
        slopos_abi::Errno::EBUSY.as_u64(),
        "a granted caller must reach the mount logic and be refused by it"
    );

    drop(plain_guard);
    drop(granted_guard);
    task_terminate(plain_id);
    task_terminate(granted_id);
    pass!()
}

/// `umount2` refuses a filesystem an open reference still names, and
/// `MNT_DETACH` overrides that refusal.
///
/// Every filesystem is a `static`, so the surviving reference stays readable
/// after the name is gone; the pooled instance is therefore not reset while
/// that reference lives, and the capacity check at the end pins the slot
/// coming back once it dies.
pub fn test_umount2_busy_unless_detached() -> TestResult {
    use crate::syscall::fs::mount_handlers::umount_path_at;
    use slopos_abi::fs::MNT_DETACH;

    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("the VFS is unavailable");
    }

    const MP: &[u8] = b"/tmp/umount_busy_mp";
    let _ = slopos_fs::vfs::vfs_rmdir(MP);
    if slopos_fs::vfs::vfs_mkdir(MP).is_err() {
        return fail!("could not create the mount point");
    }

    let outcome = umount_busy_body(MP);

    // A mount left behind is a mount every later test sees. Plain first, so
    // the common path gives the pool slot back rather than retiring it.
    if umount_path_at(MP, b"/", 0, &slopos_fs::vfs::Subject::KERNEL).is_err() {
        let _ = umount_path_at(MP, b"/", MNT_DETACH, &slopos_fs::vfs::Subject::KERNEL);
    }
    let _ = slopos_fs::vfs::vfs_rmdir(MP);

    match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    }
}

fn umount_busy_body(mp: &[u8]) -> Result<(), &'static str> {
    use crate::syscall::fs::mount_handlers::{mount_apply_at, umount_path_at};
    use slopos_abi::fs::MNT_DETACH;
    use slopos_fs::vfs::mount::mount_at;
    use slopos_fs::vfs::orphan::{close_ref, open_ref};

    mount_apply_at(b"", mp, b"/", b"ramfs", 0, &slopos_fs::vfs::Subject::KERNEL)
        .map_err(|_| "mount of a pooled ramfs failed")?;

    let handle = slopos_fs::vfs::vfs_open(b"/tmp/umount_busy_mp/held", true)
        .map_err(|_| "could not create a file through the mount")?;
    open_ref(handle.fs, handle.inode).map_err(|_| "could not take an open reference")?;

    let busy = umount_path_at(mp, b"/", 0, &slopos_fs::vfs::Subject::KERNEL);
    if busy != Err(slopos_abi::Errno::EBUSY) {
        let _ = close_ref(handle.fs, handle.inode);
        return Err("umount2 of a held filesystem was not EBUSY");
    }
    if umount_path_at(mp, b"/", MNT_DETACH, &slopos_fs::vfs::Subject::KERNEL).is_err() {
        let _ = close_ref(handle.fs, handle.inode);
        return Err("MNT_DETACH did not detach a held filesystem");
    }
    if mount_at(mp).is_some() {
        let _ = close_ref(handle.fs, handle.inode);
        return Err("a detached mount is still in the table");
    }

    // Still readable through the surviving reference: what makes the lazy
    // unmount safe rather than merely cheap.
    let mut buf = [0u8; 4];
    let readable = handle.read(0, &mut buf).is_ok();
    let _ = close_ref(handle.fs, handle.inode);
    if !readable {
        return Err("a descriptor lost its inode to a lazy unmount");
    }

    // The instance a later mount gets is reset, whichever slot it comes from.
    mount_apply_at(b"", mp, b"/", b"ramfs", 0, &slopos_fs::vfs::Subject::KERNEL)
        .map_err(|_| "the pool refused a second mount")?;
    let fresh = slopos_fs::vfs::vfs_open(b"/tmp/umount_busy_mp/held", false);
    umount_path_at(mp, b"/", 0, &slopos_fs::vfs::Subject::KERNEL)
        .map_err(|_| "the re-mounted filesystem would not unmount")?;
    if fresh.is_ok() {
        return Err("a pooled instance served the previous mount's file");
    }

    pool_is_at_full_capacity()
}

/// Every pool slot is claimable again.
///
/// The load-bearing case is the slot the `MNT_DETACH` above retired: a retired
/// slot whose last reference has gone must come back, or a lazy unmount costs
/// the system one of four ramfs mounts for the rest of the boot.
fn pool_is_at_full_capacity() -> Result<(), &'static str> {
    use slopos_fs::vfs::init::{RAMFS_POOL_LEN, vfs_ramfs_pool_claim, vfs_ramfs_pool_release};
    use slopos_fs::vfs::traits::FileSystem;

    let mut claimed: [Option<&'static slopos_fs::ramfs::RamFs>; RAMFS_POOL_LEN] =
        [None; RAMFS_POOL_LEN];
    for slot in claimed.iter_mut() {
        *slot = vfs_ramfs_pool_claim();
    }
    let short = claimed.iter().any(|slot| slot.is_none());
    for slot in claimed.iter().flatten() {
        let instance: &'static dyn FileSystem = *slot;
        let _ = vfs_ramfs_pool_release(instance, false);
    }
    if short {
        return Err("a lazy unmount cost the ramfs pool a slot for the rest of the boot");
    }
    Ok(())
}

/// A mount over the base, or anything beneath it, is refused, and one over
/// an ordinary directory is not.
///
/// Without it a holder of `Capability::Mount` covers `/bin` with a writable
/// ramfs and replaces every program the system runs.
pub fn test_mount_over_the_base_is_refused() -> TestResult {
    use crate::syscall::fs::mount_handlers::{mount_apply_at, umount_path_at};
    use slopos_fs::vfs::Subject;
    const CONTROL: &[u8] = b"/tmp/mount_base_control";

    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("the VFS is unavailable");
    }
    let ramfs_at = |target: &[u8]| mount_apply_at(b"", target, b"/", b"ramfs", 0, &Subject::KERNEL);
    for target in [
        &b"/bin"[..],
        b"/bin/shell",
        b"/tmp/../bin",
        b"/lib",
        b"/usr/bin",
    ] {
        if ramfs_at(target) != Err(slopos_abi::Errno::EPERM) {
            return fail!(
                "a mount over {:?} was not refused",
                core::str::from_utf8(target)
            );
        }
    }
    let _ = slopos_fs::vfs::vfs_mkdir(CONTROL);
    let control = ramfs_at(CONTROL);
    if control.is_ok() {
        let _ = umount_path_at(CONTROL, b"/", 0, &Subject::KERNEL);
    }
    let _ = slopos_fs::vfs::vfs_rmdir(CONTROL);
    assert_eq_test!(
        control,
        Ok(()),
        "a mount over an ordinary directory was refused"
    );
    pass!()
}

/// Unmounting a singleton filesystem's *second* mount must not end the
/// filesystem's in-memory life: the first mount is still using it.
///
/// devfs rather than the root's ext4 instance, the other filesystem `mount(2)`
/// will place twice: the disk is attached after the kernel-test phase, so ext4
/// would make this conditional on the image. Either way the defect is
/// `forget_filesystem` dropping the surviving mount's orphan records.
pub fn test_umount2_of_a_second_mount_spares_the_first() -> TestResult {
    use crate::syscall::fs::mount_handlers::{mount_apply_at, umount_path_at};
    use slopos_fs::vfs::init::vfs_devfs_instance;
    use slopos_fs::vfs::orphan::{close_ref, has_open_refs, open_ref};
    use slopos_fs::vfs::traits::FileSystem;

    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("the VFS is unavailable");
    }

    const MP: &[u8] = b"/tmp/devfs_second";
    let _ = slopos_fs::vfs::vfs_rmdir(MP);
    if slopos_fs::vfs::vfs_mkdir(MP).is_err() {
        return fail!("could not create the mount point");
    }

    let devfs: &'static dyn FileSystem = vfs_devfs_instance();
    let inode = devfs.root_inode();
    // Stands for a descriptor open under the first mount, `/dev`.
    if open_ref(devfs, inode).is_err() {
        let _ = slopos_fs::vfs::vfs_rmdir(MP);
        return fail!("could not take an open reference");
    }

    let outcome = (|| -> Result<(), &'static str> {
        mount_apply_at(b"", MP, b"/", b"devfs", 0, &slopos_fs::vfs::Subject::KERNEL)
            .map_err(|_| "the second devfs mount failed")?;
        if umount_path_at(MP, b"/", 0, &slopos_fs::vfs::Subject::KERNEL).is_err() {
            return Err("a descriptor on /dev made a second devfs mount busy");
        }
        if !has_open_refs(devfs) {
            return Err("unmounting a second mount dropped the first mount's records");
        }
        Ok(())
    })();

    let _ = umount_path_at(MP, b"/", 0, &slopos_fs::vfs::Subject::KERNEL);
    let _ = close_ref(devfs, inode);
    let _ = slopos_fs::vfs::vfs_rmdir(MP);

    match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    }
}

/// A `source` naming a device that is not there answers "no such device", not
/// "busy".
pub fn test_mount_ext4_unknown_source_is_not_busy() -> TestResult {
    use crate::syscall::fs::mount_handlers::{mount_apply_at, umount_path_at};

    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("the VFS is unavailable");
    }

    const MP: &[u8] = b"/tmp/ext4_absent";
    let _ = slopos_fs::vfs::vfs_rmdir(MP);
    if slopos_fs::vfs::vfs_mkdir(MP).is_err() {
        return fail!("could not create the mount point");
    }

    // `vdz` is past every letter the harness attaches.
    let absent = mount_apply_at(
        b"vdz",
        MP,
        b"/",
        b"ext2",
        0,
        &slopos_fs::vfs::Subject::KERNEL,
    );
    let garbage = mount_apply_at(
        b"not-a-device",
        MP,
        b"/",
        b"ext2",
        0,
        &slopos_fs::vfs::Subject::KERNEL,
    );

    let _ = umount_path_at(MP, b"/", 0, &slopos_fs::vfs::Subject::KERNEL);
    let _ = slopos_fs::vfs::vfs_rmdir(MP);

    if absent != Err(slopos_abi::Errno::ENOENT) {
        return fail!("mount of an absent ext4 device answered {:?}", absent);
    }
    if garbage != Err(slopos_abi::Errno::EINVAL) {
        return fail!("mount of an unparseable device name answered {:?}", garbage);
    }
    pass!()
}

/// `umount2` of an ext4 mount an open file still names is `EBUSY` without
/// `MNT_DETACH`, and the detach path gives the instance, its device and its
/// write claim back once the last reference dies.
pub fn test_umount2_of_ext4_is_busy_unless_detached() -> TestResult {
    use crate::syscall::fs::mount_handlers::umount_path_at;
    use slopos_abi::fs::MNT_DETACH;

    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("the VFS is unavailable");
    }
    let Some(scratch) = slopos_fs::tests::mount::write_scratch_ext2(
        slopos_fs::tests::suite_disks::TestDisk::VirtioScratch,
    ) else {
        return TestResult::Skipped;
    };

    const MP: &[u8] = b"/tmp/ext4_busy_mp";
    let _ = slopos_fs::vfs::vfs_rmdir(MP);
    if slopos_fs::vfs::vfs_mkdir(MP).is_err() {
        return fail!("could not create the mount point");
    }

    let outcome = ext4_umount_busy_body(scratch.as_bytes(), MP);

    if umount_path_at(MP, b"/", 0, &slopos_fs::vfs::Subject::KERNEL).is_err() {
        let _ = umount_path_at(MP, b"/", MNT_DETACH, &slopos_fs::vfs::Subject::KERNEL);
    }
    let _ = slopos_fs::vfs::vfs_rmdir(MP);

    match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    }
}

fn ext4_umount_busy_body(scratch: &[u8], mp: &[u8]) -> Result<(), &'static str> {
    use crate::syscall::fs::mount_handlers::{mount_apply_at, umount_path_at};
    use slopos_abi::fs::MNT_DETACH;
    use slopos_fs::vfs::mount::mount_at;
    use slopos_fs::vfs::orphan::{close_ref, open_ref};

    mount_apply_at(
        scratch,
        mp,
        b"/",
        b"ext2",
        0,
        &slopos_fs::vfs::Subject::KERNEL,
    )
    .map_err(|_| "mount of the scratch device failed")?;

    let handle = slopos_fs::vfs::vfs_open(b"/tmp/ext4_busy_mp/held", true)
        .map_err(|_| "could not create a file through the mount")?;
    open_ref(handle.fs, handle.inode).map_err(|_| "could not take an open reference")?;

    let busy = umount_path_at(mp, b"/", 0, &slopos_fs::vfs::Subject::KERNEL);
    if busy != Err(slopos_abi::Errno::EBUSY) {
        let _ = close_ref(handle.fs, handle.inode);
        return Err("umount2 of a held ext4 mount was not EBUSY");
    }
    if umount_path_at(mp, b"/", MNT_DETACH, &slopos_fs::vfs::Subject::KERNEL).is_err() {
        let _ = close_ref(handle.fs, handle.inode);
        return Err("MNT_DETACH did not detach a held ext4 mount");
    }
    if mount_at(mp).is_some() {
        let _ = close_ref(handle.fs, handle.inode);
        return Err("a detached mount is still in the table");
    }

    // Still readable through the surviving reference: the retired instance
    // keeps its device until the last reference dies, which is what makes a
    // lazy unmount safe rather than merely cheap.
    let mut buf = [0u8; 4];
    let readable = handle.read(0, &mut buf).is_ok();
    let _ = close_ref(handle.fs, handle.inode);
    if !readable {
        return Err("a descriptor lost its inode to a lazy unmount");
    }

    // Mounting the same disk again is what proves the retired instance gave
    // the exclusive claim back: a leaked one answers `Busy` for the rest of
    // the boot.
    mount_apply_at(
        scratch,
        mp,
        b"/",
        b"ext2",
        0,
        &slopos_fs::vfs::Subject::KERNEL,
    )
    .map_err(|_| "the scratch device would not mount again after a lazy unmount")?;
    umount_path_at(mp, b"/", 0, &slopos_fs::vfs::Subject::KERNEL)
        .map_err(|_| "the re-mounted ext4 would not unmount")
}

slopos_testing::stest!(
    name = test_mount_requires_the_mount_capability,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_umount2_busy_unless_detached,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_mount_over_the_base_is_refused,
    flags = 0,
    kind = Userland
);
slopos_testing::stest!(
    name = test_umount2_of_a_second_mount_spares_the_first,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_mount_ext4_unknown_source_is_not_busy,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_umount2_of_ext4_is_busy_unless_detached,
    suite = syscall_core
);

const RACE_MP_A: &[u8] = b"/tmp/ext4_race_a";
const RACE_MP_B: &[u8] = b"/tmp/ext4_race_b";
const RACE_FILE_B: &[u8] = b"/tmp/ext4_race_b/held";
const DYING_MP: &[u8] = b"/tmp/ext4_dying";

/// Blocks in the fixture images, at the builder's 1 KiB block size.
const RACE_IMAGE_BLOCKS: u32 = 512;

static RACE_ARMED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static RACE_FIRED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// A device that mounts its own filesystem a second time, once, on the first
/// I/O it is armed for: `umount_path_at` counts the instance's mounts, then
/// syncs, then removes the entry, so the sync's device traffic stands exactly
/// where a second task's `mount` can land.
struct MountsOnWrite {
    inner: KBox<dyn slopos_fs::blockdev::BlockDevice + Send + Sync>,
    fs: &'static slopos_fs::ext4_vfs::Ext4Mount,
}

impl MountsOnWrite {
    fn fire(&self) {
        use core::sync::atomic::Ordering;
        if !RACE_ARMED.load(Ordering::Acquire) || RACE_FIRED.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = slopos_fs::vfs::mount::mount(RACE_MP_B, self.fs, 0);
    }
}

impl slopos_fs::blockdev::BlockDevice for MountsOnWrite {
    fn read_at(
        &self,
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<(), slopos_fs::blockdev::BlockDeviceError> {
        self.fire();
        self.inner.read_at(offset, buffer)
    }

    fn write_at(
        &self,
        offset: u64,
        buffer: &[u8],
    ) -> Result<(), slopos_fs::blockdev::BlockDeviceError> {
        self.fire();
        self.inner.write_at(offset, buffer)
    }

    fn capacity(&self) -> u64 {
        self.inner.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }

    fn flush(&self) -> Result<(), slopos_fs::blockdev::BlockDeviceError> {
        self.fire();
        self.inner.flush()
    }
}

/// The pool release must follow the mount table the removal leaves, not the
/// one sampled before it. The count up front decides `EBUSY` and stays;
/// deciding the release on it too loses the filesystem of a mount that appears
/// inside the window, and in the mirror case leaks the device's write claim.
pub fn test_umount2_releases_on_the_table_the_removal_leaves() -> TestResult {
    use core::sync::atomic::Ordering;

    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("the VFS is unavailable");
    }
    for mp in [RACE_MP_A, RACE_MP_B] {
        let _ = slopos_fs::vfs::vfs_rmdir(mp);
        if slopos_fs::vfs::vfs_mkdir(mp).is_err() {
            return fail!("could not create a mount point");
        }
    }
    let Some(image) = slopos_fs::tests::mount::fixture_image_device(RACE_IMAGE_BLOCKS) else {
        return TestResult::Skipped;
    };
    let Some(fs) = slopos_fs::vfs::init::vfs_ext4_pool_claim() else {
        return fail!("the ext4 pool handed out no instance");
    };
    RACE_ARMED.store(false, Ordering::Release);
    RACE_FIRED.store(false, Ordering::Release);
    let outcome = match KBox::try_new(MountsOnWrite { inner: image, fs }) {
        Ok(device) => umount_release_body(fs, device),
        Err(_) => Err("the fixture device would not allocate"),
    };

    RACE_ARMED.store(false, Ordering::Release);
    let _ = slopos_fs::vfs::mount::unmount(RACE_MP_A);
    let _ = slopos_fs::vfs::mount::unmount(RACE_MP_B);
    slopos_fs::vfs::init::vfs_ext4_pool_release(fs, false);
    for mp in [RACE_MP_A, RACE_MP_B] {
        let _ = slopos_fs::vfs::vfs_rmdir(mp);
    }
    match outcome {
        Ok(()) => pass!(),
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn umount_release_body(
    fs: &'static slopos_fs::ext4_vfs::Ext4Mount,
    device: KBox<dyn slopos_fs::blockdev::BlockDevice + Send + Sync>,
) -> Result<(), &'static str> {
    use crate::syscall::fs::mount_handlers::umount_path_at;
    use core::sync::atomic::Ordering;

    fs.attach(device, false)
        .map_err(|_| "the fixture image would not mount")?;
    slopos_fs::vfs::mount::mount(RACE_MP_A, fs, 0).map_err(|_| "the fixture would not mount")?;
    // Dirty, so the sync inside the unmount's window reaches the device.
    slopos_fs::vfs::vfs_open(b"/tmp/ext4_race_a/held", true)
        .map_err(|_| "could not create a file through the mount")?;

    RACE_ARMED.store(true, Ordering::Release);
    if slopos_fs::vfs::mount::mount_at(RACE_MP_B).is_some() {
        return Err("the fixture mounted before the window it exists for");
    }
    let removed = umount_path_at(RACE_MP_A, b"/", 0, &slopos_fs::vfs::Subject::KERNEL);
    RACE_ARMED.store(false, Ordering::Release);
    removed.map_err(|_| "umount2 of the fixture failed")?;

    if !RACE_FIRED.load(Ordering::Acquire) {
        return Err("the fixture never reached the device inside the window");
    }
    if slopos_fs::vfs::mount::mount_at(RACE_MP_B).is_none() {
        return Err("the second mount did not reach the table");
    }
    if !fs.is_initialized() {
        return Err("a mount still in the table lost its filesystem");
    }
    if slopos_fs::vfs::vfs_stat(RACE_FILE_B).is_err() {
        return Err("a file under the surviving mount stopped resolving");
    }
    Ok(())
}

pub fn test_user_copy_retries_a_copy_that_faulted_midway() -> TestResult {
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create a user task");
    let task = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(table) = task.process().as_deref().and_then(FdTable::of) else {
        return fail!("the task has no descriptor table");
    };
    let Some(addr) = map_user_rw_page(table) else {
        return fail!("could not map a user page");
    };
    slopos_mm::user_copy::fault_next_copy_for_test(table.id());
    let wrote = user_copy_out(table, addr, &0x5EED_u64);
    assert_test!(
        slopos_mm::user_copy::copy_fault_taken_for_test(),
        "the copy never faulted"
    );
    assert_test!(wrote, "a copy that faulted once was not retried");
    assert_eq_test!(
        user_copy_in::<u64>(table, addr),
        Some(0x5EED),
        "the retried copy did not land"
    );
    pass!()
}

static DYING_ARMED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static DYING_RELEASED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static DYING_DEVICE_DROPPED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// A device that, once, runs the pool release from a task marked for death
/// while the mount lock is held over its own I/O — the state `Mutex::lock`
/// answers an abort in. Only a fixture can stand there: the abort needs the
/// lock contended, and the kill flag is read off the contending task.
struct ReleasesWhileDying {
    inner: KBox<dyn slopos_fs::blockdev::BlockDevice + Send + Sync>,
    fs: &'static slopos_fs::ext4_vfs::Ext4Mount,
}

impl ReleasesWhileDying {
    fn fire(&self) {
        use core::sync::atomic::Ordering;
        if !DYING_ARMED.swap(false, Ordering::AcqRel) {
            return;
        }
        if !mark_current_killed(true) {
            return;
        }
        slopos_fs::vfs::init::vfs_ext4_pool_release(self.fs, false);
        mark_current_killed(false);
        DYING_RELEASED.store(true, Ordering::Release);
    }
}

impl Drop for ReleasesWhileDying {
    fn drop(&mut self) {
        DYING_DEVICE_DROPPED.store(true, core::sync::atomic::Ordering::Release);
    }
}

impl slopos_fs::blockdev::BlockDevice for ReleasesWhileDying {
    fn read_at(
        &self,
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<(), slopos_fs::blockdev::BlockDeviceError> {
        self.fire();
        self.inner.read_at(offset, buffer)
    }

    fn write_at(
        &self,
        offset: u64,
        buffer: &[u8],
    ) -> Result<(), slopos_fs::blockdev::BlockDeviceError> {
        self.fire();
        self.inner.write_at(offset, buffer)
    }

    fn capacity(&self) -> u64 {
        self.inner.capacity()
    }

    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }

    fn flush(&self) -> Result<(), slopos_fs::blockdev::BlockDeviceError> {
        self.fire();
        self.inner.flush()
    }
}

/// A teardown that could not take the mount lock must leave the instance bound
/// and the slot retired, so a later claim runs it again. Publishing the slot
/// free strands it both ways: it reports uninitialised, so the bound-instance
/// sweep skips it, and nothing ever drops the device or its write claim.
pub fn test_ext4_release_retries_a_teardown_that_could_not_run() -> TestResult {
    use core::sync::atomic::Ordering;

    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("the VFS is unavailable");
    }
    let _ = slopos_fs::vfs::vfs_rmdir(DYING_MP);
    if slopos_fs::vfs::vfs_mkdir(DYING_MP).is_err() {
        return fail!("could not create a mount point");
    }
    let Some(image) = slopos_fs::tests::mount::fixture_image_device(RACE_IMAGE_BLOCKS) else {
        return TestResult::Skipped;
    };
    let Some(fs) = slopos_fs::vfs::init::vfs_ext4_pool_claim() else {
        return fail!("the ext4 pool handed out no instance");
    };
    DYING_ARMED.store(false, Ordering::Release);
    DYING_RELEASED.store(false, Ordering::Release);
    DYING_DEVICE_DROPPED.store(false, Ordering::Release);
    let outcome = match KBox::try_new(ReleasesWhileDying { inner: image, fs }) {
        Ok(device) => dying_teardown_body(fs, device),
        Err(_) => Err("the fixture device would not allocate"),
    };

    DYING_ARMED.store(false, Ordering::Release);
    let _ = slopos_fs::vfs::mount::unmount(DYING_MP);
    slopos_fs::vfs::init::vfs_ext4_pool_release(fs, false);
    let _ = slopos_fs::vfs::vfs_rmdir(DYING_MP);
    match outcome {
        Ok(true) => pass!(),
        // No current task to mark for death, so the abort the fix is about
        // never happened and nothing was proved.
        Ok(false) => TestResult::Skipped,
        Err(msg) => fail!("{}", msg),
    }
}

#[inline(never)]
fn dying_teardown_body(
    fs: &'static slopos_fs::ext4_vfs::Ext4Mount,
    device: KBox<dyn slopos_fs::blockdev::BlockDevice + Send + Sync>,
) -> Result<bool, &'static str> {
    use core::sync::atomic::Ordering;

    fs.attach(device, false)
        .map_err(|_| "the fixture image would not mount")?;
    slopos_fs::vfs::mount::mount(DYING_MP, fs, 0).map_err(|_| "the fixture would not mount")?;
    // Dirty, so the sync below reaches the device while holding the lock.
    slopos_fs::vfs::vfs_open(b"/tmp/ext4_dying/held", true)
        .map_err(|_| "could not create a file through the mount")?;
    slopos_fs::vfs::mount::unmount(DYING_MP).map_err(|_| "the fixture would not unmount")?;

    // The kill flag is read off the *current* task, and the harness runs with
    // none dispatched.
    let task_id = create_test_kernel_task();
    if task_id == INVALID_TASK_ID {
        return Err("could not create the task the teardown runs on");
    }
    make_task_current(task_id);
    DYING_ARMED.store(true, Ordering::Release);
    let _ = fs.sync_fs();
    let armed = DYING_ARMED.swap(false, Ordering::AcqRel);
    park_bootstrap_on_current_cpu();
    task_terminate(task_id);
    if armed {
        return Err("the sync never reached the device, so no teardown was attempted");
    }
    if !DYING_RELEASED.load(Ordering::Acquire) {
        return Ok(false);
    }

    if !fs.is_initialized() {
        return Err("a teardown that took nothing still published the instance as torn down");
    }
    if DYING_DEVICE_DROPPED.load(Ordering::Acquire) {
        return Err("the device went while the mount lock said it could not be taken");
    }

    // The retry: the sweep a claim runs is what finishes the teardown.
    let swept = slopos_fs::vfs::init::vfs_ext4_pool_claim();
    let dropped = DYING_DEVICE_DROPPED.load(Ordering::Acquire);
    if let Some(claimed) = swept {
        slopos_fs::vfs::init::vfs_ext4_pool_release(claimed, false);
    }
    if !dropped {
        return Err("no later claim ever finished the teardown -- the device is stranded");
    }
    if fs.is_initialized() {
        return Err("the sweep left the instance bound");
    }
    Ok(true)
}

slopos_testing::stest!(
    name = test_umount2_releases_on_the_table_the_removal_leaves,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_ext4_release_retries_a_teardown_that_could_not_run,
    suite = syscall_core
);
slopos_testing::stest!(
    name = test_user_copy_retries_a_copy_that_faulted_midway,
    suite = syscall_core
);

const BLOCK_IOCTL_GUARD: u8 = 0xA5;

/// Block ioctls through the syscall: each answer is exactly as wide as Linux
/// writes it, with the bytes around it untouched; an unknown request is
/// `ENOTTY`; and a re-read is refused to a task that may not touch a disk
/// beneath its filesystems.
pub fn test_block_ioctls_through_the_syscall() -> TestResult {
    if slopos_fs::vfs::vfs_init_builtin_filesystems().is_err() {
        return fail!("no /dev to open the node through");
    }
    let _fixture = KernelTestScope::enter();
    let task_id = create_test_user_task();
    assert_test!(task_id != INVALID_TASK_ID, "failed to create task");
    let verdict = block_ioctls_body(task_id);
    task_terminate(task_id);
    verdict
}

#[inline(never)]
fn block_ioctls_body(task_id: u32) -> TestResult {
    use slopos_abi::fs::block_ioctl;
    use slopos_fs::vfs::FileSystem;

    let disk = match slopos_fs::tests::suite_disks::scratch_disk(
        slopos_fs::tests::suite_disks::TestDisk::NvmeScratch4kn,
    ) {
        Ok(disk) => disk,
        Err(why) => return fail!("{}", why),
    };
    let mut path = [0u8; 5 + slopos_fs::devfs::DEV_NAME_MAX];
    path[..5].copy_from_slice(b"/dev/");
    path[5..5 + disk.as_bytes().len()].copy_from_slice(disk.as_bytes());
    let path = &path[..5 + disk.as_bytes().len()];
    let task_guard = assert_some!(task_find_by_id(task_id), "task lookup failed");
    let Some(pid) = task_guard
        .process()
        .as_deref()
        .and_then(slopos_fs::fileio::FdTable::of)
    else {
        return fail!("the task has no descriptor table");
    };
    let devfs = slopos_fs::vfs::init::vfs_devfs_instance();
    let capacity = devfs
        .lookup(devfs.root_inode(), disk.as_bytes())
        .and_then(|inode| devfs.stat(inode))
        .map(|stat| stat.size);
    let Ok(capacity) = capacity else {
        return fail!("/dev/{} is missing", disk);
    };
    let page = assert_some!(map_user_rw_page(pid), "no user page");
    make_task_current(task_id);
    let fd = file_open_for_process(pid, path, O_RDONLY, &slopos_fs::vfs::Subject::KERNEL);
    park_bootstrap_on_current_cpu();
    if fd < 0 {
        return fail!("opening the block node failed: {}", fd);
    }

    // Current for the call: the entitlement a re-read needs is the running
    // task's, and the harness itself runs privileged.
    let ioctl = |request: u32, arg: u64| {
        let mut frame = zero_frame();
        frame.regs_mut().rdi = fd as u64;
        frame.regs_mut().rsi = u64::from(request);
        frame.regs_mut().rdx = arg;
        make_task_current(task_id);
        let _ = with_user_process_context(pid, || {
            crate::syscall::dispatch::dispatch_handler(syscall_ioctl, &task_guard, &mut frame)
        });
        park_bootstrap_on_current_cpu();
        frame.rax()
    };
    let answers: [(u32, &[u8]); 3] = [
        (block_ioctl::BLKGETSIZE64, &capacity.to_le_bytes()),
        (block_ioctl::BLKGETSIZE, &(capacity / 512).to_le_bytes()),
        (block_ioctl::BLKSSZGET, &4096i32.to_le_bytes()),
    ];
    for (request, want) in answers {
        let guarded = [BLOCK_IOCTL_GUARD; 24];
        assert_test!(write_user_bytes(pid, page, &guarded), "staging the guard");
        assert_eq_test!(ioctl(request, page + 8), 0, "a block ioctl failed");
        let mut got = [0u8; 24];
        assert_test!(read_user_bytes(pid, page, &mut got), "reading the answer");
        assert_test!(
            got[8..8 + want.len()] == *want,
            "a block ioctl answered the wrong value"
        );
        assert_test!(
            got[..8]
                .iter()
                .chain(&got[8 + want.len()..])
                .all(|&b| b == BLOCK_IOCTL_GUARD),
            "a block ioctl wrote past its answer"
        );
    }
    assert_eq_test!(
        ioctl(0x1234, page),
        slopos_abi::Errno::ENOTTY.as_u64(),
        "an unknown request on a block node"
    );
    assert_eq_test!(
        ioctl(block_ioctl::BLKRRPART, 0),
        slopos_abi::Errno::EACCES.as_u64(),
        "a re-read by an unentitled task"
    );
    let _ = file_close_fd(pid, fd);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_block_ioctls_through_the_syscall,
    suite = syscall_core
);
