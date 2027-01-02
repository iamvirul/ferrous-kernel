//! `ferrous-syscall`: the Ferrous system call ABI (ADR-0007).
//!
//! Shared by the kernel (which dispatches syscalls) and, later, user-space
//! runtimes (which issue them). Everything here is pure, `no_std`, and free
//! of `unsafe`, so the validation rules can be unit-tested on the host.
//!
//! # Register convention (x86-64)
//!
//! | Register | Meaning |
//! |----------|---------|
//! | RAX | syscall number on entry, result on return |
//! | RDI, RSI, RDX, R10, R8, R9 | arguments 1–6 |
//! | RCX, R11 | clobbered by the CPU (user RIP / RFLAGS) |
//!
//! # Result encoding
//!
//! Success values lie in `[0, i64::MAX]`. Errors are returned as the
//! two's-complement negation of a Linux-compatible errno, so the top 4095
//! values of `u64` are reserved for errors.

#![no_std]
#![warn(missing_docs)]

// `#[test]` needs the std harness on the host; the crate itself stays no_std.
#[cfg(test)]
extern crate std;

use core::marker::PhantomData;
use core::time::Duration;

/// Exclusive upper bound of the user half of the address space.
///
/// x86-64 4-level paging: user addresses are `[0, USER_SPACE_END)`. Every
/// address at or above this (the non-canonical hole and the kernel half) is
/// rejected by [`UserPtr::new`].
pub const USER_SPACE_END: u64 = 0x0000_8000_0000_0000;

/// Maximum number of bytes `sys_log` accepts in one call.
///
/// Bounds the kernel stack buffer, the page-table walk (≤ 2 pages), and the
/// handler's running time, with no heap allocation.
pub const LOG_MAX_LEN: usize = 512;

/// Largest value a successful syscall may return.
///
/// Values above this would be indistinguishable from encoded errors.
pub const MAX_SUCCESS_VALUE: u64 = i64::MAX as u64;

// ---------------------------------------------------------------------------
// Syscall numbers
// ---------------------------------------------------------------------------

/// System call numbers.
///
/// `0` is deliberately unassigned so a zeroed RAX never performs a real
/// syscall; it decodes to [`SyscallError::NoSys`] like any unknown number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum SyscallNumber {
    /// `sys_exit(code: i32) -> !`: terminate the calling process.
    Exit = 1,
    /// `sys_yield() -> 0`: voluntarily give up the CPU.
    Yield = 2,
    /// `sys_log(handle, ptr: *const u8, len: u64) -> 0`: write UTF-8 text to
    /// the kernel log as one line. `handle` must name a debug-log capability
    /// with `WRITE` (ADR-0012 §6). Arguments are validated in every build;
    /// output is emitted only by debug kernels.
    Log = 3,
    /// `sys_cap_info(handle) -> (type << 32) | rights` (ADR-0011).
    CapInfo = 4,
    /// `sys_cap_derive(handle, rights) -> new handle` (ADR-0011).
    CapDerive = 5,
    /// `sys_cap_delegate(handle, target_pid, rights) -> handle in the target's
    /// table` (ADR-0011).
    CapDelegate = 6,
    /// `sys_cap_revoke(handle) -> capabilities revoked` (ADR-0011).
    CapRevoke = 7,
    /// `sys_cap_remove(handle) -> 0`: delete the caller's copy (ADR-0011).
    CapRemove = 8,
    /// `sys_endpoint_create(factory) -> handle`: a new endpoint (ADR-0006).
    EndpointCreate = 9,
    /// `sys_endpoint_close(handle) -> 0`: close it for everyone (ADR-0006).
    EndpointClose = 10,
    /// `sys_ipc_send(endpoint, message, flags, timeout) -> 0`: blocks until it
    /// is received (ADR-0013). `flags`: [`IPC_TIMEOUT`].
    IpcSend = 11,
    /// `sys_ipc_receive(endpoint, buffer, flags, timeout) -> 0`: blocks until a
    /// message arrives (ADR-0013). `flags`: [`IPC_ACCEPT_BUFFER`],
    /// [`IPC_ACCEPT_CAPS`], [`IPC_TIMEOUT`].
    IpcReceive = 12,
    /// `sys_ipc_call(endpoint, message, reply, flags, timeout) -> 0`: sends,
    /// then blocks until the answer arrives (ADR-0013). `flags`:
    /// [`IPC_ACCEPT_BUFFER`], [`IPC_ACCEPT_CAPS`], [`IPC_TIMEOUT`].
    IpcCall = 13,
    /// `sys_ipc_reply(message) -> 0`: answers the call received last
    /// (ADR-0013).
    IpcReply = 14,
    /// `sys_buffer_create(frames, len) -> handle`: a zeroed message buffer
    /// (ADR-0014).
    BufferCreate = 15,
    /// `sys_buffer_address(handle) -> address` (ADR-0014).
    BufferAddress = 16,
    /// `sys_buffer_release(handle) -> 0`: unmap and free it (ADR-0014).
    BufferRelease = 17,
    /// `sys_cap_derive_endpoint(endpoint, rights, badge) -> new handle`: a
    /// send with it shows `badge` to the receiver (ADR-0015).
    CapDeriveEndpoint = 18,
    /// `sys_process_spawn(frames, image, image_len, gift, gift_rights) ->
    /// handle`: start a program and pass it one capability (ADR-0003 §3).
    ProcessSpawn = 19,
    /// `sys_process_wait(process) -> status`: blocks until it has ended. The
    /// result is an [`ExitStatus`] (ADR-0003 §5).
    ProcessWait = 20,
    /// `sys_cap_derive_part(handle, rights, skip, count) -> new handle`: only
    /// some of the I/O ports or device memory pages (ADR-0016 §2).
    CapDerivePart = 21,
    /// `sys_io_attach(handle) -> first port or address`: let this process use
    /// its I/O ports or device memory (ADR-0016 §3).
    IoAttach = 22,
    /// `sys_device_open(devices, kind) -> handle`: a capability to the
    /// registers or the interrupt of a device (ADR-0017 §3).
    DeviceOpen = 23,
    /// `sys_interrupt_bind(interrupt, endpoint) -> 0`: from now on, the kernel
    /// sends a message to the endpoint when the device interrupts. It carries
    /// the badge of `endpoint`, which must have one (ADR-0018 §2).
    InterruptBind = 24,
    /// `sys_interrupt_acknowledge(interrupt) -> 0`: the driver has dealt with the
    /// interrupt that it was told of, and the next one can come (ADR-0018 §3).
    InterruptAcknowledge = 25,
}

