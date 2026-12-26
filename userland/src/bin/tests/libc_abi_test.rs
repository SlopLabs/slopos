//! The standing proof that slibc is the C library the `libc` crate declares.
//!
//! `x86_64-unknown-slopos` rides upstream `sys/pal/unix`, so every struct std
//! touches is declared once in `libc/src/unix/slopos/mod.rs` and defined once
//! in slibc. Nothing links the two: a struct that disagrees compiles clean on
//! both sides and then reads the wrong offset at run time. That is a
//! *miscompile*, not a compile error, which is why the check has to be a
//! running program rather than an assertion.
//!
//! The layout numbers themselves are pinned at compile time by the
//! `const _: () = assert!` blocks in `slibc/src/types.rs` and `abi/`, so this
//! file deliberately asserts none of them again. What it asserts is what only
//! a run can show: that the *translations* between the two shapes are
//! faithful, and that two layers reading the same fact agree on it.

use slopos_userland::syscall::UserCpuInfo;
use slopos_userland::syscall::core as sys_core;

use std::collections::BTreeSet;
use std::ffi::{c_int, c_void};
use std::fs;
use std::mem;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use slopos_abi::fs::UserIovec;
use slopos_abi::signal::{
    MINSIGSTKSZ, SA_ONSTACK, SA_RESTART, SA_SIGINFO, SEGV_ACCERR, UserSiginfo,
};
use slopos_abi::syscall::{
    CMSG_DATA_OFFSET, CmsgHdr, F_GETFD, F_GETFL, FD_CLOEXEC, MAP_ANONYMOUS, MAP_PRIVATE, MsgHdr,
    O_NONBLOCK, PROT_READ, PROT_WRITE, SCM_RIGHTS, SO_PEERCRED, SOL_SOCKET, UCred, cmsg_len,
    cmsg_space,
};
use slopos_abi::unix::SockAddrUn;
use slopos_slibc::conf::{_SC_NPROCESSORS_CONF, _SC_NPROCESSORS_ONLN, _SC_PAGESIZE, sysconf};
use slopos_slibc::errno::{
    EAGAIN, EBUSY, EINVAL, ENOSYS, EPROTONOSUPPORT, ERANGE, ESOCKTNOSUPPORT, ETIMEDOUT,
};
use slopos_slibc::ffi::syscalls::{mmap, mprotect, munmap, realpath, utime};
use slopos_slibc::ffi::{O_DIRECTORY, O_RDONLY, close, open, read, write};
use slopos_slibc::io::dirent::DirentIter;
use slopos_slibc::net::netdb::__h_errno_location;
use slopos_slibc::net::resolv::{_res, RES_INIT, RES_RECURSE, dn_expand, res_query};
use slopos_slibc::net::{
    AF_INET, AF_UNIX, IPPROTO_TCP, IPPROTO_UDP, SOCK_CLOEXEC, SOCK_DGRAM, SOCK_NONBLOCK,
    SOCK_SEQPACKET, SOCK_STREAM, SockAddrIn, accept, accept4, bind, connect, getsockname,
    getsockopt, listen, recvmsg, sendmsg, socket, socketpair,
};
use slopos_slibc::pal::{Pal, Sys};
use slopos_slibc::process::ids::{ITIMER_REAL, getgroups, getitimer, setgroups, setitimer};
use slopos_slibc::process::{
    _exit, WEXITSTATUS, WIFEXITED, execl, execle, fork, getegid, geteuid, waitpid,
};
use slopos_slibc::pwd::{
    getgrgid, getgrgid_r, getgrnam, getgrouplist, getpwnam, getpwuid, initgroups,
};
use slopos_slibc::signal::{self, SIG_DFL, SIGSEGV, SIGUSR1, SIGUSR2};
use slopos_slibc::stdio::{self, chars::fputs, file::fflush, file::fileno, file::freopen};
use slopos_slibc::stdlib::temp::{mkdtemp, mkstemp};
use slopos_slibc::test_harness::note;
use slopos_slibc::thread::{
    PTHREAD_CANCEL_DISABLE, PTHREAD_CANCEL_ENABLE, pthread_attr_t, pthread_cond_t, pthread_mutex_t,
    pthread_rwlock_t, pthread_self, pthread_setcancelstate,
};
use slopos_slibc::time::{CLOCK_REALTIME, Timespec, clock_gettime};
use slopos_slibc::types::{
    dirent, group, itimerval, sigaction as SigAction, sigset_t as SigSet, stack_t, timeval, utimbuf,
};
use slopos_slibc::{errno_get, errno_set};

/// Writable on the disk root and on the initramfs alike, as the other userland
/// tests use `/var/<name>`.
const WORK: &str = "/var/libcabi";

fn work_dir() -> bool {
    let _ = fs::create_dir_all(WORK);
    fs::metadata(WORK).map(|m| m.is_dir()).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// The four pthread objects, zero-initialised.
//
// `PTHREAD_MUTEX_INITIALIZER`, `PTHREAD_COND_INITIALIZER` and
// `PTHREAD_RWLOCK_INITIALIZER` are all-zero in the libc module, and std
// allocates its objects with exactly those and only calls `_init` on some
// paths. So a zeroed object has to be a working one.
// ---------------------------------------------------------------------------

/// A C consumer's `pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;` and
/// `pthread_rwlock_t rw = PTHREAD_RWLOCK_INITIALIZER;` — used with no `_init`
/// call at all. A zero state that meant "locked", or a reader count that
/// refused the second reader, fails here.
fn zeroed_pthread_locks_work_without_init() -> bool {
    let mut m: pthread_mutex_t = unsafe { mem::zeroed() };
    let mutex_ok = unsafe {
        slopos_slibc::thread::mutex::pthread_mutex_lock(&mut m) == 0
            && slopos_slibc::thread::mutex::pthread_mutex_trylock(&mut m) == EBUSY.raw()
            && slopos_slibc::thread::mutex::pthread_mutex_unlock(&mut m) == 0
            && slopos_slibc::thread::mutex::pthread_mutex_trylock(&mut m) == 0
            && slopos_slibc::thread::mutex::pthread_mutex_unlock(&mut m) == 0
    };
    if !mutex_ok {
        eprintln!("libc_abi_test: a zeroed pthread_mutex_t is not a usable unlocked mutex");
        return false;
    }

    let mut rw: pthread_rwlock_t = unsafe { mem::zeroed() };
    let rwlock_ok = unsafe {
        slopos_slibc::thread::rwlock::pthread_rwlock_rdlock(&mut rw) == 0
            && slopos_slibc::thread::rwlock::pthread_rwlock_tryrdlock(&mut rw) == 0
            && slopos_slibc::thread::rwlock::pthread_rwlock_trywrlock(&mut rw) == EBUSY.raw()
            && slopos_slibc::thread::rwlock::pthread_rwlock_unlock(&mut rw) == 0
            && slopos_slibc::thread::rwlock::pthread_rwlock_unlock(&mut rw) == 0
            && slopos_slibc::thread::rwlock::pthread_rwlock_trywrlock(&mut rw) == 0
            && slopos_slibc::thread::rwlock::pthread_rwlock_unlock(&mut rw) == 0
    };
    if !rwlock_ok {
        eprintln!(
            "libc_abi_test: a zeroed pthread_rwlock_t does not admit two readers then a writer"
        );
        return false;
    }
    true
}

/// A zeroed `pthread_cond_t` names clock 0, and clock 0 is `CLOCK_REALTIME`.
/// `pthread_cond_timedwait`'s `abstime` is measured against whichever clock
/// the object names, so a zero that meant `CLOCK_MONOTONIC` would read a
/// realtime deadline as a boot-relative one and block for decades instead of
/// timing out.
fn zeroed_pthread_cond_times_out_on_the_realtime_clock() -> bool {
    let mut cond: pthread_cond_t = unsafe { mem::zeroed() };
    let mut mutex: pthread_mutex_t = unsafe { mem::zeroed() };

    let mut now = Timespec::default();
    if unsafe { clock_gettime(CLOCK_REALTIME, &mut now) } != 0 {
        eprintln!("libc_abi_test: clock_gettime(CLOCK_REALTIME) failed");
        return false;
    }
    // Already elapsed: a correct implementation reports ETIMEDOUT at once.
    let deadline = Timespec {
        tv_sec: now.tv_sec - 1,
        tv_nsec: now.tv_nsec,
    };

    unsafe {
        if slopos_slibc::thread::mutex::pthread_mutex_lock(&mut mutex) != 0 {
            eprintln!("libc_abi_test: could not lock the cond's mutex");
            return false;
        }
        let rc =
            slopos_slibc::thread::condvar::pthread_cond_timedwait(&mut cond, &mut mutex, &deadline);
        if rc != ETIMEDOUT.raw() {
            eprintln!("libc_abi_test: pthread_cond_timedwait past its deadline returned {rc}");
            let _ = slopos_slibc::thread::mutex::pthread_mutex_unlock(&mut mutex);
            return false;
        }
        // POSIX: the mutex is re-acquired before the wait returns.
        if slopos_slibc::thread::mutex::pthread_mutex_trylock(&mut mutex) != EBUSY.raw() {
            eprintln!("libc_abi_test: pthread_cond_timedwait did not re-acquire the mutex");
            return false;
        }
        if slopos_slibc::thread::mutex::pthread_mutex_unlock(&mut mutex) != 0 {
            eprintln!("libc_abi_test: unlocking after pthread_cond_timedwait failed");
            return false;
        }
    }
    true
}

/// std's own `Mutex` and `Condvar` are `COpaque<libc::pthread_mutex_t>` and
/// `COpaque<libc::pthread_cond_t>` — allocated at libc's declared size and
/// driven by slibc's futex primitives. Four threads contending, then a
/// condvar handoff, is what a lost wakeup or a mutex that does not exclude
/// fails.
fn std_mutex_and_condvar_carry_real_threads() -> bool {
    const THREADS: usize = 4;
    const BUMPS: usize = 2000;

    let counter = Arc::new(Mutex::new(0usize));
    let mut handles = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        let counter = Arc::clone(&counter);
        match thread::Builder::new().spawn(move || {
            for _ in 0..BUMPS {
                *counter.lock().unwrap() += 1;
            }
        }) {
            Ok(h) => handles.push(h),
            Err(e) => {
                eprintln!("libc_abi_test: spawning a counting thread failed: {e:?}");
                return false;
            }
        }
    }
    for h in handles {
        if h.join().is_err() {
            eprintln!("libc_abi_test: a counting thread panicked");
            return false;
        }
    }
    let total = *counter.lock().unwrap();
    if total != THREADS * BUMPS {
        eprintln!("libc_abi_test: {THREADS} threads x {BUMPS} bumps counted {total}");
        return false;
    }

    let gate = Arc::new((Mutex::new(0u32), Condvar::new()));
    let worker_gate = Arc::clone(&gate);
    let worker = match thread::Builder::new().spawn(move || {
        let (lock, cv) = &*worker_gate;
        let mut seen = lock.lock().unwrap();
        while *seen == 0 {
            seen = cv.wait(seen).unwrap();
        }
        // Answer back through the same pair, so the handoff is proved in both
        // directions rather than only on the notifying side.
        *seen = 2;
        cv.notify_all();
        *seen
    }) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("libc_abi_test: spawning the condvar worker failed: {e:?}");
            return false;
        }
    };

    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = 1;
        cv.notify_all();
        let mut seen = lock.lock().unwrap();
        while *seen != 2 {
            seen = cv.wait(seen).unwrap();
        }
    }

    match worker.join() {
        Ok(2) => true,
        Ok(other) => {
            eprintln!("libc_abi_test: the condvar worker saw {other}, expected 2");
            false
        }
        Err(_) => {
            eprintln!("libc_abi_test: the condvar worker panicked");
            false
        }
    }
}

