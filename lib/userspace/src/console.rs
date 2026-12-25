//! Formatted lines for the kernel log.

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU64, Ordering};

use ferrous_syscall::LOG_MAX_LEN;

use crate::syscall::{self, Handle};

/// Where a panic is logged; 0 for nowhere.
static PANIC_LOG: AtomicU64 = AtomicU64::new(0);

/// Log panics through `handle`.
pub fn set_panic_log(handle: Handle) {
    PANIC_LOG.store(handle.raw(), Ordering::Relaxed);
}

/// Log `line` through `handle`, cut off at the longest line the kernel
/// takes. See [`log!`](crate::log!).
pub fn log_line(handle: Handle, line: fmt::Arguments) {
    let mut buffer = Line {
        bytes: [0; LOG_MAX_LEN],
        len: 0,
    };
    // Fails when the line is full, which is where it is cut off.
    let _ = buffer.write_fmt(line);
    let _ = syscall::log(handle, buffer.text());
}

#[cfg_attr(not(target_os = "none"), allow(dead_code))]
pub(crate) fn log_panic(info: &core::panic::PanicInfo) {
    let handle = PANIC_LOG.load(Ordering::Relaxed);
    if handle != 0 {
        log_line(Handle::from_raw(handle), format_args!("{info}"));
    }
}

struct Line {
    bytes: [u8; LOG_MAX_LEN],
    len: usize,
}

impl Line {
    fn text(&self) -> &str {
        // Only whole characters are ever written.
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = LOG_MAX_LEN - self.len;
        let mut fits = text.len().min(room);
        while !text.is_char_boundary(fits) {
            fits -= 1;
        }
        self.bytes[self.len..self.len + fits].copy_from_slice(&text.as_bytes()[..fits]);
        self.len += fits;
        if fits == text.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}
