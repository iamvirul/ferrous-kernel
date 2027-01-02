//! `ferrous-userspace`: what a Ferrous program is written against (ADR-0003
//! §7).
//!
//! - [`entry!`] names the program's main function.
//! - [`syscall`] has a safe function for every system call but one:
//!   `sys_cap_delegate` needs a pid, which programs never learn. They pass
//!   capabilities in messages.
//! - [`log!`] writes a formatted line to the kernel log.
//! - [`port`] is for drivers: I/O ports that this process has attached.
//! - [`service`] is for drivers and whoever uses them: what one asks the other.
//!
//! There is no allocator and no standard library. A program starts with a
//! capability to itself and at most one more, [`BOOTSTRAP`], which its parent
//! chose.
//!
//! ```ignore
//! #![no_std]
//! #![no_main]
//! ferrous_userspace::entry!(main);
//!
//! fn main() -> i32 {
//!     0
//! }
//! ```

#![no_std]
#![warn(missing_docs)]
// The `syscall` instruction. On other machines there is nothing to call, but
// tools that look at the whole workspace still have to compile something.
#![cfg(target_arch = "x86_64")]

mod console;
pub mod port;
pub mod service;
pub mod syscall;

pub use console::{log_line, set_panic_log};
pub use ferrous_cap::{DeviceKind, Rights};
pub use ferrous_ipc::{BufferMode, BufferRef, Message, MAX_MESSAGE_CAPS, MAX_MESSAGE_WORDS};
pub use ferrous_syscall::{ExitStatus, SyscallError};
pub use syscall::{Accept, Handle};

/// The capability this program was started with, if its parent passed one.
pub const BOOTSTRAP: Handle = Handle::from_raw(ferrous_syscall::BOOTSTRAP_HANDLE);

/// Exit code of a program that panicked.
pub const PANIC_EXIT_CODE: i32 = 101;

/// Make `$main`, a `fn() -> i32`, the program. Its result is the exit code.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        /// Where the kernel starts the program, as if called from address 0.
        #[no_mangle]
        pub extern "C" fn _start() -> ! {
            let main: fn() -> i32 = $main;
            $crate::syscall::exit(main())
        }
    };
}

/// Write a formatted line to the kernel log through a log capability. Errors
/// are ignored: a program must not depend on being able to log.
#[macro_export]
macro_rules! log {
    ($handle:expr, $($arg:tt)*) => {
        $crate::log_line($handle, ::core::format_args!($($arg)*))
    };
}

/// Log the panic, if the program said where, and exit.
#[cfg(target_os = "none")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    console::log_panic(info);
    syscall::exit(PANIC_EXIT_CODE)
}