/// Flag for `sys_ipc_receive` and `sys_ipc_call`: take a buffer that comes
/// with the message. Without it, such a buffer is freed (ADR-0014 §4).
pub const IPC_ACCEPT_BUFFER: u64 = 1 << 0;
/// Flag for `sys_ipc_receive` and `sys_ipc_call`: take capabilities that come
/// with the message. Without it, they are dropped (ADR-0015 §4).
pub const IPC_ACCEPT_CAPS: u64 = 1 << 1;
/// Flag for `sys_ipc_send`, `sys_ipc_receive` and `sys_ipc_call`: give up after
/// as many milliseconds as the last argument says, with
/// [`SyscallError::TimedOut`]. 0 means not to wait at all. Without this flag, the
/// last argument is not looked at (ADR-0019 §1).
pub const IPC_TIMEOUT: u64 = 1 << 2;

/// The flag and the last argument that say to wait at most `timeout`, or for
/// ever. Rounded up, so that only zero means not to wait at all.
pub fn encode_timeout(timeout: Option<Duration>) -> (u64, u64) {
    const NANOS_PER_MILLI: u128 = 1_000_000;
    let Some(timeout) = timeout else {
        return (0, 0);
    };
    let millis = timeout.as_nanos().div_ceil(NANOS_PER_MILLI);
    (IPC_TIMEOUT, u64::try_from(millis).unwrap_or(u64::MAX))
}

impl SyscallNumber {
    /// The raw number placed in RAX to invoke this syscall.
    pub const fn as_u64(self) -> u64 {
        self as u64
    }
}

impl TryFrom<u64> for SyscallNumber {
    type Error = SyscallError;

    fn try_from(raw: u64) -> Result<Self, Self::Error> {
        match raw {
            1 => Ok(Self::Exit),
            2 => Ok(Self::Yield),
            3 => Ok(Self::Log),
            4 => Ok(Self::CapInfo),
            5 => Ok(Self::CapDerive),
            6 => Ok(Self::CapDelegate),
            7 => Ok(Self::CapRevoke),
            8 => Ok(Self::CapRemove),
            9 => Ok(Self::EndpointCreate),
            10 => Ok(Self::EndpointClose),
            11 => Ok(Self::IpcSend),
            12 => Ok(Self::IpcReceive),
            13 => Ok(Self::IpcCall),
            14 => Ok(Self::IpcReply),
            15 => Ok(Self::BufferCreate),
            16 => Ok(Self::BufferAddress),
            17 => Ok(Self::BufferRelease),
            18 => Ok(Self::CapDeriveEndpoint),
            19 => Ok(Self::ProcessSpawn),
            20 => Ok(Self::ProcessWait),
            21 => Ok(Self::CapDerivePart),
            22 => Ok(Self::IoAttach),
            23 => Ok(Self::DeviceOpen),
            24 => Ok(Self::InterruptBind),
            25 => Ok(Self::InterruptAcknowledge),
            _ => Err(SyscallError::NoSys),
        }
    }
}