/// `pthread_attr_t` is the one pthread object std fills in on its own stack
/// and hands to slibc: `Builder::stack_size` is `pthread_attr_init` plus
/// `pthread_attr_setstacksize` on a libc-sized allocation, and the thread's
/// real stack comes back out of it. A request that never reached the created
/// thread leaves it on slibc's 2 MiB default, which this sees.
fn a_requested_thread_stack_size_reaches_the_thread() -> bool {
    const WANT: usize = 512 * 1024;

    let reported = Arc::new(AtomicUsize::new(0));
    let out = Arc::clone(&reported);
    let handle = match thread::Builder::new().stack_size(WANT).spawn(move || {
        let mut attr: pthread_attr_t = unsafe { mem::zeroed() };
        let rc = unsafe { slopos_slibc::thread::pthread_getattr_np(pthread_self(), &mut attr) };
        if rc != 0 {
            return rc;
        }
        let mut size = 0usize;
        let rc = unsafe { slopos_slibc::thread::pthread_attr_getstacksize(&attr, &mut size) };
        out.store(size, Ordering::SeqCst);
        rc
    }) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("libc_abi_test: spawning a sized thread failed: {e:?}");
            return false;
        }
    };
    match handle.join() {
        Ok(0) => {}
        Ok(rc) => {
            eprintln!("libc_abi_test: reading the thread's own attr answered {rc}");
            return false;
        }
        Err(_) => {
            eprintln!("libc_abi_test: the sized thread panicked");
            return false;
        }
    }

    let got = reported.load(Ordering::SeqCst);
    // The guard page is subtracted from the mapping, so the usable stack is at
    // most what was asked for and never the 2 MiB default.
    if got == 0 || got > WANT {
        eprintln!("libc_abi_test: a {WANT}-byte stack request produced {got} usable bytes");
        return false;
    }
    true
}

/// A thread nobody joins gives its stack back once it exits. rustc drops the
/// handle of two threads a codegen unit, so a leaked stack each spends the
/// address space of one compile.
fn a_detached_thread_gives_its_stack_back() -> bool {
    use std::sync::mpsc;

    // 32 GiB in all, past any per-process ceiling.
    const STACK: usize = 64 * 1024 * 1024;
    const THREADS: usize = 512;

    extern "C" fn nothing(_: *mut u8) -> *mut u8 {
        ptr::null_mut()
    }

    let (tx, rx) = mpsc::channel();
    for n in 0..THREADS {
        let tx = tx.clone();
        // Dropping the handle detaches the thread while it still runs.
        let spawned = thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || tx.send(()));
        if let Err(e) = spawned {
            eprintln!("libc_abi_test: detached thread {n} was refused: {e}");
            return false;
        }
        if rx.recv().is_err() {
            eprintln!("libc_abi_test: detached thread {n} never ran");
            return false;
        }
    }

    let mut attr: pthread_attr_t = unsafe { mem::zeroed() };
    unsafe {
        slopos_slibc::thread::pthread_attr_init(&mut attr);
        slopos_slibc::thread::pthread_attr_setstacksize(&mut attr, STACK);
        slopos_slibc::thread::pthread_attr_setdetachstate(
            &mut attr,
            slopos_slibc::thread::PTHREAD_CREATE_DETACHED,
        );
    }
    for n in 0..THREADS {
        let mut id = 0;
        let rc = unsafe {
            slopos_slibc::thread::pthread_create(&mut id, &attr, nothing, ptr::null_mut())
        };
        if rc != 0 {
            eprintln!("libc_abi_test: thread {n} created detached was refused: {rc}");
            return false;
        }
        // Nothing waits for one, so let it leave the processor.
        thread::sleep(std::time::Duration::from_millis(1));
    }
    true
}

/// POSIX's default `guardsize` is one page, and slibc's `pthread_create` reads
/// a zero on an attr that carries a stack size as a deliberate
/// `pthread_attr_setguardsize(attr, 0)` — so an `init` that lost the default
/// would give every std-created sized thread an unguarded stack, where an
/// overflow writes into whatever is mapped below instead of faulting.
fn attr_init_reports_a_guard_page() -> bool {
    let mut attr: pthread_attr_t = unsafe { mem::zeroed() };
    if unsafe { slopos_slibc::thread::pthread_attr_init(&mut attr) } != 0 {
        eprintln!("libc_abi_test: pthread_attr_init failed");
        return false;
    }
    let mut guard = 0usize;
    let rc = unsafe { slopos_slibc::thread::pthread_attr_getguardsize(&attr, &mut guard) };
    let _ = unsafe { slopos_slibc::thread::pthread_attr_destroy(&mut attr) };
    if rc != 0 || guard == 0 {
        eprintln!("libc_abi_test: pthread_attr_init reports guardsize {guard} (rc {rc})");
        return false;
    }
    true
}

static USR2_COUNT: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_usr2(_sig: i32, _info: *mut UserSiginfo, _uc: *mut c_void) {
    USR2_COUNT.fetch_add(1, Ordering::SeqCst);
}

