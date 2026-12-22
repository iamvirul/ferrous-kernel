//! IPC syscalls (Phase 2.4.1, ADR-0006 §6).
//!
//! As with the capability syscalls, the handle is validated first, the
//! caller comes from the scheduler, and no endpoint id is ever returned.

use ferrous_syscall::{SyscallError, SyscallResult};

use super::cap::{caller, errno, handle_arg};
use crate::cap::{ObjectRef, ObjectType, Rights};
use crate::ipc::{self, IpcError};

/// Map an IPC error to its syscall errno (ADR-0006 §6).
fn ipc_errno(error: IpcError) -> SyscallError {
    match error {
        IpcError::Closed => SyscallError::EndpointClosed,
        IpcError::TableFull => SyscallError::SystemCapsFull,
        IpcError::Capability(error) => errno(error),
    }
}

/// `sys_endpoint_create(factory) -> handle`: a new endpoint, held with every
/// right. `factory` must allow creating endpoints (`EndpointFactory` with
/// `WRITE`).
pub fn sys_endpoint_create(factory: u64) -> SyscallResult {
    let factory = handle_arg(factory)?;
    let process = caller()?;
    let space = process.capabilities();
    space
        .check(factory, ObjectType::EndpointFactory, Rights::WRITE)
        .map_err(errno)?;
    let handle = ipc::create_endpoint(space).map_err(ipc_errno)?;
    Ok(handle.raw())
}

/// `sys_endpoint_close(handle) -> 0`: close the endpoint for everyone. Needs
/// `CONTROL`, so a client that may only send cannot shut a service down.
/// Closing one that is already closed is `EPIPE`.
pub fn sys_endpoint_close(handle: u64) -> SyscallResult {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    let object = process
        .capabilities()
        .check(handle, ObjectType::Endpoint, Rights::CONTROL)
        .map_err(errno)?;
    let ObjectRef::Endpoint(id) = object else {
        // `check` compared the type.
        return Err(SyscallError::Access);
    };
    ipc::close(id).map_err(ipc_errno)?;
    Ok(0)
}
