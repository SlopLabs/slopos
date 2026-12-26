//! `prlimit64` reports the ceilings the kernel actually enforces.
//!
//! These assert the *relationship* between what is reported and what is
//! enforced, never a specific number — the numbers live in `abi/src/quota.rs`
//! and in the gate file, and a test that pinned them here would be a third
//! place to update and the first one to drift.

use slopos_userland as _;

use slopos_slibc::process::{RLIM_INFINITY, RLIMIT_ALL, RLimit, getrlimit, prlimit, setrlimit};

use slopos_abi::quota::{RLIMIT_AS, RLIMIT_NOFILE};
use slopos_userland::syscall::{CachedShmMapping, memory};
use std::os::unix::net::{UnixListener, UnixStream};

fn zeroed() -> RLimit {
    RLimit {
        rlim_cur: 0,
        rlim_max: 0,
    }
}

fn every_published_limit_is_finite() -> bool {
    for resource in RLIMIT_ALL {
        let mut lim = zeroed();
        if getrlimit(resource, &mut lim) != 0 {
            return false;
        }
        // Infinity tells a caller to stop worrying about a resource the kernel
        // is still counting and still refusing on.
        if lim.rlim_cur == RLIM_INFINITY || lim.rlim_max == RLIM_INFINITY {
            return false;
        }
        if lim.rlim_cur == 0 || lim.rlim_cur > lim.rlim_max {
            return false;
        }
    }
    true
}

fn unknown_resources_are_refused() -> bool {
    let mut lim = zeroed();
    // 4 and 42 are outside the set this kernel maps.
    getrlimit(4, &mut lim) != 0 && getrlimit(42, &mut lim) != 0
}

/// `RLIMIT_AS` is byte-denominated: the arena counts pages, and publishing a
/// page count under a byte-named limit would understate the bound by 4096.
fn byte_limits_are_reported_in_bytes() -> bool {
    let mut lim = zeroed();
    if getrlimit(RLIMIT_AS, &mut lim) != 0 {
        return false;
    }
    lim.rlim_cur >= 4096 * 1024
}

fn lowering_a_limit_takes_effect() -> bool {
    let mut original = zeroed();
    if getrlimit(RLIMIT_NOFILE, &mut original) != 0 {
        return false;
    }

    let lowered = RLimit {
        rlim_cur: original.rlim_cur / 2,
        rlim_max: original.rlim_max,
    };
    if setrlimit(RLIMIT_NOFILE, &lowered) != 0 {
        return false;
    }

    let mut read_back = zeroed();
    if getrlimit(RLIMIT_NOFILE, &mut read_back) != 0 {
        return false;
    }
    let ok = read_back.rlim_cur == lowered.rlim_cur;

    // A lowered descriptor ceiling would follow this process into whatever the
    // harness runs next.
    setrlimit(RLIMIT_NOFILE, &original);
    ok
}

/// Past the start of the descriptor table and of an `fd_set`, below the most
/// a process may ask for.
const MANY: usize = 1500;

/// A program that asks for more descriptors gets them: `dup` hands them out,
/// `poll` watches them all, and a child starts with the limit it was given.
fn a_raised_limit_is_worth_its_number() -> bool {
    let mut original = zeroed();
    if getrlimit(RLIMIT_NOFILE, &mut original) != 0 || original.rlim_max < MANY as u64 + 16 {
        return false;
    }
    let raised = RLimit {
        rlim_cur: original.rlim_max,
        rlim_max: original.rlim_max,
    };
    let ok = setrlimit(RLIMIT_NOFILE, &raised) == 0
        && many_descriptors_are_polled()
        && child_reports(original.rlim_max);
    setrlimit(RLIMIT_NOFILE, &original);
    ok
}