/// A signal `pthread_kill` sends one thread interrupts that thread's blocking
/// `read`. The jobserver crate shuts its helper thread down exactly this way,
/// retrying every 10 ms for a second, so a `pthread_kill` that never delivers
/// costs every rustc with codegen work a second at exit.
fn pthread_kill_interrupts_a_blocked_read() -> bool {
    use std::io::Read;
    use std::os::unix::thread::JoinHandleExt;
    use std::time::{Duration, Instant};

    USR2_COUNT.store(0, Ordering::SeqCst);
    let act = SigAction {
        sa_sigaction: on_usr2 as *const () as usize,
        sa_mask: SigSet::empty(),
        sa_flags: SA_SIGINFO as i32,
        sa_restorer: None,
    };
    if unsafe { signal::sigaction(SIGUSR2, &act, ptr::null_mut()) } != 0 {
        eprintln!("libc_abi_test: installing the SIGUSR2 handler failed");
        return false;
    }
    let (mut reader, mut writer) = match std::io::pipe() {
        Ok(ends) => ends,
        Err(e) => {
            eprintln!("libc_abi_test: pipe failed: {e:?}");
            return false;
        }
    };
    let done = Arc::new(AtomicU32::new(0));
    let flag = Arc::clone(&done);
    let handle = thread::spawn(move || {
        let mut byte = [0u8; 1];
        let interrupted = matches!(
            reader.read(&mut byte),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted
        );
        flag.store(1, Ordering::SeqCst);
        interrupted
    });
    let thread = handle.as_pthread_t() as slopos_slibc::thread::pthread_t;
    let start = Instant::now();
    while done.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(2) {
        let rc = unsafe { slopos_slibc::thread::pthread_kill(thread, SIGUSR2) };
        if rc != 0 {
            eprintln!("libc_abi_test: pthread_kill answered {rc}");
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let took = start.elapsed();
    if done.load(Ordering::SeqCst) == 0 {
        let _ = std::io::Write::write_all(&mut writer, b"x");
    }
    let interrupted = handle.join().unwrap_or(false);
    if !interrupted || USR2_COUNT.load(Ordering::SeqCst) == 0 {
        eprintln!(
            "libc_abi_test: the blocked read was not interrupted (handler ran {} times, {took:?})",
            USR2_COUNT.load(Ordering::SeqCst)
        );
        return false;
    }
    if took > Duration::from_millis(500) {
        eprintln!("libc_abi_test: interrupting the blocked read took {took:?}");
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// `readdir` against the kernel's own records.
// ---------------------------------------------------------------------------

/// `std::fs::read_dir` is `opendir`/`readdir`/`closedir`, and slibc re-packs
/// every kernel record on the way: the `getdents64` header pads to 24 bytes
/// and `struct dirent`'s name starts at 19. Enumerating the same directory
/// both ways is what catches a re-pack that truncates, shifts or drops a name.
fn read_dir_names_match_getdents64() -> bool {
    if !work_dir() {
        eprintln!("libc_abi_test: {WORK} is not usable");
        return false;
    }
    let dir = format!("{WORK}/dents");
    let _ = fs::remove_dir_all(&dir);
    if fs::create_dir_all(&dir).is_err() {
        eprintln!("libc_abi_test: could not create {dir}");
        return false;
    }

    // Lengths chosen to straddle the five-byte difference between the two
    // header sizes and the record's 8-byte alignment padding.
    let mut want = BTreeSet::new();
    for len in [1usize, 2, 3, 4, 5, 6, 7, 8, 9, 16, 23, 24, 25, 254, 255] {
        let name: String = core::iter::repeat_n('n', len - 1)
            .chain(core::iter::once(char::from(b'0' + (len % 10) as u8)))
            .collect();
        if fs::write(format!("{dir}/{name}"), b"x").is_err() {
            eprintln!("libc_abi_test: could not create a {len}-byte name");
            return false;
        }
        want.insert(name);
    }

    let mut via_std = BTreeSet::new();
    match fs::read_dir(&dir) {
        Ok(rd) => {
            for entry in rd {
                match entry {
                    Ok(e) => {
                        via_std.insert(e.file_name().to_string_lossy().into_owned());
                    }
                    Err(e) => {
                        eprintln!("libc_abi_test: read_dir entry failed: {e:?}");
                        return false;
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("libc_abi_test: read_dir({dir}) failed: {e:?}");
            return false;
        }
    }

    let mut via_kernel = BTreeSet::new();
    let path = format!("{dir}\0");
    let fd = unsafe { open(path.as_ptr() as *const i8, O_RDONLY | O_DIRECTORY) };
    if fd < 0 {
        eprintln!("libc_abi_test: open({dir}, O_DIRECTORY) failed");
        return false;
    }
    let mut buf = [0u8; 4096];
    loop {
        let n = match Sys::getdents64(fd, buf.as_mut_ptr(), buf.len()) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                eprintln!("libc_abi_test: getdents64 failed: {}", e.raw());
                close(fd);
                return false;
            }
        };
        for rec in DirentIter::new(&buf[..n]) {
            if rec.name == b"." || rec.name == b".." {
                continue;
            }
            via_kernel.insert(String::from_utf8_lossy(rec.name).into_owned());
        }
    }
    close(fd);

    if via_std != want {
        eprintln!(
            "libc_abi_test: read_dir saw {} of {} names",
            via_std.len(),
            want.len()
        );
        for name in want.symmetric_difference(&via_std) {
            eprintln!(
                "libc_abi_test:   std differs on {:?} ({} bytes)",
                name,
                name.len()
            );
        }
        return false;
    }
    if via_kernel != want {
        eprintln!(
            "libc_abi_test: getdents64 saw {} of {} names",
            via_kernel.len(),
            want.len()
        );
        for name in want.symmetric_difference(&via_kernel) {
            eprintln!(
                "libc_abi_test:   kernel differs on {:?} ({} bytes)",
                name,
                name.len()
            );
        }
        return false;
    }

    // `readdir`'s own record, read as C reads it: the name field at 19.
    let cpath = format!("{dir}\0");
    let dirp = unsafe { slopos_slibc::io::dir::opendir(cpath.as_ptr() as *const i8) };
    if dirp.is_null() {
        eprintln!("libc_abi_test: opendir({dir}) failed");
        return false;
    }
    let mut via_readdir = BTreeSet::new();
    loop {
        let ent: *mut dirent = unsafe { slopos_slibc::io::dir::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        let name_ptr = unsafe { (*ent).d_name.as_ptr() } as *const u8;
        // SAFETY: `name_ptr` is the `d_name` of a dirent `readdir` just
        // returned, readable up to its NUL within the 256-byte field.
        let len = unsafe { slopos_slibc::u_strnlen(name_ptr, 256) };
        let bytes = unsafe { core::slice::from_raw_parts(name_ptr, len) };
        if bytes == b"." || bytes == b".." {
            continue;
        }
        via_readdir.insert(String::from_utf8_lossy(bytes).into_owned());
    }
    unsafe { slopos_slibc::io::dir::closedir(dirp) };

    if via_readdir != want {
        eprintln!(
            "libc_abi_test: readdir(3) saw {} of {} names",
            via_readdir.len(),
            want.len()
        );
        for name in want.symmetric_difference(&via_readdir) {
            eprintln!(
                "libc_abi_test:   readdir differs on {:?} ({} bytes)",
                name,
                name.len()
            );
        }
        return false;
    }

    let _ = fs::remove_dir_all(&dir);
    true
}

// ---------------------------------------------------------------------------
// `sigaction` through the 152-byte userspace struct.
// ---------------------------------------------------------------------------

static USR1_SIGNO: AtomicU32 = AtomicU32::new(0);
static USR1_COUNT: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_usr1_siginfo(sig: i32, info: *mut UserSiginfo, _uc: *mut c_void) {
    USR1_COUNT.fetch_add(1, Ordering::SeqCst);
    let signo = if info.is_null() {
        -1
    } else {
        unsafe { (*info).si_signo }
    };
    USR1_SIGNO.store(signo as u32, Ordering::SeqCst);
    let _ = sig;
}

/// The userspace `struct sigaction` is 152 bytes — handler at 0, a 128-byte
/// mask at 8, `sa_flags` at 136 — and the kernel's is 32 with a single-`u64`
/// mask. slibc narrows one to the other on the way in and widens it back on
/// the way out, so a query has to return what was installed: the same
/// handler, the same flags, and a mask read from offset 8 rather than from
/// wherever the kernel struct happens to keep its own.
fn sigaction_roundtrips_the_152_byte_struct() -> bool {
    USR1_COUNT.store(0, Ordering::SeqCst);
    USR1_SIGNO.store(0, Ordering::SeqCst);

    let mut mask = SigSet::empty();
    unsafe { signal::sigaddset(&mut mask, SIGUSR2) };

    let want_flags = (SA_SIGINFO | SA_RESTART) as i32;
    let act = SigAction {
        sa_sigaction: on_usr1_siginfo as *const () as usize,
        sa_mask: mask,
        sa_flags: want_flags,
        sa_restorer: None,
    };
    if unsafe { signal::sigaction(SIGUSR1, &act, ptr::null_mut()) } != 0 {
        eprintln!("libc_abi_test: installing the SIGUSR1 handler failed");
        return false;
    }

    let mut back = SigAction::zeroed();
    if unsafe { signal::sigaction(SIGUSR1, ptr::null(), &mut back) } != 0 {
        eprintln!("libc_abi_test: querying the SIGUSR1 action failed");
        return false;
    }

    let mut ok = true;
    if back.sa_sigaction != act.sa_sigaction {
        eprintln!(
            "libc_abi_test: handler came back as {:#x}, installed {:#x}",
            back.sa_sigaction, act.sa_sigaction
        );
        ok = false;
    }
    if back.sa_flags & want_flags != want_flags {
        eprintln!(
            "libc_abi_test: flags came back as {:#x}, want {want_flags:#x} set",
            back.sa_flags
        );
        ok = false;
    }
    if unsafe { signal::sigismember(&back.sa_mask, SIGUSR2) } != 1 {
        eprintln!("libc_abi_test: SIGUSR2 is missing from the queried sa_mask");
        ok = false;
    }
    if unsafe { signal::sigismember(&back.sa_mask, SIGUSR1) } != 0 {
        eprintln!("libc_abi_test: the queried sa_mask names SIGUSR1, which was never set");
        ok = false;
    }
    if back.sa_restorer.is_none() {
        eprintln!("libc_abi_test: the queried action carries no restorer");
        ok = false;
    }

    if ok {
        if unsafe { signal::raise(SIGUSR1) } != 0 {
            eprintln!("libc_abi_test: raise(SIGUSR1) failed");
            ok = false;
        } else {
            let count = USR1_COUNT.load(Ordering::SeqCst);
            let signo = USR1_SIGNO.load(Ordering::SeqCst);
            if count != 1 {
                eprintln!("libc_abi_test: the SA_SIGINFO handler ran {count} times");
                ok = false;
            }
            if signo != SIGUSR1 as u32 {
                eprintln!("libc_abi_test: the handler's siginfo named signal {signo}");
                ok = false;
            }
        }
    }

    let _ = unsafe { signal::signal(SIGUSR1, SIG_DFL) };
    ok
}

// ---------------------------------------------------------------------------
// `sigset_t`: signal N is bit N-1, narrowed to the kernel's single word.
// ---------------------------------------------------------------------------

/// Signal N is bit N-1 of `sigset_t.__val[0]`, and every narrowing to the
/// kernel's single-`u64` mask rests on that off-by-one: a set that placed
/// SIGUSR1 one bit over would block the wrong signal, and a member past `NSIG`
/// would name a bit the kernel's mask cannot carry at all.
fn sigset_narrows_signal_n_to_bit_n_minus_one() -> bool {
    let mut set = SigSet::empty();
    if unsafe { signal::sigemptyset(&mut set) } != 0 {
        eprintln!("libc_abi_test: sigemptyset failed");
        return false;
    }
    if unsafe { signal::sigismember(&set, SIGUSR1) } != 0 {
        eprintln!("libc_abi_test: a fresh sigset_t already names SIGUSR1");
        return false;
    }
    if unsafe { signal::sigaddset(&mut set, SIGUSR1) } != 0 {
        eprintln!("libc_abi_test: sigaddset rejected SIGUSR1");
        return false;
    }
    if unsafe { signal::sigismember(&set, SIGUSR1) } != 1
        || set.kernel_mask() != 1u64 << (SIGUSR1 - 1)
    {
        eprintln!(
            "libc_abi_test: SIGUSR1 ({SIGUSR1}) narrows to mask {:#x}, want only bit {}",
            set.kernel_mask(),
            SIGUSR1 - 1
        );
        return false;
    }
    if unsafe { signal::sigdelset(&mut set, SIGUSR1) } != 0
        || unsafe { signal::sigismember(&set, SIGUSR1) } != 0
        || set.kernel_mask() != 0
    {
        eprintln!("libc_abi_test: sigdelset left SIGUSR1 in the kernel mask");
        return false;
    }

    let nsig = slopos_slibc::types::NSIG;
    if unsafe { signal::sigaddset(&mut set, 0) } != -1
        || unsafe { signal::sigaddset(&mut set, nsig) } != -1
        || unsafe { signal::sigismember(&set, nsig) } != -1
    {
        eprintln!("libc_abi_test: a signal outside 1..NSIG was accepted into a sigset");
        return false;
    }
    if unsafe { signal::sigaddset(&mut set, nsig - 1) } != 0
        || set.kernel_mask() & (1u64 << 63) == 0
    {
        eprintln!(
            "libc_abi_test: signal {} (the last realtime one) is not bit 63",
            nsig - 1
        );
        return false;
    }

    if unsafe { signal::sigfillset(&mut set) } != 0
        || unsafe { signal::sigismember(&set, SIGUSR2) } != 1
        || set.has_unsupported_bits()
    {
        eprintln!(
            "libc_abi_test: sigfillset reached past the kernel's mask (word 0 = {:#x})",
            set.__val[0]
        );
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// `siginfo_t.si_addr` at offset 16.
// ---------------------------------------------------------------------------

static SEGV_ADDR: AtomicU64 = AtomicU64::new(0);
static SEGV_CODE: AtomicU32 = AtomicU32::new(0);
static SEGV_COUNT: AtomicU32 = AtomicU32::new(0);
static SEGV_FIX_BASE: AtomicU64 = AtomicU64::new(0);
static SEGV_FIX_LEN: AtomicUsize = AtomicUsize::new(0);

/// Records the faulting address, then makes the page writable and returns.
/// A fault signal re-executes the faulting instruction on `iretq`, so
/// repairing the mapping is the recovery: the store completes and the test
/// carries on. A handler that could not repair anything would loop.
extern "C" fn on_segv(_sig: i32, info: *mut UserSiginfo, _uc: *mut c_void) {
    SEGV_COUNT.fetch_add(1, Ordering::SeqCst);
    if !info.is_null() {
        SEGV_ADDR.store(unsafe { (*info).si_addr() }, Ordering::SeqCst);
        SEGV_CODE.store(unsafe { (*info).si_code } as u32, Ordering::SeqCst);
    }
    let base = SEGV_FIX_BASE.load(Ordering::SeqCst);
    let len = SEGV_FIX_LEN.load(Ordering::SeqCst);
    if base != 0 && len != 0 {
        unsafe { mprotect(base as *mut c_void, len, (PROT_READ | PROT_WRITE) as i32) };
    }
}

/// `si_addr` moved from offset 24 to Linux's 16 because std's unix PAL reads
/// it; a regression makes std's own stack-overflow report read zero and say
/// nothing. The kernel side is checked against the raw frame in
/// `core/src/syscall/tests_build_floor_signal.rs`; this is the other end — a real
/// userland `SA_SIGINFO` handler reading the field through the `siginfo_t`
/// slibc and `libc` both declare.
fn sigsegv_handler_reads_the_faulting_address() -> bool {
    let page = unsafe { sysconf(_SC_PAGESIZE) } as usize;
    let region = unsafe {
        mmap(
            ptr::null_mut(),
            page,
            PROT_READ as i32,
            (MAP_PRIVATE | MAP_ANONYMOUS) as i32,
            -1,
            0,
        )
    };
    if region as isize <= 0 {
        eprintln!("libc_abi_test: mmap of a read-only page failed");
        return false;
    }

    let mut alt = vec![0u8; MINSIGSTKSZ];
    let ss = stack_t {
        ss_sp: alt.as_mut_ptr() as u64,
        ss_flags: 0,
        _pad: 0,
        ss_size: alt.len() as u64,
    };
    if unsafe { signal::sigaltstack(&ss, ptr::null_mut()) } != 0 {
        eprintln!("libc_abi_test: sigaltstack failed");
        unsafe { munmap(region, page) };
        return false;
    }

    SEGV_COUNT.store(0, Ordering::SeqCst);
    SEGV_ADDR.store(0, Ordering::SeqCst);
    SEGV_CODE.store(0, Ordering::SeqCst);
    SEGV_FIX_BASE.store(region as u64, Ordering::SeqCst);
    SEGV_FIX_LEN.store(page, Ordering::SeqCst);

    let act = SigAction {
        sa_sigaction: on_segv as *const () as usize,
        sa_mask: SigSet::empty(),
        sa_flags: (SA_SIGINFO | SA_ONSTACK) as i32,
        sa_restorer: None,
    };
    if unsafe { signal::sigaction(SIGSEGV, &act, ptr::null_mut()) } != 0 {
        eprintln!("libc_abi_test: installing the SIGSEGV handler failed");
        unsafe { munmap(region, page) };
        return false;
    }

    // Deliberately not offset 0, so a handler that reported the mapping's base
    // rather than the faulting address would be caught too.
    const OFFSET: usize = 0x2a8;
    let target = unsafe { (region as *mut u8).add(OFFSET) };
    // Read first, so the leaf is present and the write that follows is a
    // protection violation (`SEGV_ACCERR`) rather than a demand fault on a page
    // that was only promised.
    core::hint::black_box(unsafe { ptr::read_volatile(target) });
    unsafe { ptr::write_volatile(target, 0x5au8) };
    let landed = unsafe { ptr::read_volatile(target) };

    let count = SEGV_COUNT.load(Ordering::SeqCst);
    let addr = SEGV_ADDR.load(Ordering::SeqCst);
    let code = SEGV_CODE.load(Ordering::SeqCst) as i32;

    let _ = unsafe { signal::signal(SIGSEGV, SIG_DFL) };
    let disable = stack_t {
        ss_sp: 0,
        ss_flags: slopos_abi::signal::SS_DISABLE,
        _pad: 0,
        ss_size: 0,
    };
    let _ = unsafe { signal::sigaltstack(&disable, ptr::null_mut()) };
    unsafe { munmap(region, page) };

    if count != 1 {
        eprintln!("libc_abi_test: the SIGSEGV handler ran {count} times, expected 1");
        return false;
    }
    if addr != target as u64 {
        eprintln!(
            "libc_abi_test: si_addr read {addr:#x}, faulted at {:#x}",
            target as u64
        );
        return false;
    }
    if code != SEGV_ACCERR {
        eprintln!("libc_abi_test: si_code was {code}, expected SEGV_ACCERR ({SEGV_ACCERR})");
        return false;
    }
    if landed != 0x5a {
        eprintln!("libc_abi_test: the repaired store left {landed:#x}");
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// `msghdr`/`cmsghdr`: a descriptor over an AF_UNIX socket.
// ---------------------------------------------------------------------------

/// Two connected AF_UNIX stream endpoints from slibc's `socketpair(2)`, each
/// told by `SO_PEERCRED` that this process made it.
fn connected_unix_pair() -> Option<(i32, i32)> {
    let mut sv = [-1i32; 2];
    if unsafe { socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
        eprintln!("libc_abi_test: socketpair(AF_UNIX) failed");
        return None;
    }
    let me = UCred {
        pid: std::process::id() as i32,
        uid: unsafe { geteuid() },
        gid: unsafe { getegid() },
    };
    for fd in sv {
        let mut raw = [0u8; 12];
        let mut len = raw.len() as u32;
        let rc = unsafe { getsockopt(fd, SOL_SOCKET, SO_PEERCRED, raw.as_mut_ptr(), &mut len) };
        if rc != 0 || len != 12 || UCred::from_bytes(&raw) != me {
            eprintln!("libc_abi_test: SO_PEERCRED did not name this process");
            close(sv[0]);
            close(sv[1]);
            return None;
        }
    }
    Some((sv[0], sv[1]))
}

unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

/// `(FD_CLOEXEC, O_NONBLOCK)` as `fd` carries them; `None` for no descriptor.
fn descriptor_flags(fd: i32) -> Option<(bool, bool)> {
    let fd_flags = unsafe { fcntl(fd, F_GETFD as i32) };
    let status = unsafe { fcntl(fd, F_GETFL as i32) };
    (fd_flags >= 0 && status >= 0).then_some((
        fd_flags & FD_CLOEXEC as i32 != 0,
        status & O_NONBLOCK as i32 != 0,
    ))
}

/// What `call` returned and its errno, or `None` if it was still blocked after a
/// second, so a lost `O_NONBLOCK` fails the case rather than hanging the suite.
fn unblocked(call: impl FnOnce() -> isize + Send + 'static) -> Option<(isize, i32)> {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let ret = call();
        let _ = tx.send((ret, errno_get()));
    });
    rx.recv_timeout(std::time::Duration::from_secs(1)).ok()
}

/// Closes what it holds when the case returns, however it returns.
struct Descriptors(Vec<i32>);

impl Descriptors {
    fn keep(&mut self, fd: i32) -> i32 {
        if fd >= 0 {
            self.0.push(fd);
        }
        fd
    }
}

impl Drop for Descriptors {
    fn drop(&mut self) {
        for &fd in &self.0 {
            close(fd);
        }
    }
}

/// An `accept4` on a nonblocking listener, retried while the handshake that
/// `connect` finished has not yet reached the listener's queue.
fn accept4_pending(listener: i32, flags: i32) -> i32 {
    for _ in 0..100 {
        let fd = unsafe { accept4(listener, ptr::null_mut(), ptr::null_mut(), flags) };
        if fd >= 0 || errno_get() != EAGAIN.raw() {
            return fd;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    -1
}

/// `socket(2)` takes `SOCK_CLOEXEC` and `SOCK_NONBLOCK` in its type argument
/// and `accept4(2)` in its fourth; both apply them to the descriptor they make
/// and refuse any other bit, and an accepted connection takes neither from
/// its listener.
fn socket_and_accept4_apply_their_flags() -> bool {
    if !work_dir() {
        return false;
    }
    let fail = |why: &str| {
        note(why);
        false
    };
    let path = format!("{WORK}/flags.sock");
    let _ = fs::remove_file(&path);
    let mut un = SockAddrUn::default();
    un.family = AF_UNIX as u16;
    un.path[..path.len()].copy_from_slice(path.as_bytes());
    let un_len = (2 + path.len()) as u32;
    let un_addr = &un as *const SockAddrUn as *const slopos_slibc::net::SockAddr;
    const UNKNOWN: i32 = 0x4000_0000;
    let mut fds = Descriptors(Vec::new());

    let listener =
        fds.keep(unsafe { socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0) });
    if descriptor_flags(listener) != Some((true, true)) {
        return fail("socket(AF_UNIX) left SOCK_CLOEXEC or SOCK_NONBLOCK off the descriptor");
    }
    if unsafe { bind(listener, un_addr, un_len) } != 0 || unsafe { listen(listener, 2) } != 0 {
        return fail("the flagged AF_UNIX listener did not bind and listen");
    }
    // A probe left blocked still holds the listener, so nothing may connect to
    // it after a failure here.
    match unblocked(move || unsafe { accept(listener, ptr::null_mut(), ptr::null_mut()) } as isize)
    {
        Some((-1, errno)) if errno == EAGAIN.raw() => {}
        Some((fd, _)) => {
            fds.keep(fd as i32);
            return fail("accept() on the SOCK_NONBLOCK listener did not answer EAGAIN");
        }
        None => return fail("accept() blocked on the SOCK_NONBLOCK listener"),
    }
    let plain = fds.keep(unsafe { socket(AF_UNIX, SOCK_STREAM, 0) });
    if descriptor_flags(plain) != Some((false, false))
        || unsafe { connect(plain, un_addr, un_len) } != 0
    {
        return fail("a plain socket(AF_UNIX) came out flagged or did not connect");
    }
    let conn =
        fds.keep(unsafe { accept4(listener, ptr::null_mut(), ptr::null_mut(), SOCK_CLOEXEC) });
    if descriptor_flags(conn) != Some((true, false)) {
        return fail("accept4(SOCK_CLOEXEC) did not make a close-on-exec, blocking descriptor");
    }
    let second = fds.keep(unsafe { socket(AF_UNIX, SOCK_STREAM, 0) });
    if unsafe { connect(second, un_addr, un_len) } != 0 {
        return fail("a second AF_UNIX connect failed");
    }
    let conn =
        fds.keep(unsafe { accept4(listener, ptr::null_mut(), ptr::null_mut(), SOCK_NONBLOCK) });
    if descriptor_flags(conn) != Some((false, true)) {
        return fail("accept4(SOCK_NONBLOCK) did not make a nonblocking descriptor");
    }
    match unblocked(move || {
        let mut byte = 0u8;
        unsafe { read(conn, (&raw mut byte).cast(), 1) }
    }) {
        Some((-1, errno)) if errno == EAGAIN.raw() => {}
        _ => return fail("a read on the accept4(SOCK_NONBLOCK) connection did not answer EAGAIN"),
    }
    if fds.keep(unsafe { socket(AF_UNIX, SOCK_STREAM | UNKNOWN, 0) }) != -1
        || errno_get() != EINVAL.raw()
    {
        return fail("socket() took an unknown type flag");
    }
    if fds.keep(unsafe { accept4(listener, ptr::null_mut(), ptr::null_mut(), UNKNOWN) }) != -1
        || errno_get() != EINVAL.raw()
    {
        return fail("accept4() took an unknown flag");
    }

    for (domain, kind, protocol, want, what) in [
        (
            AF_INET,
            SOCK_STREAM,
            IPPROTO_UDP,
            EPROTONOSUPPORT,
            "a protocol the type lacks",
        ),
        (
            AF_INET,
            SOCK_SEQPACKET,
            0,
            ESOCKTNOSUPPORT,
            "a type the family lacks",
        ),
        (AF_INET, 11, 0, EINVAL, "a type past the last one"),
        (
            AF_UNIX,
            SOCK_DGRAM,
            6,
            EPROTONOSUPPORT,
            "a foreign protocol, ahead of the type",
        ),
    ] {
        if fds.keep(unsafe { socket(domain, kind, protocol) }) != -1 || errno_get() != want.raw() {
            return fail(&format!(
                "socket() given {what} did not answer errno {}",
                want.raw()
            ));
        }
    }
    let inet_listener = fds.keep(unsafe {
        socket(
            AF_INET,
            SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
            IPPROTO_TCP,
        )
    });
    if descriptor_flags(inet_listener) != Some((true, true)) {
        return fail(
            "socket(AF_INET, SOCK_NONBLOCK | SOCK_CLOEXEC, IPPROTO_TCP) was refused or unflagged",
        );
    }
    let mut inet = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: 0,
        sin_addr: u32::from_ne_bytes([127, 0, 0, 1]),
        sin_zero: [0; 8],
    };
    let inet_addr = &raw mut inet as *mut slopos_slibc::net::SockAddr;
    let mut inet_len = mem::size_of::<SockAddrIn>() as u32;
    if unsafe { bind(inet_listener, inet_addr, inet_len) } != 0
        || unsafe { listen(inet_listener, 1) } != 0
        || unsafe { getsockname(inet_listener, inet_addr, &mut inet_len) } != 0
    {
        return fail("the flagged AF_INET listener did not bind to loopback and listen");
    }
    let client = fds.keep(unsafe { socket(AF_INET, SOCK_STREAM, 0) });
    if unsafe { connect(client, inet_addr, inet_len) } != 0 {
        return fail("a loopback connect to the flagged AF_INET listener failed");
    }
    let conn = fds.keep(accept4_pending(inet_listener, SOCK_NONBLOCK | SOCK_CLOEXEC));
    if descriptor_flags(conn) != Some((true, true)) {
        return fail(
            "accept4(AF_INET, SOCK_NONBLOCK | SOCK_CLOEXEC) did not make a flagged descriptor",
        );
    }
    match unblocked(move || {
        let mut byte = 0u8;
        unsafe { read(conn, (&raw mut byte).cast(), 1) }
    }) {
        Some((-1, errno)) if errno == EAGAIN.raw() => {}
        _ => return fail("a read on the nonblocking AF_INET connection did not answer EAGAIN"),
    }
    let _ = fs::remove_file(&path);
    true
}

/// `msghdr` is Linux's 56-byte form with a real `*mut iovec` the kernel walks,
/// and `cmsghdr` is 16 bytes with the payload at +16. Two *non-adjacent*
/// iovec segments prove the array is walked rather than the first descriptor
/// being read inline; the `SCM_RIGHTS` item resolving to the same file proves
/// `CMSG_DATA`'s offset. The kernel half of this is covered by
/// `core/src/syscall/tests.rs`; this is slibc's half.
fn sendmsg_passes_a_descriptor_and_scattered_data() -> bool {
    if !work_dir() {
        eprintln!("libc_abi_test: {WORK} is not usable");
        return false;
    }
    let payload = b"libc_abi_test scm_rights payload";
    let file = format!("{WORK}/scm_source");
    if fs::write(&file, payload).is_err() {
        eprintln!("libc_abi_test: could not write {file}");
        return false;
    }
    let Some((client, server)) = connected_unix_pair() else {
        return false;
    };

    let cfile = format!("{file}\0");
    let passed = unsafe { open(cfile.as_ptr() as *const i8, O_RDONLY) };
    if passed < 0 {
        eprintln!("libc_abi_test: could not open {file} for passing");
        close(server);
        close(client);
        return false;
    }

    let seg_a = *b"ABCD";
    let seg_b = *b"wxyz";
    let iov = [
        UserIovec {
            iov_base: seg_a.as_ptr() as u64,
            iov_len: seg_a.len() as u64,
        },
        UserIovec {
            iov_base: seg_b.as_ptr() as u64,
            iov_len: seg_b.len() as u64,
        },
    ];

    let mut ctl = [0u8; 32];
    assert!(ctl.len() >= cmsg_space(mem::size_of::<i32>()));
    let hdr = CmsgHdr {
        cmsg_len: cmsg_len(mem::size_of::<i32>()) as u64,
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
    };
    unsafe {
        ptr::write_unaligned(ctl.as_mut_ptr() as *mut CmsgHdr, hdr);
        ptr::write_unaligned(ctl.as_mut_ptr().add(CMSG_DATA_OFFSET) as *mut i32, passed);
    }

    let msg = MsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: iov.as_ptr() as u64,
        msg_iovlen: iov.len() as u64,
        msg_control: ctl.as_ptr() as u64,
        msg_controllen: cmsg_space(mem::size_of::<i32>()) as u64,
        msg_flags: 0,
        _pad1: 0,
    };

    let sent = unsafe { sendmsg(client, &msg, 0) };
    close(passed);
    if sent != (seg_a.len() + seg_b.len()) as isize {
        eprintln!("libc_abi_test: sendmsg sent {sent} bytes of 8");
        close(server);
        close(client);
        return false;
    }

    let mut got_a = [0u8; 4];
    let mut got_b = [0u8; 4];
    let riov = [
        UserIovec {
            iov_base: got_a.as_mut_ptr() as u64,
            iov_len: got_a.len() as u64,
        },
        UserIovec {
            iov_base: got_b.as_mut_ptr() as u64,
            iov_len: got_b.len() as u64,
        },
    ];
    let mut rctl = [0u8; 32];
    let mut rmsg = MsgHdr {
        msg_name: 0,
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: riov.as_ptr() as u64,
        msg_iovlen: riov.len() as u64,
        msg_control: rctl.as_mut_ptr() as u64,
        msg_controllen: rctl.len() as u64,
        msg_flags: 0,
        _pad1: 0,
    };
    let received = unsafe { recvmsg(server, &mut rmsg, 0) };
    close(server);
    close(client);

    if received != 8 {
        eprintln!("libc_abi_test: recvmsg read {received} bytes of 8");
        return false;
    }
    if got_a != seg_a || got_b != seg_b {
        eprintln!(
            "libc_abi_test: the scattered segments came back as {:?}/{:?}",
            got_a, got_b
        );
        return false;
    }
    // Both lengths exactly: a surplus descriptor is a *larger* item, so a `<`
    // bound passes while the extra fd lands in this process's table and the
    // case still reports green.
    if rmsg.msg_controllen != cmsg_space(mem::size_of::<i32>()) as u64 {
        eprintln!(
            "libc_abi_test: recvmsg reported {} control bytes, not CMSG_SPACE(sizeof(int)) = {}",
            rmsg.msg_controllen,
            cmsg_space(mem::size_of::<i32>())
        );
        return false;
    }
    let rhdr: CmsgHdr = unsafe { ptr::read_unaligned(rctl.as_ptr() as *const CmsgHdr) };
    if rhdr.cmsg_len != cmsg_len(mem::size_of::<i32>()) as u64 {
        eprintln!(
            "libc_abi_test: cmsg_len is {}, not CMSG_LEN(sizeof(int)) = {}",
            rhdr.cmsg_len,
            cmsg_len(mem::size_of::<i32>())
        );
        return false;
    }
    if rhdr.cmsg_level != SOL_SOCKET || rhdr.cmsg_type != SCM_RIGHTS {
        eprintln!(
            "libc_abi_test: the ancillary item is level {} type {}",
            rhdr.cmsg_level, rhdr.cmsg_type
        );
        return false;
    }
    let delivered: i32 =
        unsafe { ptr::read_unaligned(rctl.as_ptr().add(CMSG_DATA_OFFSET) as *const i32) };
    if delivered < 0 {
        eprintln!("libc_abi_test: CMSG_DATA at +{CMSG_DATA_OFFSET} named fd {delivered}");
        return false;
    }

    let mut back = [0u8; 64];
    let n =
        unsafe { slopos_slibc::ffi::read(delivered, back.as_mut_ptr() as *mut c_void, back.len()) };
    close(delivered);
    if n != payload.len() as isize || &back[..payload.len()] != payload {
        eprintln!("libc_abi_test: the received descriptor read {n} bytes, not the source file");
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// `sysconf`.
// ---------------------------------------------------------------------------

/// std rounds stack sizes and guard pages with `sysconf(_SC_PAGESIZE)`, so the
/// number has to be the granularity the kernel actually enforces. `mprotect`
/// is the probe: it accepts a page-aligned address and refuses anything else,
/// so a reported size that is twice or half the real one flips exactly one of
/// the two answers.
fn sysconf_pagesize_is_the_kernels_mapping_unit() -> bool {
    let page = unsafe { sysconf(_SC_PAGESIZE) };
    if page <= 0 || !(page as usize).is_power_of_two() {
        eprintln!("libc_abi_test: sysconf(_SC_PAGESIZE) answered {page}");
        return false;
    }
    let page = page as usize;

    let region = unsafe {
        mmap(
            ptr::null_mut(),
            2 * page,
            (PROT_READ | PROT_WRITE) as i32,
            (MAP_PRIVATE | MAP_ANONYMOUS) as i32,
            -1,
            0,
        )
    };
    if region as isize <= 0 {
        eprintln!("libc_abi_test: mmap of two pages failed");
        return false;
    }
    let base = region as usize;

    let aligned = unsafe { mprotect((base + page) as *mut c_void, page, PROT_READ as i32) };
    let misaligned =
        unsafe { mprotect((base + page / 2) as *mut c_void, page / 2, PROT_READ as i32) };
    unsafe { munmap(region, 2 * page) };

    if aligned != 0 {
        eprintln!("libc_abi_test: mprotect one _SC_PAGESIZE into a two-page mapping failed");
        return false;
    }
    if misaligned == 0 {
        eprintln!("libc_abi_test: mprotect half an _SC_PAGESIZE in was accepted");
        return false;
    }
    true
}

/// `std::thread::available_parallelism` *is* `sysconf(_SC_NPROCESSORS_ONLN)`
/// on this target, so comparing the two would prove nothing. The independent
/// witness is the kernel's own `cpu_info`: `sysconf` counts the bits
/// `sched_getaffinity` wrote, `cpu_info` reports what the kernel brought up,
/// and a disagreement means one of the two paths is lying about the machine.
fn sysconf_nprocs_matches_the_kernels_cpu_count() -> bool {
    let mut info = UserCpuInfo::default();
    if sys_core::cpu_info(&mut info) < 0 {
        eprintln!("libc_abi_test: cpu_info failed");
        return false;
    }
    let onln = unsafe { sysconf(_SC_NPROCESSORS_ONLN) };
    let conf = unsafe { sysconf(_SC_NPROCESSORS_CONF) };
    if onln != info.cpu_count as i64 || conf != info.cpu_count as i64 {
        eprintln!(
            "libc_abi_test: sysconf says {onln} online / {conf} configured, the kernel says {}",
            info.cpu_count
        );
        return false;
    }
    match thread::available_parallelism() {
        Ok(n) if n.get() as i64 == onln => true,
        Ok(n) => {
            eprintln!("libc_abi_test: available_parallelism answered {n}, sysconf {onln}");
            false
        }
        Err(e) => {
            eprintln!("libc_abi_test: available_parallelism failed: {e:?}");
            false
        }
    }
}

// ---------------------------------------------------------------------------
// `environ`.
// ---------------------------------------------------------------------------

/// Walks the exported `environ` array. A null array is the empty environment,
/// which is what a test binary the kernel spawns with no `envp` starts with.
fn environ_entries() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut p = slopos_slibc::env::environ;
        if p.is_null() {
            return out;
        }
        while !(*p).is_null() {
            let entry = *p;
            let len = slopos_slibc::u_strlen(entry);
            out.push(String::from_utf8_lossy(core::slice::from_raw_parts(entry, len)).into_owned());
            p = p.add(1);
        }
    }
    out
}

/// std's unix PAL walks the exported `environ` array directly for `vars()` and
/// calls `getenv` for `var()`, so the two have to answer the same thing. A
/// `setenv` that grows the array and leaves `environ` pointing at the old one
/// is invisible until something reads the array — which is exactly what
/// `std::env::vars()` does, and what this walks.
///
/// A utest binary starts with no environment at all, so every `setenv` here
/// takes the growing path rather than overwriting a slot: the case the stale
/// pointer would break.
fn environ_and_getenv_are_one_environment() -> bool {
    const NAMES: [(&str, &str); 3] = [
        ("LIBC_ABI_TEST_A", "alpha"),
        ("LIBC_ABI_TEST_B", ""),
        ("LIBC_ABI_TEST_C", "gamma=with=equals"),
    ];

    let before = environ_entries().len();
    for (name, value) in NAMES {
        unsafe { std::env::set_var(name, value) };
    }

    let entries = environ_entries();
    if entries.len() != before + NAMES.len() {
        eprintln!(
            "libc_abi_test: environ holds {} entries after {} setenv calls on {before}",
            entries.len(),
            NAMES.len()
        );
        return false;
    }

    // Every name the array lists is a name `getenv` answers with the same
    // value: the two are one environment or they are two.
    for entry in &entries {
        let Some((name, value)) = entry.split_once('=') else {
            eprintln!("libc_abi_test: environ entry {entry:?} has no '='");
            return false;
        };
        match std::env::var(name) {
            Ok(v) if v == value => {}
            Ok(v) => {
                eprintln!("libc_abi_test: environ says {name}={value:?}, getenv says {v:?}");
                return false;
            }
            Err(e) => {
                eprintln!("libc_abi_test: getenv({name}) failed although environ lists it: {e:?}");
                return false;
            }
        }
    }

    for (name, value) in NAMES {
        if !entries.iter().any(|e| e == &format!("{name}={value}")) {
            eprintln!("libc_abi_test: a setenv of {name} is not in the environ array");
            return false;
        }
    }

    // `vars()` reads the array, `var()` calls `getenv`; a count that disagrees
    // means one of them is reading a copy nothing else updates.
    let std_count = std::env::vars().count();
    if std_count != entries.len() {
        eprintln!(
            "libc_abi_test: std::env::vars() saw {std_count} entries, environ has {}",
            entries.len()
        );
        return false;
    }

    for (name, _) in NAMES {
        unsafe { std::env::remove_var(name) };
    }
    let after = environ_entries();
    if after.len() != before {
        eprintln!(
            "libc_abi_test: environ holds {} entries after the unsets, started at {before}",
            after.len()
        );
        return false;
    }
    for (name, _) in NAMES {
        if std::env::var(name).is_ok() {
            eprintln!("libc_abi_test: getenv still answers {name} after unsetenv");
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// `realpath`.
// ---------------------------------------------------------------------------

fn realpath_of(path: &str) -> Option<String> {
    let c = format!("{path}\0");
    let mut buf = [0u8; 4096];
    let got = unsafe { realpath(c.as_ptr() as *const i8, buf.as_mut_ptr() as *mut i8) };
    if got.is_null() {
        return None;
    }
    // SAFETY: `buf` is a live local array readable for `buf.len()` bytes.
    let len = unsafe { slopos_slibc::u_strnlen(buf.as_ptr(), buf.len()) };
    Some(String::from_utf8_lossy(&buf[..len]).into_owned())
}

/// `realpath` resolved a relative symlink target against the wrong directory:
/// it stripped a component it had not appended, so `/bin/ls -> coreutils`
/// canonicalised to `/coreutils` and then answered `ENOENT`.
///
/// The working directory is deliberately `/` and the argument absolute, which
/// is what separates this from `cd_test`'s case: there the cwd *was* the
/// link's directory, so resolving the target against either one gives the same
/// answer, and a resolver that used the cwd would pass. Here it cannot.
fn realpath_resolves_a_relative_link_against_the_links_directory() -> bool {
    if !work_dir() {
        eprintln!("libc_abi_test: {WORK} is not usable");
        return false;
    }
    let dir = format!("{WORK}/rp");
    let _ = fs::remove_dir_all(&dir);
    if fs::create_dir_all(&dir).is_err() {
        eprintln!("libc_abi_test: could not create {dir}");
        return false;
    }
    if fs::write(format!("{dir}/target"), b"t").is_err() {
        eprintln!("libc_abi_test: could not create the link target");
        return false;
    }
    let link = format!("{dir}/link\0");
    let rc = unsafe {
        slopos_slibc::ffi::syscalls::symlink(c"target".as_ptr(), link.as_ptr() as *const i8)
    };
    if rc != 0 {
        eprintln!("libc_abi_test: symlink(target, {dir}/link) failed");
        return false;
    }

    if std::env::set_current_dir("/").is_err() {
        eprintln!("libc_abi_test: cd / failed");
        return false;
    }

    let mut ok = true;
    let want = format!("{dir}/target");
    match realpath_of(&format!("{dir}/link")) {
        Some(got) if got == want => {}
        Some(got) => {
            eprintln!("libc_abi_test: realpath({dir}/link) answered {got:?}, want {want:?}");
            ok = false;
        }
        None => {
            eprintln!("libc_abi_test: realpath({dir}/link) failed");
            ok = false;
        }
    }

    // The shipped instance of the same shape: `/bin/ls` is a relative symlink
    // to the multicall binary, and it is what answered `ENOENT` before.
    match realpath_of("/bin/ls") {
        Some(got) if got == "/bin/coreutils" => {}
        Some(got) => {
            eprintln!("libc_abi_test: realpath(/bin/ls) answered {got:?}");
            ok = false;
        }
        None => {
            eprintln!("libc_abi_test: realpath(/bin/ls) failed");
            ok = false;
        }
    }

    let _ = fs::remove_dir_all(&dir);
    ok
}

/// The half of the C library only C can reach: `setjmp`, the `long double`
/// family, and the generated headers compiled as C. The ordered checks live
/// in the probe, linked against `libc.so` and against `libc.a`; its exit
/// status is the number of the one that failed.
fn a_c_program_uses_the_whole_libc_surface() -> bool {
    ["/bin/libc_probe", "/bin/libc_probe_static"]
        .into_iter()
        .all(c_probe_passes)
}

fn c_probe_passes(probe: &str) -> bool {
    // Captured rather than inherited: a utest's stdio is init's console, not
    // the serial line this run is read from.
    match Command::new(probe).output() {
        Ok(out) => {
            if out.status.code() == Some(0) {
                return true;
            }
            let said = String::from_utf8_lossy(&out.stderr);
            match out.status.code() {
                Some(code) => note(&format!("{probe}: check {code}: {}", said.trim())),
                None => note(&format!(
                    "{probe}: died by {:?}: {}",
                    out.status.signal(),
                    said.trim()
                )),
            }
            false
        }
        Err(e) => {
            note(&format!("spawning {probe} failed: {e}"));
            false
        }
    }
}

// ---------------------------------------------------------------------------
// The C surface git reaches for: temporary names, stamps, stream redirection,
// the group database, cancel state and the list-form execs.
// ---------------------------------------------------------------------------

fn c_path(path: &str) -> Vec<u8> {
    let mut bytes = path.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn c_str_of(ptr: *const u8) -> String {
    unsafe { std::ffi::CStr::from_ptr(ptr.cast()) }
        .to_string_lossy()
        .into_owned()
}

fn filled_name(template: &[u8]) -> String {
    String::from_utf8_lossy(&template[..template.len() - 1]).into_owned()
}

/// Two calls on the same template make two distinct entries, private to the
/// owner; a template without six trailing `X` is refused and left as it was.
fn mkstemp_and_mkdtemp_make_private_unique_names() -> bool {
    use std::os::unix::fs::PermissionsExt;
    if !work_dir() {
        return false;
    }
    let base = format!("{WORK}/tmpXXXXXX");
    let mut first = c_path(&base);
    let mut second = c_path(&base);
    let fd1 = unsafe { mkstemp(first.as_mut_ptr().cast()) };
    let fd2 = unsafe { mkstemp(second.as_mut_ptr().cast()) };
    let (a, b) = (filled_name(&first), filled_name(&second));
    let files_ok = fd1 >= 0
        && fd2 >= 0
        && a != b
        && !a.ends_with("XXXXXX")
        && [&a, &b].iter().all(|p| {
            fs::metadata(p)
                .map(|m| m.is_file() && m.permissions().mode() & 0o777 == 0o600)
                .unwrap_or(false)
        });
    close(fd1);
    close(fd2);
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    if !files_ok {
        note(&format!("mkstemp gave fds {fd1}/{fd2}, names {a} and {b}"));
        return false;
    }

    let mut dir = c_path(&base);
    let made = unsafe { mkdtemp(dir.as_mut_ptr().cast()) };
    let d = filled_name(&dir);
    let dir_ok = made == dir.as_mut_ptr().cast()
        && fs::metadata(&d)
            .map(|m| m.is_dir() && m.permissions().mode() & 0o777 == 0o700)
            .unwrap_or(false);
    let _ = fs::remove_dir(&d);
    if !dir_ok {
        note(&format!("mkdtemp answered {made:?} for {d}"));
        return false;
    }

    let bad = format!("{WORK}/badXXXXX");
    let mut template = c_path(&bad);
    let fd = unsafe { mkstemp(template.as_mut_ptr().cast()) };
    let err = errno_get();
    if fd != -1 || err != EINVAL.raw() || template != c_path(&bad) {
        note(&format!(
            "a five-X template gave fd {fd}, errno {err}, now {}",
            filled_name(&template)
        ));
        return false;
    }
    true
}

/// The stamps `utime` sets are the ones `stat` reads back, in whole seconds;
/// a null `times` is the current time.
fn utime_sets_the_stamps_stat_reads() -> bool {
    use std::os::unix::fs::MetadataExt;
    if !work_dir() {
        return false;
    }
    let path = format!("{WORK}/utime");
    if fs::write(&path, b"x").is_err() {
        return false;
    }
    let c = c_path(&path);
    let times = utimbuf {
        actime: 1_000_000,
        modtime: 2_000_000,
    };
    let set = unsafe { utime(c.as_ptr().cast(), &times) };
    let meta = fs::metadata(&path);
    let stamped = matches!(&meta, Ok(m) if m.atime() == 1_000_000 && m.mtime() == 2_000_000
        && m.atime_nsec() == 0 && m.mtime_nsec() == 0);
    if set != 0 || !stamped {
        note(&format!("utime returned {set}; stat reads {meta:?}"));
        let _ = fs::remove_file(&path);
        return false;
    }

    let mut now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { clock_gettime(CLOCK_REALTIME, &mut now) };
    let set = unsafe { utime(c.as_ptr().cast(), ptr::null()) };
    let mtime = fs::metadata(&path).map(|m| m.mtime()).unwrap_or(0);
    let _ = fs::remove_file(&path);
    if set != 0 || (mtime - now.tv_sec).abs() > 5 {
        note(&format!(
            "utime(NULL) returned {set}; mtime {mtime}, clock {}",
            now.tv_sec
        ));
        return false;
    }
    true
}

/// `freopen` onto `stderr` and `stdout` keeps fds 2 and 1, so a raw `write`
/// to the number lands in the new file after the stream's own bytes. Run in
/// a child, whose standard streams can be given away.
fn freopen_keeps_the_descriptor_number() -> bool {
    if !work_dir() {
        return false;
    }
    let err_path = format!("{WORK}/freopen-err");
    let out_path = format!("{WORK}/freopen-out");
    let (err_c, out_c) = (c_path(&err_path), c_path(&out_path));

    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe {
            let mut code = 0;
            for (path, stream, fd, code_bit) in
                [(&err_c, stdio::stderr, 2, 1), (&out_c, stdio::stdout, 1, 2)]
            {
                let got = freopen(path.as_ptr(), b"w\0".as_ptr(), stream);
                if got != stream || fileno(stream) != fd {
                    code |= code_bit;
                    continue;
                }
                fputs(b"via-stdio\n\0".as_ptr(), stream);
                fflush(stream);
                write(fd, b"via-fd\n".as_ptr().cast(), 7);
            }
            _exit(code);
        }
    }
    let mut status = 0;
    let reaped = unsafe { waitpid(pid, &mut status, 0) };
    let err_text = fs::read_to_string(&err_path).unwrap_or_default();
    let out_text = fs::read_to_string(&out_path).unwrap_or_default();
    let _ = fs::remove_file(&err_path);
    let _ = fs::remove_file(&out_path);
    let want = "via-stdio\nvia-fd\n";
    if reaped != pid
        || !WIFEXITED(status)
        || WEXITSTATUS(status) != 0
        || err_text != want
        || out_text != want
    {
        note(&format!(
            "child status {status:#x}; stderr file {err_text:?}, stdout file {out_text:?}"
        ));
        return false;
    }
    true
}

/// Two rows, `root` at gid 0 and `user` at gid 1000, each with an empty
/// NULL-terminated member list. A gid with no row is NULL without touching
/// `errno`; a short buffer for the `_r` form is `ERANGE`.
fn group_database_has_root_and_user() -> bool {
    let row_ok = |g: *mut group, gid: u32, name: &str| {
        !g.is_null()
            && unsafe {
                (*g).gr_gid == gid
                    && c_str_of((*g).gr_name.cast()) == name
                    && !(*g).gr_mem.is_null()
                    && (*(*g).gr_mem).is_null()
            }
    };
    for (gid, name, c_name) in [(0, "root", c"root"), (1000, "user", c"user")] {
        if !row_ok(unsafe { getgrgid(gid) }, gid, name)
            || !row_ok(unsafe { getgrnam(c_name.as_ptr()) }, gid, name)
        {
            note(&format!(
                "getgrgid({gid}) or getgrnam({name:?}) is not its row"
            ));
            return false;
        }
    }
    errno_set(1234);
    let missing = unsafe { getgrgid(1) };
    let absent_name = unsafe { getgrnam(c"wheel".as_ptr()) };
    if !missing.is_null() || !absent_name.is_null() || errno_get() != 1234 {
        note(&format!(
            "a missing row answered {missing:?}/{absent_name:?}, errno {}",
            errno_get()
        ));
        return false;
    }

    let mut row: group = unsafe { mem::zeroed() };
    let mut result: *mut group = ptr::dangling_mut();
    let mut small = [0u8; 4];
    let rc = unsafe { getgrgid_r(0, &mut row, small.as_mut_ptr().cast(), 4, &mut result) };
    if rc != ERANGE.raw() {
        note(&format!("getgrgid_r into 4 bytes returned {rc}"));
        return false;
    }
    true
}

/// The passwd database answers both rows by uid and by name, and nothing
/// for a uid it does not hold.
fn passwd_database_has_root_and_user() -> bool {
    for (uid, name, dir) in [(0, c"root", "/root"), (1000, c"user", "/home/user")] {
        let by_uid = unsafe { getpwuid(uid) };
        let ok = !by_uid.is_null()
            && unsafe {
                (*by_uid).pw_uid == uid
                    && (*by_uid).pw_gid == uid
                    && c_str_of((*by_uid).pw_name.cast()) == name.to_str().unwrap_or("")
                    && c_str_of((*by_uid).pw_dir.cast()) == dir
            };
        let by_name = unsafe { getpwnam(name.as_ptr()) };
        if !ok || by_name.is_null() || unsafe { (*by_name).pw_uid } != uid {
            note(&format!("the passwd row for uid {uid} is wrong"));
            return false;
        }
    }
    if !unsafe { getpwuid(1) }.is_null() {
        note("getpwuid(1) answered a row");
        return false;
    }
    true
}

/// The group set `initgroups` makes is `{group}` and the administrators',
/// which `getgroups` then reports and `getgrouplist` lists, saying how many
/// there are when given too little room; no interval timer is ever armed,
/// so one reads zero, disarming succeeds and arming is `ENOSYS`.
fn initgroups_and_the_interval_timer() -> bool {
    let set = unsafe { initgroups(c"user".as_ptr(), 1000) };
    let mut groups = [0u32; 4];
    let count = unsafe { getgroups(4, groups.as_mut_ptr()) };
    let cleared = unsafe { setgroups(0, ptr::null()) };
    let after = unsafe { getgroups(0, ptr::null_mut()) };
    let want = [1000, slopos_abi::fs::ADMIN_GID];
    if set != 0 || count != 2 || groups[..2] != want || cleared != 0 || after != 0 {
        note(&format!(
            "initgroups gave {set}, then getgroups {count} {:?}; clearing gave {cleared}, then {after}",
            groups
        ));
        return false;
    }
    let mut listed = [0u32; 4];
    let mut room: c_int = 1;
    let short = unsafe { getgrouplist(c"user".as_ptr(), 1000, listed.as_mut_ptr(), &mut room) };
    let mut whole: c_int = 4;
    let found = unsafe { getgrouplist(c"user".as_ptr(), 1000, listed.as_mut_ptr(), &mut whole) };
    if (short, room) != (-1, 2) || (found, whole) != (2, 2) || listed[..2] != want {
        note(&format!(
            "getgrouplist with room for 1 gave {short} and {room}, with room for 4 {found} and {whole}: {listed:?}"
        ));
        return false;
    }
    let mut now = itimerval {
        it_interval: timeval {
            tv_sec: 1,
            tv_usec: 1,
        },
        it_value: timeval {
            tv_sec: 1,
            tv_usec: 1,
        },
    };
    let read = unsafe { getitimer(ITIMER_REAL, &mut now) };
    let disarm = itimerval::default();
    let disarmed = unsafe { setitimer(ITIMER_REAL, &disarm, &mut now) };
    let arm = itimerval {
        it_interval: timeval::default(),
        it_value: timeval {
            tv_sec: 5,
            tv_usec: 0,
        },
    };
    errno_set(0);
    let armed = unsafe { setitimer(ITIMER_REAL, &arm, ptr::null_mut()) };
    let refused = errno_get();
    let bad = unsafe { setitimer(99, &disarm, ptr::null_mut()) };
    if read != 0
        || now.it_value.tv_sec != 0
        || now.it_interval.tv_usec != 0
        || disarmed != 0
        || armed != -1
        || refused != ENOSYS.raw()
        || bad != -1
        || errno_get() != EINVAL.raw()
    {
        note(&format!(
            "getitimer {read}, disarming {disarmed}, arming {armed} (errno {refused}), timer 99 {bad}"
        ));
        return false;
    }
    true
}

/// `dn_expand` follows a compression pointer, reports the two octets the
/// pointer occupies, and refuses a pointer to itself.
fn dn_expand_follows_a_compression_pointer() -> bool {
    let mut msg = [0u8; 40];
    msg[12..25].copy_from_slice(b"\x07example\x03com\x00");
    msg[30..36].copy_from_slice(b"\x03www\xc0\x0c");
    msg[36..38].copy_from_slice(b"\xc0\x24");
    let mut name = [0u8; 64];
    let range = msg.as_ptr_range();
    let used = unsafe {
        dn_expand(
            range.start,
            range.end,
            msg[30..].as_ptr(),
            name.as_mut_ptr().cast(),
            64,
        )
    };
    let text = c_str_of(name.as_ptr());
    let looped = unsafe {
        dn_expand(
            range.start,
            range.end,
            msg[36..].as_ptr(),
            name.as_mut_ptr().cast(),
            64,
        )
    };
    let short = unsafe {
        dn_expand(
            range.start,
            range.end,
            msg[30..].as_ptr(),
            name.as_mut_ptr().cast(),
            8,
        )
    };
    if used != 6 || text != "www.example.com" || looped != -1 || short != -1 {
        note(&format!(
            "dn_expand gave {used} {text:?}, {looped} for a loop, {short} into 8 bytes"
        ));
        return false;
    }
    true
}

/// A nameserver on loopback answers truncated over UDP, then over TCP with
/// another query's ID: `res_query` keeps the truncated reply, which answers,
/// rather than failing the server. The query leaves a wildcard-bound socket,
/// so the reply reaching it also holds the kernel to a routed source address.
fn res_query_keeps_a_truncated_reply_the_tcp_retry_does_not_better() -> bool {
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket};
    use std::sync::mpsc;
    use std::time::Duration;

    const ANSWER: [u8; 16] = [0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 1];
    let Some((udp, tcp, port)) = (5300..5400).find_map(|port| {
        let udp = UdpSocket::bind(("127.0.0.1", port)).ok()?;
        let tcp = TcpListener::bind(("127.0.0.1", port)).ok()?;
        Some((udp, tcp, port))
    }) else {
        note("a loopback UDP socket and a TCP listener on its port did not bind");
        return false;
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let served = (|| -> std::io::Result<Vec<u8>> {
            let mut query = [0u8; 512];
            let (n, from) = udp.recv_from(&mut query)?;
            let mut reply = query[..n].to_vec();
            reply[2] |= 0x82;
            reply[7] = 1;
            reply.extend_from_slice(&ANSWER);
            udp.send_to(&reply, from)?;
            let (mut stream, _) = tcp.accept()?;
            let mut len = [0u8; 2];
            stream.read_exact(&mut len)?;
            let mut other = vec![0u8; usize::from(u16::from_be_bytes(len))];
            stream.read_exact(&mut other)?;
            other[0] ^= 0xff;
            other[2] |= 0x80;
            other[7] = 1;
            other.extend_from_slice(&ANSWER);
            stream.write_all(&(other.len() as u16).to_be_bytes())?;
            stream.write_all(&other)?;
            Ok(reply)
        })();
        let _ = tx.send(served.map_err(|e| e.to_string()));
    });

    let state = &raw mut _res;
    let mut answer = [0u8; 512];
    let got = unsafe {
        (*state).nsaddr_list[0] = SockAddrIn {
            sin_family: AF_INET as u16,
            sin_port: port.to_be(),
            sin_addr: u32::from_ne_bytes([127, 0, 0, 1]),
            sin_zero: [0; 8],
        };
        (*state).nscount = 1;
        (*state).retrans = 5;
        (*state).retry = 1;
        (*state).options = RES_INIT | RES_RECURSE;
        let got = res_query(
            c"example.com".as_ptr(),
            1,
            1,
            answer.as_mut_ptr(),
            answer.len() as i32,
        );
        (*state).options = 0;
        got
    };
    let h_errno = unsafe { *__h_errno_location() };
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(reply))
            if usize::try_from(got) == Ok(reply.len()) && answer[..reply.len()] == reply[..] =>
        {
            true
        }
        served => {
            note(&format!(
                "res_query gave {got} (h_errno {h_errno}); the server: {served:?}"
            ));
            false
        }
    }
}

/// The state is per thread, the previous value comes back, and a value that
/// is neither of the two is `EINVAL`.
fn pthread_setcancelstate_round_trips_per_thread() -> bool {
    let mut old = -1;
    let first = unsafe { pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &mut old) };
    if first != 0 || old != PTHREAD_CANCEL_ENABLE {
        note(&format!("disabling returned {first}, old {old}"));
        return false;
    }
    let seen_by_peer = thread::spawn(|| {
        let mut peer_old = -1;
        unsafe { pthread_setcancelstate(PTHREAD_CANCEL_ENABLE, &mut peer_old) };
        peer_old
    })
    .join()
    .unwrap_or(-1);
    let bad = unsafe { pthread_setcancelstate(7, &mut old) };
    let back = unsafe { pthread_setcancelstate(PTHREAD_CANCEL_ENABLE, &mut old) };
    if seen_by_peer != PTHREAD_CANCEL_ENABLE
        || bad != EINVAL.raw()
        || back != 0
        || old != PTHREAD_CANCEL_DISABLE
    {
        note(&format!(
            "peer saw {seen_by_peer}, 7 returned {bad}, restoring returned {back} old {old}"
        ));
        return false;
    }
    true
}

/// `execl` hands its list to the program as argv and `execle` also the
/// environment after the list's null: `sh -c 'exit ...'` reports both back
/// in the exit status.
fn execl_and_execle_pass_the_list_as_argv() -> bool {
    let run = |with_env: bool| -> i32 {
        let pid = unsafe { fork() };
        if pid == 0 {
            unsafe {
                let sh = c"/bin/sh".as_ptr().cast::<u8>();
                let dash_c = c"-c".as_ptr().cast::<u8>();
                let end = ptr::null::<u8>();
                if with_env {
                    let env = [c"CODE=9".as_ptr().cast::<u8>(), end];
                    execle(
                        sh,
                        c"sh".as_ptr().cast(),
                        dash_c,
                        c"exit $CODE".as_ptr(),
                        end,
                        env.as_ptr(),
                    );
                } else {
                    execl(sh, c"sh".as_ptr().cast(), dash_c, c"exit 7".as_ptr(), end);
                }
                _exit(127);
            }
        }
        let mut status = 0;
        if unsafe { waitpid(pid, &mut status, 0) } != pid || !WIFEXITED(status) {
            return -1;
        }
        WEXITSTATUS(status)
    };
    let (plain, with_env) = (run(false), run(true));
    if plain != 7 || with_env != 9 {
        note(&format!("execl exited {plain}, execle exited {with_env}"));
        return false;
    }
    true
}

const CASES: &[(&str, fn() -> bool)] = &[
    (
        "zeroed_pthread_locks_work_without_init",
        zeroed_pthread_locks_work_without_init,
    ),
    (
        "zeroed_pthread_cond_times_out_on_the_realtime_clock",
        zeroed_pthread_cond_times_out_on_the_realtime_clock,
    ),
    (
        "std_mutex_and_condvar_carry_real_threads",
        std_mutex_and_condvar_carry_real_threads,
    ),
    (
        "a_detached_thread_gives_its_stack_back",
        a_detached_thread_gives_its_stack_back,
    ),
    (
        "a_requested_thread_stack_size_reaches_the_thread",
        a_requested_thread_stack_size_reaches_the_thread,
    ),
    (
        "attr_init_reports_a_guard_page",
        attr_init_reports_a_guard_page,
    ),
    (
        "pthread_kill_interrupts_a_blocked_read",
        pthread_kill_interrupts_a_blocked_read,
    ),
    (
        "read_dir_names_match_getdents64",
        read_dir_names_match_getdents64,
    ),
    (
        "sigaction_roundtrips_the_152_byte_struct",
        sigaction_roundtrips_the_152_byte_struct,
    ),
    (
        "sigset_narrows_signal_n_to_bit_n_minus_one",
        sigset_narrows_signal_n_to_bit_n_minus_one,
    ),
    (
        "sigsegv_handler_reads_the_faulting_address",
        sigsegv_handler_reads_the_faulting_address,
    ),
    (
        "socket_and_accept4_apply_their_flags",
        socket_and_accept4_apply_their_flags,
    ),
    (
        "sendmsg_passes_a_descriptor_and_scattered_data",
        sendmsg_passes_a_descriptor_and_scattered_data,
    ),
    (
        "sysconf_pagesize_is_the_kernels_mapping_unit",
        sysconf_pagesize_is_the_kernels_mapping_unit,
    ),
    (
        "sysconf_nprocs_matches_the_kernels_cpu_count",
        sysconf_nprocs_matches_the_kernels_cpu_count,
    ),
    (
        "environ_and_getenv_are_one_environment",
        environ_and_getenv_are_one_environment,
    ),
    (
        "realpath_resolves_a_relative_link_against_the_links_directory",
        realpath_resolves_a_relative_link_against_the_links_directory,
    ),
    (
        "a_c_program_uses_the_whole_libc_surface",
        a_c_program_uses_the_whole_libc_surface,
    ),
    (
        "mkstemp_and_mkdtemp_make_private_unique_names",
        mkstemp_and_mkdtemp_make_private_unique_names,
    ),
    (
        "utime_sets_the_stamps_stat_reads",
        utime_sets_the_stamps_stat_reads,
    ),
    (
        "freopen_keeps_the_descriptor_number",
        freopen_keeps_the_descriptor_number,
    ),
    (
        "group_database_has_root_and_user",
        group_database_has_root_and_user,
    ),
    (
        "passwd_database_has_root_and_user",
        passwd_database_has_root_and_user,
    ),
    (
        "pthread_setcancelstate_round_trips_per_thread",
        pthread_setcancelstate_round_trips_per_thread,
    ),
    (
        "execl_and_execle_pass_the_list_as_argv",
        execl_and_execle_pass_the_list_as_argv,
    ),
    (
        "initgroups_and_the_interval_timer",
        initgroups_and_the_interval_timer,
    ),
    (
        "dn_expand_follows_a_compression_pointer",
        dn_expand_follows_a_compression_pointer,
    ),
    (
        "res_query_keeps_a_truncated_reply_the_tcp_retry_does_not_better",
        res_query_keeps_a_truncated_reply_the_tcp_retry_does_not_better,
    ),
];

fn main() {
    slopos_slibc::test_harness::run(CASES);
}