// ---------------------------------------------------------------------------
// Errors and result encoding
// ---------------------------------------------------------------------------

/// Errors a syscall can return. Discriminants are Linux-compatible errnos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum SyscallError {
    /// `ESRCH`: no such process (or kernel object), no caller to answer, or no
    /// interrupt to acknowledge.
    NoProcess = 3,
    /// `ENOEXEC`: not a program that can be loaded.
    NotExecutable = 8,
    /// `EBADF`: the handle does not name a live capability the caller holds.
    BadHandle = 9,
    /// `ENOMEM`: the kernel is out of memory.
    NoMemory = 12,
    /// `EACCES`: the capability does not allow this operation.
    Access = 13,
    /// `EFAULT`: a pointer argument does not name readable user memory.
    Fault = 14,
    /// `EBUSY`: the interrupt is bound already.
    Busy = 16,
    /// `ENODEV`: the machine has no such device, or the kernel does not know.
    NoDevice = 19,
    /// `EINVAL`: an argument is out of range or malformed.
    Invalid = 22,
    /// `ENFILE`: a system-wide table is full (capability nodes, endpoints).
    SystemCapsFull = 23,
    /// `EMFILE`: the capability table has no room.
    TooManyCaps = 24,
    /// `EPIPE`: the endpoint is closed.
    EndpointClosed = 32,
    /// `ENOSYS`: unknown or reserved syscall number.
    NoSys = 38,
    /// `ETIMEDOUT`: nobody came, or answered, in time.
    TimedOut = 110,
}

impl SyscallError {
    /// Every error, for decoding.
    pub const ALL: [SyscallError; 14] = [
        SyscallError::NoProcess,
        SyscallError::NotExecutable,
        SyscallError::BadHandle,
        SyscallError::NoMemory,
        SyscallError::Access,
        SyscallError::Fault,
        SyscallError::Busy,
        SyscallError::NoDevice,
        SyscallError::Invalid,
        SyscallError::SystemCapsFull,
        SyscallError::TooManyCaps,
        SyscallError::EndpointClosed,
        SyscallError::NoSys,
        SyscallError::TimedOut,
    ];

    /// The positive errno value.
    pub const fn errno(self) -> u64 {
        self as u64
    }

    /// The value placed in RAX: `-(errno)` as `u64`.
    pub const fn to_return_value(self) -> u64 {
        0u64.wrapping_sub(self.errno())
    }
}

/// Result of a syscall handler before encoding into RAX.
pub type SyscallResult = Result<u64, SyscallError>;

/// Encode a handler result into the value returned in RAX.
///
/// # Panics (debug builds only)
///
/// If a handler returns a success value above [`MAX_SUCCESS_VALUE`]; that
/// is a kernel bug, because user space would decode it as an error.
pub fn encode_result(result: SyscallResult) -> u64 {
    match result {
        Ok(value) => {
            debug_assert!(
                value <= MAX_SUCCESS_VALUE,
                "syscall success value {value:#x} collides with the error range"
            );
            value
        }
        Err(error) => error.to_return_value(),
    }
}

/// Decode RAX after a syscall: the inverse of [`encode_result`], for programs.
///
/// An errno this crate does not know, from a newer kernel, decodes to
/// [`SyscallError::NoSys`].
///
/// # Errors
///
/// The syscall's own error.
pub fn decode_result(raw: u64) -> SyscallResult {
    if raw <= MAX_SUCCESS_VALUE {
        return Ok(raw);
    }
    Err(SyscallError::ALL
        .into_iter()
        .find(|error| error.to_return_value() == raw)
        .unwrap_or(SyscallError::NoSys))
}

// ---------------------------------------------------------------------------
// How a process ended (ADR-0003 §4, §5)
// ---------------------------------------------------------------------------

/// How a process ended, as `sys_process_wait` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    /// It called `sys_exit` with this code.
    Exited(i32),
    /// It caused this CPU exception (a vector number, for example 14 for a
    /// page fault).
    Crashed(u8),
}

impl ExitStatus {
    const CRASHED: u64 = 1 << 32;

    /// The syscall result: the code in the low 32 bits, or bit 32 and the
    /// exception. Always `<= MAX_SUCCESS_VALUE`.
    pub const fn to_raw(self) -> u64 {
        match self {
            ExitStatus::Exited(code) => code as u32 as u64,
            ExitStatus::Crashed(vector) => Self::CRASHED | vector as u64,
        }
    }

