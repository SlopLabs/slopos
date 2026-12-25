//! A CPU exception a program raises ends that program, with the signal Linux
//! gives it, and never the machine.

use slopos_abi::signal::{SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGTRAP};
use slopos_abi::task::TaskExitReason;
use slopos_testing::{TestResult, assert_test};

use super::user_trap_stack_tests::run_probe;

const PROGRAM_PATH: &[u8] = b"/tmp/user_fault_probe";

/// Reached only when the fault did not end the program.
const EXIT_0: [u8; 9] = [
    0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, SYS_exit
    0x31, 0xff, // xor edi, edi
    0x0f, 0x05, // syscall
];

const DIVIDE_BY_ZERO: &[u8] = &[
    0x31, 0xd2, // xor edx, edx
    0x31, 0xc0, // xor eax, eax
    0x31, 0xc9, // xor ecx, ecx
    0xf7, 0xf1, // div ecx
];
const QUOTIENT_OVERFLOW: &[u8] = &[
    0xb8, 0x00, 0x00, 0x00, 0x80, // mov eax, i32::MIN
    0x99, // cdq
    0xb9, 0xff, 0xff, 0xff, 0xff, // mov ecx, -1
    0xf7, 0xf9, // idiv ecx
];
/// A non-canonical address through `rbp` is #SS, where any other base is #GP.
const STACK_FAULT: &[u8] = &[
    0x48, 0xbd, 0, 0, 0, 0, 0, 0, 0, 0x80, // mov rbp, 1 << 63
    0x48, 0x8b, 0x45, 0x00, // mov rax, [rbp]
];
const UNMASKED_X87: &[u8] = &[
    0x66, 0xc7, 0x44, 0x24, 0xfc, 0x40, 0x03, // mov word ptr [rsp - 4], 0x340
    0xdb, 0xe3, // fninit
    0xd9, 0x6c, 0x24, 0xfc, // fldcw [rsp - 4]
    0xd9, 0xee, // fldz
    0xd9, 0xee, // fldz
    0xde, 0xf9, // fdivp
    0x9b, // fwait
];
const UNMASKED_SSE: &[u8] = &[
    0xc7, 0x44, 0x24, 0xfc, 0, 0, 0, 0, // mov dword ptr [rsp - 4], 0
    0x0f, 0xae, 0x54, 0x24, 0xfc, // ldmxcsr [rsp - 4]
    0x0f, 0x57, 0xc0, // xorps xmm0, xmm0
    0xf3, 0x0f, 0x5e, 0xc0, // divss xmm0, xmm0
];
const SINGLE_STEP: &[u8] = &[
    0x9c, // pushfq
    0x48, 0x81, 0x0c, 0x24, 0x00, 0x01, 0x00, 0x00, // or qword ptr [rsp], TF
    0x9d, // popfq
    0x90, // nop
];
const INVALID_OPCODE: &[u8] = &[0x0f, 0x0b]; // ud2
const PRIVILEGED: &[u8] = &[0xf4]; // hlt

fn ends_with(name: &str, fault: &[u8], signal: u8) -> bool {
    let mut code = [0u8; 48];
    let len = fault.len() + EXIT_0.len();
    code[..fault.len()].copy_from_slice(fault);
    code[fault.len()..len].copy_from_slice(&EXIT_0);
    let Some(exit) = run_probe(PROGRAM_PATH, &code[..len]) else {
        slopos_ostd::klog_info!("USER_FAULT: {} did not end", name);
        return false;
    };
    let ended = exit.exit_reason == TaskExitReason::UserFault && exit.signal == signal;
    if !ended {
        slopos_ostd::klog_info!(
            "USER_FAULT: {} ended with {:?}, signal {}, wanted signal {}",
            name,
            exit.exit_reason,
            exit.signal,
            signal
        );
    }
    ended
}

pub fn test_a_program_s_cpu_fault_ends_the_program_alone() -> TestResult {
    let cases: [(&str, &[u8], u8); 8] = [
        ("divide by zero", DIVIDE_BY_ZERO, SIGFPE),
        ("quotient overflow", QUOTIENT_OVERFLOW, SIGFPE),
        ("stack fault", STACK_FAULT, SIGBUS),
        ("x87 error", UNMASKED_X87, SIGFPE),
        ("SSE error", UNMASKED_SSE, SIGFPE),
        ("single step", SINGLE_STEP, SIGTRAP),
        ("invalid opcode", INVALID_OPCODE, SIGILL),
        ("privileged instruction", PRIVILEGED, SIGSEGV),
    ];
    let mut failed = 0;
    for (name, fault, signal) in cases {
        failed += u32::from(!ends_with(name, fault, signal));
    }
    assert_test!(failed == 0, "{} faults ended wrong", failed);
    TestResult::Pass
}

slopos_testing::stest!(
    name = test_a_program_s_cpu_fault_ends_the_program_alone,
    suite = user_fault
);