fn many_descriptors_are_polled() -> bool {
    use slopos_abi::syscall::{POLLIN, UserPollFd};
    use slopos_userland::syscall::fs::poll;
    use std::io::Write;
    use std::os::fd::AsRawFd;

    let Ok((read, mut write)) = std::io::pipe() else {
        return false;
    };
    let mut held = Vec::new();
    for _ in 0..MANY {
        match read.try_clone() {
            Ok(fd) => held.push(fd),
            Err(e) => {
                eprintln!("rlimit: dup {} of {MANY}: {e:?}", held.len());
                return false;
            }
        }
    }
    let mut watched: Vec<UserPollFd> = held
        .iter()
        .map(|fd| UserPollFd {
            fd: fd.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        })
        .collect();
    if !matches!(poll(&mut watched, 0), Ok(0)) {
        return false;
    }
    write.write_all(b"x").is_ok()
        && matches!(poll(&mut watched, 1000), Ok(MANY))
        && watched.iter().all(|fd| fd.revents & POLLIN != 0)
}

fn child_reports(limit: u64) -> bool {
    std::process::Command::new("/bin/rlimit_test")
        .arg(REPORT)
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() == limit.to_string())
}

const REPORT: &str = "report";

/// Past what one process may hold of any table.
const GREEDY: usize = 2 * slopos_abi::quota::MAX_PROCESS_TABLE_SLOTS;

/// A program that takes all it can of a table the machine shares, on each
/// road there, leaves places for the next one.
fn no_program_takes_a_whole_table() -> bool {
    let mut original = zeroed();
    if getrlimit(RLIMIT_NOFILE, &mut original) != 0 {
        return false;
    }
    // Out of descriptors would stop it first and prove nothing.
    let raised = RLimit {
        rlim_cur: original.rlim_max,
        rlim_max: original.rlim_max,
    };
    if setrlimit(RLIMIT_NOFILE, &raised) != 0 {
        return false;
    }
    let mut ok = true;
    for (road, take) in ROADS {
        let mut held: Vec<Box<dyn std::any::Any>> = Vec::new();
        while held.len() < GREEDY
            && let Some(one) = take(held.len())
        {
            held.push(one);
        }
        let took = held.len();
        let stopped = took < GREEDY;
        let spare = stopped && child_finds_places();
        // Its share is free again once it lets go.
        drop(held);
        let _ = std::fs::remove_dir_all(SOCKETS);
        let again = take(0).is_some();
        if !(stopped && spare && again) {
            eprintln!("rlimit: {road}: took {took}, spare {spare}, again {again}");
            ok = false;
        }
        let _ = std::fs::remove_dir_all(SOCKETS);
    }
    setrlimit(RLIMIT_NOFILE, &original);
    ok
}

type Take = fn(usize) -> Option<Box<dyn std::any::Any>>;

const ROADS: [(&str, Take); 5] = [
    ("pipes", |_| Some(Box::new(std::io::pipe().ok()?))),
    ("network sockets", |_| {
        Some(Box::new(std::net::UdpSocket::bind("127.0.0.1:0").ok()?))
    }),
    ("socket pairs", |_| Some(Box::new(UnixStream::pair().ok()?))),
    // Mapped with the descriptor closed, so only the mapping holds it.
    ("mapped memfds", |_| {
        let fd = memory::memfd_create(0);
        if fd < 0 {
            return None;
        }
        let sized = memory::ftruncate(fd, 4096) == 0;
        let mapped = sized
            .then(|| CachedShmMapping::map_readonly_fd_borrowed(fd, 4096))
            .flatten();
        memory::close(fd);
        Some(Box::new(mapped?))
    }),
    // A full backlog takes no more, so a listener for every few clients.
    ("connections nobody accepts", |n| {
        let path = format!("{SOCKETS}/{}", n / PER_LISTENER);
        let listener = match n % PER_LISTENER {
            0 => {
                let _ = std::fs::create_dir_all(SOCKETS);
                Some(UnixListener::bind(&path).ok()?)
            }
            _ => None,
        };
        let client = UnixStream::connect(&path).ok()?;
        Some(Box::new((listener, client)))
    }),
];

const SOCKETS: &str = "/tmp/rlimit_test";
const PER_LISTENER: usize = 16;
const SPARE: &str = "spare";

fn child_finds_places() -> bool {
    std::process::Command::new("/bin/rlimit_test")
        .arg(SPARE)
        .status()
        .is_ok_and(|status| status.success())
}

