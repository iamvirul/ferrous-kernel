//! Access to I/O ports, for drivers (ADR-0016).
//!
//! A program must have attached a port with
//! [`io_attach`](crate::syscall::io_attach) first. Otherwise the CPU refuses,
//! and the program ends.

use core::arch::asm;

/// Read a byte from `port`.
///
/// # Safety
///
/// Reading can be an action, such as taking a byte out of a queue, and the
/// device must be ready for it.
pub unsafe fn read(port: u16) -> u8 {
    let value: u8;
    // SAFETY: `in` touches no memory. The rest is up to the caller.
    unsafe {
        asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Write a byte to `port`.
///
/// # Safety
///
/// The device must do nothing in response that this program cannot bear. One
/// that can access memory may overwrite any.
pub unsafe fn write(port: u16, value: u8) {
    // SAFETY: `out` touches no memory itself. The rest is up to the caller.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nostack, preserves_flags));
    }
}
