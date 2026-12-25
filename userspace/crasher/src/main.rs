//! Uses a null pointer. Only this program ends.

#![no_std]
#![no_main]

use ferrous_userspace::{entry, log};

entry!(main);

fn main() -> i32 {
    if let Ok(log) = init::request_log() {
        log!(log, "crasher: about to use a null pointer");
    }
    // Before, because afterwards there is nobody to say it.
    let _ = init::leaving();
    // SAFETY: none, which is the point. In assembly, because in Rust this would
    // be undefined and the compiler could leave it out.
    unsafe { core::arch::asm!("mov qword ptr [{}], 1", in(reg) 0_u64) };
    0
}