/// What an ordinary program wants of each table, more than chance leaves over.
const ORDINARY: usize = 64;

fn takes_its_own_places() -> bool {
    ROADS[..ROADS.len() - 1].iter().all(|(_, take)| {
        (0..ORDINARY)
            .map(take)
            .collect::<Option<Vec<_>>>()
            .is_some()
    })
}

/// Raising is the privileged operation; granting it unconditionally would make
/// every ceiling advisory.
fn raising_the_hard_limit_is_refused() -> bool {
    let mut original = zeroed();
    if getrlimit(RLIMIT_NOFILE, &mut original) != 0 {
        return false;
    }
    let raised = RLimit {
        rlim_cur: original.rlim_cur,
        rlim_max: original.rlim_max.saturating_mul(4),
    };
    setrlimit(RLIMIT_NOFILE, &raised) != 0
}

/// The arena counts in `u32` and the ABI in `u64`, so a request too large to
/// convert has to land somewhere; mapping it to the no-limit sentinel would turn
/// the widest possible `setrlimit` into an unprivileged way to switch
/// enforcement off. Unreachable while the hard-limit check bounds every
/// published resource below `u32::MAX`, and pinned for the day one is not.
fn an_oversized_request_cannot_lift_the_ceiling() -> bool {
    let mut original = zeroed();
    if getrlimit(RLIMIT_NOFILE, &mut original) != 0 {
        return false;
    }
    // Both halves large: `rlim_cur > rlim_max` is rejected before the
    // conversion this is about.
    let huge = RLimit {
        rlim_cur: u64::MAX - 1,
        rlim_max: u64::MAX - 1,
    };
    setrlimit(RLIMIT_NOFILE, &huge);

    let mut after = zeroed();
    if getrlimit(RLIMIT_NOFILE, &mut after) != 0 {
        return false;
    }
    let ok = after.rlim_cur <= original.rlim_cur && after.rlim_cur != RLIM_INFINITY;
    setrlimit(RLIMIT_NOFILE, &original);
    ok
}

fn soft_above_hard_is_rejected() -> bool {
    let mut original = zeroed();
    if getrlimit(RLIMIT_NOFILE, &mut original) != 0 {
        return false;
    }
    let inverted = RLimit {
        rlim_cur: original.rlim_max.saturating_add(1),
        rlim_max: original.rlim_max,
    };
    setrlimit(RLIMIT_NOFILE, &inverted) != 0
}

/// There is no privilege principal in this kernel, so permitting a foreign pid
/// would be permitting it unconditionally.
fn foreign_pids_are_refused() -> bool {
    let mut lim = zeroed();
    // A pid this process is very unlikely to own.
    prlimit(31337, RLIMIT_NOFILE, None, Some(&mut lim)) != 0
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some(REPORT) {
        let mut lim = zeroed();
        getrlimit(RLIMIT_NOFILE, &mut lim);
        println!("{}", lim.rlim_cur);
        return;
    }
    if std::env::args().nth(1).as_deref() == Some(SPARE) {
        std::process::exit(i32::from(!takes_its_own_places()));
    }
    slopos_slibc::test_harness::run(&[
        (
            "every_published_limit_is_finite",
            every_published_limit_is_finite,
        ),
        (
            "unknown_resources_are_refused",
            unknown_resources_are_refused,
        ),
        (
            "byte_limits_are_reported_in_bytes",
            byte_limits_are_reported_in_bytes,
        ),
        (
            "lowering_a_limit_takes_effect",
            lowering_a_limit_takes_effect,
        ),
        (
            "a_raised_limit_is_worth_its_number",
            a_raised_limit_is_worth_its_number,
        ),
        (
            "no_program_takes_a_whole_table",
            no_program_takes_a_whole_table,
        ),
        (
            "raising_the_hard_limit_is_refused",
            raising_the_hard_limit_is_refused,
        ),
        ("soft_above_hard_is_rejected", soft_above_hard_is_rejected),
        (
            "an_oversized_request_cannot_lift_the_ceiling",
            an_oversized_request_cannot_lift_the_ceiling,
        ),
        ("foreign_pids_are_refused", foreign_pids_are_refused),
    ]);
}
