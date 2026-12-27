//! Running the base's e2fsprogs, which format, check and repair a volume.

use std::ffi::CString;

use slopos_abi::caps::RAW_BLOCK;
use slopos_abi::fs::O_RDONLY;
use slopos_abi::syscall::O_CLOEXEC;
use slopos_abi::task::{TASK_FLAG_USER_MODE, TaskPriority};

use crate::syscall::error::SyscallError;
use crate::syscall::fs::{open_cstr, pipe2, read_slice};
use crate::syscall::process::{self, Endowment, WaitStatus};

pub const MKE2FS: &str = "/sbin/mke2fs";
pub const E2FSCK: &str = "/sbin/e2fsck";
/// What e2fsprogs is told its configuration is: a path in the sealed base,
/// which holds no such file, so the programs take their built-in profile and
/// nothing any process writes can stand in for it. They read the variables
/// naming it with a plain `getenv`, so `AT_SECURE` does not cover them.
const E2FSPROGS_PROFILE: &str = "/usr/share/slopos/e2fsprogs.conf";

/// Hands `on_line` each line of `bytes`, keeping a line's start until its end
/// arrives.
fn split_lines(pending: &mut Vec<u8>, bytes: &[u8], on_line: &mut dyn FnMut(&[u8])) {
    for &byte in bytes {
        if byte == b'\n' {
            on_line(pending);
            pending.clear();
        } else {
            pending.push(byte);
        }
    }
}

/// Run `program` holding the raw-device right, which it needs to write a
/// volume beneath every filesystem, and nothing of this program's
/// environment, which would reach it with that right. `on_line` hears what it
/// prints; it reads nothing. The answer is its exit status.
pub fn run(program: &str, args: &[&str], on_line: &mut dyn FnMut(&str)) -> Result<i32, String> {
    let name = program.rsplit('/').next().unwrap_or(program);
    let what = format!("{name} {}", args.join(" "));
    let argv: Vec<CString> = std::iter::once(program)
        .chain(args.iter().copied())
        .map(|arg| CString::new(arg).map_err(|_| format!("{what}: an argument holds NUL")))
        .collect::<Result<_, _>>()?;
    let env: Vec<CString> = [
        format!("MKE2FS_CONFIG={E2FSPROGS_PROFILE}"),
        format!("E2FSCK_CONFIG={E2FSPROGS_PROFILE}"),
        "E2FSPROGS_UNDO_DIR=none".to_owned(),
    ]
    .into_iter()
    .map(|var| CString::new(var).expect("no NUL in a fixed variable"))
    .collect();
    let argv_ptrs: Vec<*const u8> = argv.iter().map(|a| a.as_ptr().cast()).collect();
    let env_ptrs: Vec<*const u8> = env.iter().map(|v| v.as_ptr().cast()).collect();
    let (output, said) = pipe2(O_CLOEXEC as u32).map_err(|e| format!("{what}: {e}"))?;
    let null = open_cstr(c"/dev/null", O_RDONLY | O_CLOEXEC as u32)
        .map_err(|e| format!("{what}: /dev/null: {e}"))?;
    let stdio = [
        process::clone_fd(null.raw(), 0),
        process::clone_fd(said.raw(), 1),
        process::clone_fd(said.raw(), 2),
    ];
    let pid = process::spawn_endowed(
        program.as_bytes(),
        &argv_ptrs,
        &env_ptrs,
        b"/",
        TaskPriority::Normal,
        TASK_FLAG_USER_MODE,
        &stdio,
        0,
        Endowment {
            caps: RAW_BLOCK,
            ..Endowment::NONE
        },
    );
    drop((said, null));
    if pid <= 0 {
        return Err(format!("{what}: {}", SyscallError::from_errno(-pid)));
    }
    let mut log = |line: &[u8]| on_line(&String::from_utf8_lossy(line));
    let mut pending = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match read_slice(output.raw(), &mut chunk) {
            Ok(0) => break,
            Ok(n) => split_lines(&mut pending, &chunk[..n], &mut log),
            Err(SyscallError::EINTR) => {}
            Err(_) => break,
        }
    }
    drop(output);
    if !pending.is_empty() {
        log(&pending);
    }
    match process::waitpid(pid as u32).map(|(_, status)| process::wait_status(status)) {
        Some(WaitStatus::Exited(code)) => Ok(code),
        Some(status) => Err(format!("{what} exited {status:?}")),
        None => Err(format!("{what}: could not be waited for")),
    }
}
