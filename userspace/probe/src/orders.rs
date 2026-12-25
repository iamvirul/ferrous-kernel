// What the probe can be told to do. Included by the program and by the kernel
// self-test that starts it (`kernel/src/task/program_smoke.rs`), so that both
// mean the same.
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