    /// Inverse of [`to_raw`](Self::to_raw). `None` for anything it does not
    /// produce.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        match raw >> 32 {
            0 => Some(ExitStatus::Exited(raw as u32 as i32)),
            1 if raw as u32 <= u8::MAX as u32 => Some(ExitStatus::Crashed(raw as u8)),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Capability syscall arguments (ADR-0011)
// ---------------------------------------------------------------------------

/// Decode a `u32` rights argument from its 64-bit register.
///
/// Only the width is checked here; the kernel then rejects reserved rights
/// bits. Out-of-range bits are rejected, never masked (ADR-0011 §1).
///
/// # Errors
///
/// [`SyscallError::Invalid`] if any of bits 32..=63 is set.
pub const fn decode_rights_arg(raw: u64) -> Result<u32, SyscallError> {
    if raw > u32::MAX as u64 {
        Err(SyscallError::Invalid)
    } else {
        Ok(raw as u32)
    }
}

/// Pack `sys_cap_info`'s result: rights in bits 0..=31, the object type in
/// bits 32..=39, zero above. Always `<= MAX_SUCCESS_VALUE`.
pub const fn pack_cap_info(object_type: u8, rights: u32) -> u64 {
    ((object_type as u64) << 32) | rights as u64
}

/// Inverse of [`pack_cap_info`]: `(object_type, rights)`.
pub const fn unpack_cap_info(value: u64) -> (u8, u32) {
    ((value >> 32) as u8, value as u32)
}

// ---------------------------------------------------------------------------
// Well-known handles (ADR-0012)
// ---------------------------------------------------------------------------

/// The handle of slot `slot` in a fresh capability table: generation 1,
/// index in the low 16 bits (ADR-0005 §5).
const fn first_handle(slot: u16) -> u64 {
    (1 << 16) | slot as u64
}

/// Every process: the capability to itself.
pub const SELF_HANDLE: u64 = first_handle(1);
/// Every program that was started with a gift: the capability its parent
/// chose for it, usually an endpoint to the parent (ADR-0003 §3).
pub const BOOTSTRAP_HANDLE: u64 = first_handle(2);
/// Init only: authority to allocate physical frames.
pub const INIT_FRAMES_HANDLE: u64 = first_handle(2);
/// Init only: authority to create endpoints.
pub const INIT_ENDPOINTS_HANDLE: u64 = first_handle(3);
/// Init only: authority to write to the kernel log.
pub const INIT_LOG_HANDLE: u64 = first_handle(4);
/// Init only: authority to open devices.
pub const INIT_DEVICES_HANDLE: u64 = first_handle(5);

// ---------------------------------------------------------------------------
// Log text (ADR-0012 §6)
// ---------------------------------------------------------------------------

/// Displays user text on a single line: control characters, newlines
/// included, are written escaped (`\n`, `\u{1b}`).
///
/// Printed raw, a newline would let a process forge a kernel log line, and
/// an escape sequence would let it drive the terminal showing the log.
///
/// Escaping lengthens text by at most [`SingleLine::MAX_EXPANSION`] times,
/// so one `sys_log` call prints a bounded amount.
#[derive(Debug, Clone, Copy)]
pub struct SingleLine<'a>(pub &'a str);

impl SingleLine<'_> {
    /// Most output bytes per input byte: `\u{1b}` for a one-byte character.
    pub const MAX_EXPANSION: usize = 6;
}

