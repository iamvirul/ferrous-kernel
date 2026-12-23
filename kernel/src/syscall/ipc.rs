//! IPC syscalls (ADR-0006 §6, ADR-0013 §4).
//!
//! As with the capability syscalls, the caller comes from the scheduler and
//! no endpoint id is ever returned. Arguments are checked in one order: the
//! handle and its rights, then the pointers, then the message. A caller
//! without authority learns nothing about the rest.

use ferrous_syscall::{SyscallError, SyscallResult, UserPtr};

use super::cap::{caller, errno, handle_arg};
use super::user_memory::{check_user_writable, copy_from_user, copy_to_user};
use crate::cap::{ObjectId, ObjectRef, ObjectType, Rights};
use crate::ipc::{self, IpcError, Message, MESSAGE_SIZE};

/// Map an IPC error to its syscall errno (ADR-0006 §6).
fn ipc_errno(error: IpcError) -> SyscallError {
    match error {
        IpcError::Closed => SyscallError::EndpointClosed,
        IpcError::NoCaller => SyscallError::NoProcess,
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
    let id = endpoint_arg(handle, Rights::CONTROL)?;
    ipc::close(id).map_err(ipc_errno)?;
    Ok(0)
}

/// `sys_ipc_send(endpoint, message) -> 0`: blocks until a receiver takes the
/// message. Needs `WRITE`.
///
/// # Safety
///
/// Same as [`super::dispatch`].
pub unsafe fn sys_ipc_send(endpoint: u64, message: u64) -> SyscallResult {
    let id = endpoint_arg(endpoint, Rights::WRITE)?;
    let message = checked_message(read_message(message)?)?;
    ipc::send(id, &message).map_err(ipc_errno)?;
    Ok(0)
}

/// `sys_ipc_receive(endpoint, buffer) -> 0`: blocks until a message arrives.
/// Needs `READ`.
///
/// # Safety
///
/// Same as [`super::dispatch`].
pub unsafe fn sys_ipc_receive(endpoint: u64, buffer: u64) -> SyscallResult {
    let id = endpoint_arg(endpoint, Rights::READ)?;
    let buffer = output_buffer(buffer)?;
    let message = ipc::receive(id).map_err(ipc_errno)?;
    copy_to_user(buffer, &message.to_bytes())?;
    Ok(0)
}

/// `sys_ipc_call(endpoint, message, reply) -> 0`: sends, then blocks until
/// the answer is in `reply`, which may be the same memory. Needs `WRITE`.
///
/// # Safety
///
/// Same as [`super::dispatch`].
pub unsafe fn sys_ipc_call(endpoint: u64, message: u64, reply: u64) -> SyscallResult {
    let id = endpoint_arg(endpoint, Rights::WRITE)?;
    let bytes = read_message(message)?;
    let reply = output_buffer(reply)?;
    let answer = ipc::call(id, &checked_message(bytes)?).map_err(ipc_errno)?;
    copy_to_user(reply, &answer.to_bytes())?;
    Ok(0)
}

/// `sys_ipc_reply(message) -> 0`: answers the call the task received last.
/// Takes no handle: the right came with the call (ADR-0013 §3).
///
/// # Safety
///
/// Same as [`super::dispatch`].
pub unsafe fn sys_ipc_reply(message: u64) -> SyscallResult {
    let message = checked_message(read_message(message)?)?;
    ipc::reply(&message).map_err(ipc_errno)?;
    Ok(0)
}

/// The endpoint `handle` names, if the caller holds it with `needed`.
fn endpoint_arg(handle: u64, needed: Rights) -> Result<ObjectId, SyscallError> {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    let object = process
        .capabilities()
        .check(handle, ObjectType::Endpoint, needed)
        .map_err(errno)?;
    match object {
        ObjectRef::Endpoint(id) => Ok(id),
        // `check` compared the type.
        _ => Err(SyscallError::Access),
    }
}

unsafe fn read_message(addr: u64) -> Result<[u8; MESSAGE_SIZE], SyscallError> {
    let mut bytes = [0; MESSAGE_SIZE];
    copy_from_user(&mut bytes, UserPtr::new(addr, MESSAGE_SIZE as u64)?)?;
    Ok(bytes)
}

/// Where to write a message, checked before anything is consumed: a bad
/// pointer must not cost the caller a message.
unsafe fn output_buffer(addr: u64) -> Result<UserPtr<u8>, SyscallError> {
    let buffer = UserPtr::new(addr, MESSAGE_SIZE as u64)?;
    check_user_writable(buffer)?;
    Ok(buffer)
}

fn checked_message(bytes: [u8; MESSAGE_SIZE]) -> Result<Message, SyscallError> {
    let message = Message::from_bytes(&bytes);
    message.validate().map_err(|_| SyscallError::Invalid)?;
    // Refused until they work, so no program relies on their being ignored
    // (ADR-0006 §3): capabilities in 2.4.4, buffers in 2.4.3.
    if message.cap_count != 0 || !message.buffer.is_null() {
        return Err(SyscallError::Invalid);
    }
    Ok(message)
}
