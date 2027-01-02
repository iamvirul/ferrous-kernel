// What the probe can be told to do. Included by the program and by the kernel
// self-tests that start it (`kernel/src/task/program_smoke.rs` and
// the ones in `kernel/src/io`), so that both mean the same.
//
// The probe calls its bootstrap endpoint. The label of the answer is one of
// these orders.

/// Yield three times, then exit with word 0 as the code.
pub const EXIT: u64 = 1;
/// Panic.
pub const PANIC: u64 = 2;
/// Set flags that must not reach the kernel, make system calls, exit with 0.
pub const SET_FLAGS: u64 = 3;
/// Create endpoints with cap 0 and a buffer with cap 1, and pass a send-only
/// endpoint to the parent. Receive the call that comes, and crash.
pub const HOARD: u64 = 4;
/// Start the program in the buffer, wait for it, and check what is refused.
/// Cap 0 allows allocating memory and may be passed on. Exits with the number of the first check
/// that failed.
pub const START_ANOTHER: u64 = 5;
/// Be a driver: call again and again for one of the orders from `ATTACH` on, and
/// say with the next call how it went. Word 0 is then 0 or the error, and word 1
/// the result. Any other order ends it.
pub const DRIVE: u64 = 6;

/// Read address 0.
pub const READ_NULL: u64 = 10;
/// Read the address in word 0.
pub const READ_AT: u64 = 11;
/// Write to its own code.
pub const WRITE_CODE: u64 = 12;
/// Push until the stack is used up.
pub const OVERFLOW_STACK: u64 = 13;
/// Halt the CPU.
pub const HALT: u64 = 14;
/// Execute an instruction that does not exist.
pub const UNDEFINED: u64 = 15;
/// Divide by zero.
pub const DIVIDE: u64 = 16;
/// Set the trap flag.
pub const TRAP: u64 = 17;
/// Use a stack pointer that is no address.
pub const LOSE_STACK: u64 = 18;

/// Attach the hardware of cap 0, or of the handle in word 0. Then, before
/// anything else can run, read the port in word 1 and the address in word 2, if
/// they are not 0.
pub const ATTACH: u64 = 30;
/// Write word 1 to the port in word 0.
pub const WRITE_PORT: u64 = 31;
/// Read the port in word 0.
pub const READ_PORT: u64 = 32;
/// Write word 1, 32 bits, to the address in word 0.
pub const WRITE_MEMORY: u64 = 33;
/// Read 32 bits at the address in word 0.
pub const READ_MEMORY: u64 = 34;
/// Jump to the address in word 0.
pub const EXECUTE: u64 = 35;
/// Remove the capability in word 0. Then read as `ATTACH` does.
pub const REMOVE: u64 = 36;
/// Revoke the capability in word 0.
pub const REVOKE: u64 = 37;
/// Write to the port in word 0 and yield, as often as word 1 says. If word 2 is
/// not 0, read each value back after the yield. Then read the port in word 3, if
/// it is not 0. Exits with the number of values that were wrong.
pub const TAKE_TURNS: u64 = 38;
/// Bind the interrupt of cap 0 to the endpoint of cap 1, and remember it, and cap
/// 2, which allows receiving there, for the next two.
pub const BIND: u64 = 39;
/// Receive a message there. The result is its badge.
pub const AWAIT: u64 = 40;
/// Acknowledge the interrupt.
pub const ACKNOWLEDGE: u64 = 41;

/// Be a service at the endpoint of cap 0, until the supervisor says to end. Exits
/// with 0, or with the error of receiving.
pub const SERVE: u64 = 42;
/// What this service can be asked, besides what every service can. Word 0 times 2,
/// and then the client's badge.
pub const DOUBLE: u64 = 0x1000;
/// Number of bytes written so far, their sum, and number of interrupts.
pub const COUNT: u64 = 0x1001;
/// Call the bootstrap endpoint, and only then answer: a service that hangs for as
/// long as the parent wants.
pub const HANG: u64 = 0x1002;

/// Be a client of that service, which cap 0 is the way to: ask word 0 times to
/// double a number, the first of them word 1. The badge must be word 2. Exits with
/// the number of wrong answers.
pub const BE_A_CLIENT: u64 = 43;
/// Try out waiting with a limit at the endpoint of cap 0, which nobody else uses.
/// Exits with the number of the first check that failed.
pub const BE_IMPATIENT: u64 = 44;