impl core::fmt::Display for SingleLine<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use core::fmt::Write;
        for c in self.0.chars() {
            if c.is_control() {
                write!(f, "{}", c.escape_default())?;
            } else {
                f.write_char(c)?;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// User pointers
// ---------------------------------------------------------------------------

/// A validated reference to `count` consecutive `T`s in user memory.
///
/// Construction checks only what can be checked without page tables:
/// overflow, bounds, and alignment. It does **not** prove the memory is
/// mapped; the kernel's `copy_from_user` does that before every access.
/// There is deliberately no way to dereference a `UserPtr` directly.
pub struct UserPtr<T> {
    addr: u64,
    count: usize,
    // `fn() -> T` keeps UserPtr Send/Sync/Copy regardless of `T`: it holds
    // an address, never a `T`.
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for UserPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for UserPtr<T> {}

impl<T> core::fmt::Debug for UserPtr<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserPtr")
            .field("addr", &format_args!("{:#x}", self.addr))
            .field("count", &self.count)
            .finish()
    }
}

impl<T> UserPtr<T> {
    /// Validate a user-supplied `(addr, count)` pair.
    ///
    /// # Errors
    ///
    /// [`SyscallError::Fault`] if any of these hold:
    /// - `count * size_of::<T>()` overflows, or `addr + byte_len` overflows;
    /// - `addr` is not below [`USER_SPACE_END`], or the range ends above it
    ///   (kernel or non-canonical);
    /// - `addr` is null and the range is non-empty;
    /// - `addr` is not aligned to `align_of::<T>()`.
    ///
    /// An empty range (`count == 0`, or a zero-sized `T`) at any user-half
    /// address is valid and is never dereferenced.
    pub fn new(addr: u64, count: u64) -> Result<Self, SyscallError> {
        let count = usize::try_from(count).map_err(|_| SyscallError::Fault)?;
        let byte_len = core::mem::size_of::<T>()
            .checked_mul(count)
            .and_then(|len| u64::try_from(len).ok())
            .ok_or(SyscallError::Fault)?;
        let end = addr.checked_add(byte_len).ok_or(SyscallError::Fault)?;

        // The start must itself be a user address. `end > USER_SPACE_END`
        // alone would admit an *empty* range starting at the exclusive bound.
        if addr >= USER_SPACE_END || end > USER_SPACE_END {
            return Err(SyscallError::Fault);
        }
        if byte_len != 0 && addr == 0 {
            return Err(SyscallError::Fault);
        }
        if !addr.is_multiple_of(core::mem::align_of::<T>() as u64) {
            return Err(SyscallError::Fault);
        }

        Ok(Self {
            addr,
            count,
            _marker: PhantomData,
        })
    }

    /// Start address in user space.
    pub const fn addr(self) -> u64 {
        self.addr
    }

    /// Number of `T` elements.
    pub const fn count(self) -> usize {
        self.count
    }

    /// Length of the range in bytes (cannot overflow: checked in `new`).
    pub const fn byte_len(self) -> usize {
        self.count * core::mem::size_of::<T>()
    }

    /// `true` if the range covers no bytes.
    pub const fn is_empty(self) -> bool {
        self.byte_len() == 0
    }
}

// ---------------------------------------------------------------------------
// sys_log argument rules
// ---------------------------------------------------------------------------

/// Validate `sys_log(ptr, len)` arguments before any memory is touched.
///
/// # Errors
///
/// - [`SyscallError::Invalid`] if `len > LOG_MAX_LEN` (checked first, so an
///   oversized request never triggers a page walk).
/// - [`SyscallError::Fault`] for any [`UserPtr::new`] failure.
pub fn validate_log_args(ptr: u64, len: u64) -> Result<UserPtr<u8>, SyscallError> {
    if len > LOG_MAX_LEN as u64 {
        return Err(SyscallError::Invalid);
    }
    UserPtr::new(ptr, len)
}

/// Interpret bytes copied from user space as log text.
///
/// # Errors
///
/// [`SyscallError::Invalid`] if the bytes are not valid UTF-8.
pub fn validate_log_text(bytes: &[u8]) -> Result<&str, SyscallError> {
    core::str::from_utf8(bytes).map_err(|_| SyscallError::Invalid)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- SyscallNumber ---

    #[test]
    fn known_numbers_decode() {
        assert_eq!(SyscallNumber::try_from(1), Ok(SyscallNumber::Exit));
        assert_eq!(SyscallNumber::try_from(2), Ok(SyscallNumber::Yield));
        assert_eq!(SyscallNumber::try_from(3), Ok(SyscallNumber::Log));
        assert_eq!(SyscallNumber::try_from(4), Ok(SyscallNumber::CapInfo));
        assert_eq!(SyscallNumber::try_from(5), Ok(SyscallNumber::CapDerive));
        assert_eq!(SyscallNumber::try_from(6), Ok(SyscallNumber::CapDelegate));
        assert_eq!(SyscallNumber::try_from(7), Ok(SyscallNumber::CapRevoke));
        assert_eq!(SyscallNumber::try_from(8), Ok(SyscallNumber::CapRemove));
        assert_eq!(
            SyscallNumber::try_from(9),
            Ok(SyscallNumber::EndpointCreate)
        );
        assert_eq!(
            SyscallNumber::try_from(10),
            Ok(SyscallNumber::EndpointClose)
        );
        assert_eq!(SyscallNumber::try_from(11), Ok(SyscallNumber::IpcSend));
        assert_eq!(SyscallNumber::try_from(12), Ok(SyscallNumber::IpcReceive));
        assert_eq!(SyscallNumber::try_from(13), Ok(SyscallNumber::IpcCall));
        assert_eq!(SyscallNumber::try_from(14), Ok(SyscallNumber::IpcReply));
        assert_eq!(SyscallNumber::try_from(15), Ok(SyscallNumber::BufferCreate));
        assert_eq!(
            SyscallNumber::try_from(16),
            Ok(SyscallNumber::BufferAddress)
        );
        assert_eq!(
            SyscallNumber::try_from(17),
            Ok(SyscallNumber::BufferRelease)
        );
        assert_eq!(
            SyscallNumber::try_from(18),
            Ok(SyscallNumber::CapDeriveEndpoint)
        );
        assert_eq!(SyscallNumber::try_from(19), Ok(SyscallNumber::ProcessSpawn));
        assert_eq!(SyscallNumber::try_from(20), Ok(SyscallNumber::ProcessWait));
        assert_eq!(
            SyscallNumber::try_from(21),
            Ok(SyscallNumber::CapDerivePart)
        );
        assert_eq!(SyscallNumber::try_from(22), Ok(SyscallNumber::IoAttach));
        assert_eq!(SyscallNumber::try_from(23), Ok(SyscallNumber::DeviceOpen));
        assert_eq!(
            SyscallNumber::try_from(24),
            Ok(SyscallNumber::InterruptBind)
        );
        assert_eq!(
            SyscallNumber::try_from(25),
            Ok(SyscallNumber::InterruptAcknowledge)
        );
    }

    #[test]
    fn numbers_round_trip() {
        for nr in [
            SyscallNumber::Exit,
            SyscallNumber::Yield,
            SyscallNumber::Log,
            SyscallNumber::CapInfo,
            SyscallNumber::CapDerive,
            SyscallNumber::CapDelegate,
            SyscallNumber::CapRevoke,
            SyscallNumber::CapRemove,
            SyscallNumber::EndpointCreate,
            SyscallNumber::EndpointClose,
            SyscallNumber::IpcSend,
            SyscallNumber::IpcReceive,
            SyscallNumber::IpcCall,
            SyscallNumber::IpcReply,
            SyscallNumber::BufferCreate,
            SyscallNumber::BufferAddress,
            SyscallNumber::BufferRelease,
            SyscallNumber::CapDeriveEndpoint,
            SyscallNumber::ProcessSpawn,
            SyscallNumber::ProcessWait,
            SyscallNumber::CapDerivePart,
            SyscallNumber::IoAttach,
            SyscallNumber::DeviceOpen,
            SyscallNumber::InterruptBind,
            SyscallNumber::InterruptAcknowledge,
        ] {
            assert_eq!(SyscallNumber::try_from(nr.as_u64()), Ok(nr));
        }
    }

    #[test]
    fn zero_is_reserved_and_returns_enosys() {
        assert_eq!(SyscallNumber::try_from(0), Err(SyscallError::NoSys));
    }

    #[test]
    fn unknown_numbers_return_enosys() {
        for raw in [26, 0xFFFF, u64::MAX] {
            assert_eq!(SyscallNumber::try_from(raw), Err(SyscallError::NoSys));
        }
    }

    // --- Result encoding ---

    #[test]
    fn errors_encode_as_negated_linux_errno() {
        assert_eq!(SyscallError::Fault.to_return_value() as i64, -14);
        assert_eq!(SyscallError::Invalid.to_return_value() as i64, -22);
        assert_eq!(SyscallError::NoSys.to_return_value() as i64, -38);
    }

    #[test]
    fn a_timeout_is_rounded_up_to_milliseconds() {
        assert_eq!(encode_timeout(None), (0, 0), "no flag");
        for (nanos, millis) in [
            (0, 0),
            (1, 1),
            (999, 1),
            (1000, 1),
            (1_000_000, 1),
            (1_000_001, 2),
            (20_000_000, 20),
        ] {
            let encoded = encode_timeout(Some(Duration::from_nanos(nanos)));
            assert_eq!(encoded, (IPC_TIMEOUT, millis), "{nanos} ns");
        }
        let longest = encode_timeout(Some(Duration::MAX));
        assert_eq!(longest, (IPC_TIMEOUT, u64::MAX));
    }

    #[test]
    fn capability_errnos_are_linux_compatible() {
        assert_eq!(SyscallError::NoProcess.errno(), 3); // ESRCH
        assert_eq!(SyscallError::BadHandle.errno(), 9); // EBADF
        assert_eq!(SyscallError::NoMemory.errno(), 12); // ENOMEM
        assert_eq!(SyscallError::Access.errno(), 13); // EACCES
        assert_eq!(SyscallError::Busy.errno(), 16); // EBUSY
        assert_eq!(SyscallError::SystemCapsFull.errno(), 23); // ENFILE
        assert_eq!(SyscallError::TooManyCaps.errno(), 24); // EMFILE
        assert_eq!(SyscallError::EndpointClosed.errno(), 32); // EPIPE
        assert_eq!(SyscallError::TimedOut.errno(), 110); // ETIMEDOUT
    }

    // --- Capability arguments ---

    #[test]
    fn rights_arg_accepts_any_u32() {
        assert_eq!(decode_rights_arg(0), Ok(0));
        assert_eq!(decode_rights_arg(0x1f), Ok(0x1f));
        assert_eq!(decode_rights_arg(u32::MAX as u64), Ok(u32::MAX));
    }

    #[test]
    fn rights_arg_rejects_every_upper_bit() {
        for bit in 32..64 {
            assert_eq!(
                decode_rights_arg(1 << bit),
                Err(SyscallError::Invalid),
                "bit {bit}"
            );
        }
    }

    #[test]
    fn cap_info_packs_type_above_rights() {
        let v = pack_cap_info(3, 0x0b);
        assert_eq!(v, 0x0000_0003_0000_000b);
        assert_eq!(unpack_cap_info(v), (3, 0x0b));
        let max = pack_cap_info(u8::MAX, u32::MAX);
        assert!(max <= MAX_SUCCESS_VALUE);
        assert_eq!(unpack_cap_info(max), (u8::MAX, u32::MAX));
    }

    #[test]
    fn success_encodes_unchanged() {
        assert_eq!(encode_result(Ok(0)), 0);
        assert_eq!(encode_result(Ok(MAX_SUCCESS_VALUE)), MAX_SUCCESS_VALUE);
    }

    #[test]
    fn error_encodes_to_return_value() {
        assert_eq!(
            encode_result(Err(SyscallError::NoSys)),
            SyscallError::NoSys.to_return_value()
        );
    }

    #[test]
    fn programs_decode_what_the_kernel_encodes() {
        for value in [0, 1, u64::from(u32::MAX), MAX_SUCCESS_VALUE] {
            assert_eq!(decode_result(encode_result(Ok(value))), Ok(value));
        }
        for error in SyscallError::ALL {
            // Without a wildcard, a new error does not compile until it is
            // listed here, next to the reminder to add it to `ALL`.
            match error {
                SyscallError::NoProcess
                | SyscallError::NotExecutable
                | SyscallError::BadHandle
                | SyscallError::NoMemory
                | SyscallError::Access
                | SyscallError::Fault
                | SyscallError::Invalid
                | SyscallError::NoDevice
                | SyscallError::Busy
                | SyscallError::SystemCapsFull
                | SyscallError::TooManyCaps
                | SyscallError::EndpointClosed
                | SyscallError::NoSys
                | SyscallError::TimedOut => {}
            }
            assert_eq!(decode_result(encode_result(Err(error))), Err(error));
        }
        let unknown = 0_u64.wrapping_sub(4000);
        assert_eq!(decode_result(unknown), Err(SyscallError::NoSys));
    }

    #[test]
    fn exit_status_round_trips() {
        for status in [
            ExitStatus::Exited(0),
            ExitStatus::Exited(1),
            ExitStatus::Exited(-1),
            ExitStatus::Exited(i32::MIN),
            ExitStatus::Crashed(0),
            ExitStatus::Crashed(14),
            ExitStatus::Crashed(255),
        ] {
            assert!(status.to_raw() <= MAX_SUCCESS_VALUE);
            assert_eq!(ExitStatus::from_raw(status.to_raw()), Some(status));
        }
        assert_ne!(
            ExitStatus::Exited(14).to_raw(),
            ExitStatus::Crashed(14).to_raw()
        );
        for raw in [1 << 32 | 256, 2 << 32, u64::MAX] {
            assert_eq!(ExitStatus::from_raw(raw), None);
        }
    }

    // The guard is a `debug_assert!`, so it only exists with debug assertions
    // on; `cargo test --release` must not expect it.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "collides with the error range")]
    fn success_in_error_range_panics_in_debug() {
        encode_result(Ok(u64::MAX));
    }

    // --- Well-known handles ---

    #[test]
    fn well_known_handles_are_slots_1_to_5_at_generation_1() {
        assert_eq!(
            [
                SELF_HANDLE,
                INIT_FRAMES_HANDLE,
                INIT_ENDPOINTS_HANDLE,
                INIT_LOG_HANDLE,
                INIT_DEVICES_HANDLE
            ],
            [0x1_0001, 0x1_0002, 0x1_0003, 0x1_0004, 0x1_0005]
        );
    }

    // --- Log text ---

    #[test]
    fn single_line_keeps_printable_text() {
        for text in ["", "hello", "héllo → 世界", r"a\b"] {
            assert_eq!(std::format!("{}", SingleLine(text)), text);
        }
    }

    #[test]
    fn single_line_cannot_forge_a_log_line() {
        let forged = "\r\n[INFO ] ferrous_kernel: fake";
        let shown = std::format!("{}", SingleLine(forged));
        assert_eq!(shown, r"\r\n[INFO ] ferrous_kernel: fake");
    }

    #[test]
    fn single_line_output_is_bounded() {
        let mut worst = 0;
        for c in char::MIN..=char::MAX {
            let mut buf = [0; 4];
            let text: &str = c.encode_utf8(&mut buf);
            let shown = std::format!("{}", SingleLine(text)).len();
            assert!(shown <= SingleLine::MAX_EXPANSION * text.len(), "{c:?}");
            worst = worst.max(shown / text.len());
        }
        assert_eq!(worst, SingleLine::MAX_EXPANSION, "the bound is tight");
    }

    #[test]
    fn single_line_escapes_every_control_character() {
        for c in (0..=0x9fu8).map(char::from).filter(|c| c.is_control()) {
            let text = std::string::String::from(c);
            let shown = std::format!("{}", SingleLine(&text));
            assert!(!shown.chars().any(char::is_control), "{c:?} -> {shown:?}");
            assert!(shown.starts_with('\\'), "{c:?} -> {shown:?}");
        }
    }

    // --- UserPtr bounds ---

    #[test]
    fn valid_user_range_is_accepted() {
        let p = UserPtr::<u8>::new(0x1000_0000_0000, 16).unwrap();
        assert_eq!(p.addr(), 0x1000_0000_0000);
        assert_eq!(p.count(), 16);
        assert_eq!(p.byte_len(), 16);
        assert!(!p.is_empty());
    }

    #[test]
    fn range_ending_exactly_at_user_space_end_is_accepted() {
        assert!(UserPtr::<u8>::new(USER_SPACE_END - 8, 8).is_ok());
    }

    #[test]
    fn range_crossing_user_space_end_is_rejected() {
        assert_eq!(
            UserPtr::<u8>::new(USER_SPACE_END - 8, 9).unwrap_err(),
            SyscallError::Fault
        );
    }

    #[test]
    fn kernel_half_address_is_rejected() {
        assert_eq!(
            UserPtr::<u8>::new(0xFFFF_8000_0000_0000, 1).unwrap_err(),
            SyscallError::Fault
        );
    }

    #[test]
    fn non_canonical_address_is_rejected() {
        assert_eq!(
            UserPtr::<u8>::new(USER_SPACE_END, 1).unwrap_err(),
            SyscallError::Fault
        );
    }

    // --- UserPtr overflow ---

    #[test]
    fn address_plus_length_overflow_is_rejected() {
        assert_eq!(
            UserPtr::<u8>::new(u64::MAX, 2).unwrap_err(),
            SyscallError::Fault
        );
    }

    #[test]
    fn element_count_times_size_overflow_is_rejected() {
        assert_eq!(
            UserPtr::<u64>::new(0x1000, u64::MAX / 4).unwrap_err(),
            SyscallError::Fault
        );
    }

    // --- UserPtr null / empty / alignment ---

    #[test]
    fn null_with_nonzero_length_is_rejected() {
        assert_eq!(UserPtr::<u8>::new(0, 1).unwrap_err(), SyscallError::Fault);
    }

    #[test]
    fn empty_range_is_accepted_even_at_null() {
        let p = UserPtr::<u8>::new(0, 0).unwrap();
        assert!(p.is_empty());
    }

    #[test]
    fn empty_range_at_user_space_end_is_rejected() {
        // USER_SPACE_END is the exclusive bound: it is not a user address,
        // even for a range that covers no bytes.
        assert_eq!(
            UserPtr::<u8>::new(USER_SPACE_END, 0).unwrap_err(),
            SyscallError::Fault
        );
    }

    #[test]
    fn empty_range_in_kernel_half_is_still_rejected() {
        assert_eq!(
            UserPtr::<u8>::new(0xFFFF_8000_0000_0000, 0).unwrap_err(),
            SyscallError::Fault
        );
    }

    #[test]
    fn misaligned_typed_pointer_is_rejected() {
        assert_eq!(
            UserPtr::<u64>::new(0x1001, 1).unwrap_err(),
            SyscallError::Fault
        );
    }

    #[test]
    fn aligned_typed_pointer_reports_byte_length() {
        let p = UserPtr::<u64>::new(0x1008, 3).unwrap();
        assert_eq!(p.byte_len(), 24);
    }

    // --- sys_log rules ---

    #[test]
    fn log_at_max_length_is_accepted() {
        assert!(validate_log_args(0x1000, LOG_MAX_LEN as u64).is_ok());
    }

    #[test]
    fn log_above_max_length_is_invalid() {
        assert_eq!(
            validate_log_args(0x1000, LOG_MAX_LEN as u64 + 1).unwrap_err(),
            SyscallError::Invalid
        );
    }

    #[test]
    fn log_length_is_checked_before_pointer() {
        // Both arguments are bad; the cheap length check must win.
        assert_eq!(
            validate_log_args(0xFFFF_8000_0000_0000, u64::MAX).unwrap_err(),
            SyscallError::Invalid
        );
    }

    #[test]
    fn log_with_bad_pointer_faults() {
        assert_eq!(
            validate_log_args(u64::MAX, 2).unwrap_err(),
            SyscallError::Fault
        );
    }

    #[test]
    fn log_text_accepts_utf8() {
        assert_eq!(validate_log_text("héllo".as_bytes()), Ok("héllo"));
    }

    #[test]
    fn log_text_rejects_invalid_utf8() {
        assert_eq!(
            validate_log_text(&[0xC3, 0x28]).unwrap_err(),
            SyscallError::Invalid
        );
    }
}
