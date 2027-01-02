//! Syscalls for hardware access (ADR-0016, ADR-0017, ADR-0018). Passing hardware on and taking it
//! back need none of their own: that is what messages, `sys_cap_revoke` and
//! `sys_cap_remove` do with every capability.

use ferrous_syscall::{SyscallError, SyscallResult};

use super::cap::{caller, errno, handle_arg, rights_arg};
use crate::io::devices::{self, OpenError};
use crate::io::{self, IoError};
use crate::ipc::interrupts::{self, BindError};

fn io_errno(error: IoError) -> SyscallError {
    match error {
        IoError::Capability(error) => errno(error),
        IoError::TooLarge => SyscallError::Invalid,
        IoError::TooManyPortRanges => SyscallError::TooManyCaps,
        IoError::TableFull => SyscallError::SystemCapsFull,
        IoError::OutOfMemory => SyscallError::NoMemory,
    }
}

/// `sys_cap_derive_part(handle, rights, skip, count) -> new handle` in the
/// caller's table: `count` of the ports or pages, leaving out the first `skip`.
pub fn sys_cap_derive_part(handle: u64, rights: u64, skip: u64, count: u64) -> SyscallResult {
    let (handle, rights) = (handle_arg(handle)?, rights_arg(rights)?);
    let process = caller()?;
    let part = process
        .capabilities()
        .derive_part(handle, rights, skip, count)
        .map_err(errno)?;
    Ok(part.raw())
}

/// `sys_io_attach(handle) -> first port or address`.
pub fn sys_io_attach(handle: u64) -> SyscallResult {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    io::attach(&process, handle).map_err(io_errno)
}

/// `sys_device_open(devices, kind) -> handle`: a capability to the registers or the
/// interrupt of this kind, derived from the authority `devices`, which is
/// checked before `kind` is.
pub fn sys_device_open(authority: u64, kind: u64) -> SyscallResult {
    let authority = handle_arg(authority)?;
    let process = caller()?;
    match devices::open(process.capabilities(), authority, kind) {
        Ok(device) => Ok(device.raw()),
        Err(OpenError::NotFound) => Err(SyscallError::NoDevice),
        Err(OpenError::UnknownKind) => Err(SyscallError::Invalid),
        Err(OpenError::Capability(error)) => Err(errno(error)),
    }
}

/// `sys_interrupt_bind(interrupt, endpoint) -> 0`: send the interrupt to the
/// endpoint from now on.
pub fn sys_interrupt_bind(interrupt: u64, endpoint: u64) -> SyscallResult {
    let (interrupt, endpoint) = (handle_arg(interrupt)?, handle_arg(endpoint)?);
    let process = caller()?;
    match interrupts::bind(&process, interrupt, endpoint) {
        Ok(()) => Ok(0),
        Err(BindError::Capability(error)) => Err(errno(error)),
        Err(BindError::Closed) => Err(SyscallError::EndpointClosed),
        Err(BindError::NoBadge) => Err(SyscallError::Invalid),
        Err(BindError::InUse) => Err(SyscallError::Busy),
    }
}

/// `sys_interrupt_acknowledge(interrupt) -> 0`: let the next one come.
pub fn sys_interrupt_acknowledge(interrupt: u64) -> SyscallResult {
    let interrupt = handle_arg(interrupt)?;
    let process = caller()?;
    match interrupts::acknowledge(&process, interrupt) {
        Ok(true) => Ok(0),
        Ok(false) => Err(SyscallError::NoProcess),
        Err(error) => Err(errno(error)),
    }
}
