//! IPC syscalls (ADR-0006 §6, ADR-0013 §4, ADR-0014 §5, ADR-0015 §4,
//! ADR-0019 §1).
//!
//! As with the capability syscalls, the caller comes from the scheduler and
//! no endpoint id is ever returned. Arguments are checked in one order: the
//! handle and its rights, then the pointers, then the message. A caller
//! without authority learns nothing about the rest.

use ferrous_syscall::{
    SyscallError, SyscallResult, UserPtr, IPC_ACCEPT_BUFFER, IPC_ACCEPT_CAPS, IPC_TIMEOUT,
};

use super::cap::{caller, errno, handle_arg};
use super::user_memory::{check_user_writable, copy_from_user, copy_to_user};
use crate::cap::{ObjectRef, ObjectType, Rights};
use crate::ipc::{
    self, buffer, Accept, BufferError, IpcError, Message, Timeout, Via, MESSAGE_SIZE,
};

/// Map an IPC error to its syscall errno (ADR-0006 §6).
pub(crate) fn ipc_errno(error: IpcError) -> SyscallError {
    match error {
        IpcError::Closed => SyscallError::EndpointClosed,
        IpcError::NoCaller => SyscallError::NoProcess,
        IpcError::TimedOut => SyscallError::TimedOut,
        IpcError::TableFull => SyscallError::SystemCapsFull,
        IpcError::Capability(error) => errno(error),
        IpcError::Buffer(error) => match error {
            BufferError::NotOwner => SyscallError::BadHandle,
            BufferError::BadRange => SyscallError::Invalid,
            BufferError::NoAuthority => SyscallError::Access,
            BufferError::OutOfMemory => SyscallError::NoMemory,
            BufferError::TableFull => SyscallError::SystemCapsFull,
            BufferError::ReceiverGone => SyscallError::Fault,
        },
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
    let via = endpoint_arg(handle, Rights::CONTROL)?;
    ipc::close(via.endpoint()).map_err(ipc_errno)?;
    Ok(0)
}

/// `sys_ipc_send(endpoint, message, flags, timeout) -> 0`: blocks until a
/// receiver takes the message. Needs `WRITE`.
///
/// # Safety
///
/// Same as [`super::dispatch`].
pub unsafe fn sys_ipc_send(endpoint: u64, message: u64, flags: u64, timeout: u64) -> SyscallResult {
    let via = endpoint_arg(endpoint, Rights::WRITE)?;
    let bytes = read_message(message)?;
    let (accept, timeout) = flags_arg(flags, timeout)?;
    if accept != Accept::NOTHING {
        return Err(SyscallError::Invalid); // nothing comes back
    }
    let message = checked_message(bytes)?;
    ipc::send_within(via, &message, timeout).map_err(ipc_errno)?;
    Ok(0)
}

/// `sys_ipc_receive(endpoint, message, flags, timeout) -> 0`: blocks until a
/// message arrives. Needs `READ`.
///
/// # Safety
///
/// Same as [`super::dispatch`].
pub unsafe fn sys_ipc_receive(
    endpoint: u64,
    message: u64,
    flags: u64,
    timeout: u64,
) -> SyscallResult {
    let via = endpoint_arg(endpoint, Rights::READ)?;
    let output = output_message(message)?;
    let (accept, timeout) = flags_arg(flags, timeout)?;
    // SAFETY: still on this syscall's path, with the caller's CR3.
    let ready = || unsafe { check_user_writable(output) }.is_ok();
    let received = ipc::receive_with(via, accept, timeout, ready).map_err(ipc_errno)?;
    copy_to_user(output, &received.to_bytes())?;
    Ok(0)
}

/// `sys_ipc_call(endpoint, message, reply, flags, timeout) -> 0`: sends, then
/// blocks until the answer is in `reply`, which may be the same memory. Needs
/// `WRITE`.
///
/// # Safety
///
/// Same as [`super::dispatch`].
pub unsafe fn sys_ipc_call(
    endpoint: u64,
    message: u64,
    reply: u64,
    flags: u64,
    timeout: u64,
) -> SyscallResult {
    let via = endpoint_arg(endpoint, Rights::WRITE)?;
    let bytes = read_message(message)?;
    let output = output_message(reply)?;
    let (accept, timeout) = flags_arg(flags, timeout)?;
    let message = checked_message(bytes)?;
    // SAFETY: still on this syscall's path, with the caller's CR3.
    let ready = || unsafe { check_user_writable(output) }.is_ok();
    let answer = ipc::call_with(via, &message, accept, timeout, ready).map_err(ipc_errno)?;
    copy_to_user(output, &answer.to_bytes())?;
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

/// `sys_buffer_create(frames, len) -> handle`: a zeroed message buffer.
/// `frames` must allow allocating memory (`FrameAllocator` with `WRITE`).
pub fn sys_buffer_create(frames: u64, len: u64) -> SyscallResult {
    let frames = handle_arg(frames)?;
    let process = caller()?;
    let space = process.capabilities();
    let authority = space
        .check_entry(frames, ObjectType::FrameAllocator, Rights::WRITE)
        .map_err(errno)?;
    let handle = buffer::create(space, authority.node(), len).map_err(ipc_errno)?;
    Ok(handle.raw())
}

/// `sys_buffer_address(handle) -> address` of a buffer the caller owns.
pub fn sys_buffer_address(handle: u64) -> SyscallResult {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    buffer::address(process.capabilities(), handle).map_err(ipc_errno)
}

/// `sys_buffer_release(handle) -> 0`: unmap and free a buffer the caller
/// owns, whether it created or received it.
pub fn sys_buffer_release(handle: u64) -> SyscallResult {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    buffer::release(process.capabilities(), handle).map_err(ipc_errno)?;
    Ok(0)
}

/// The endpoint `handle` names, if the caller holds it with `needed`.
pub(crate) fn endpoint_arg(handle: u64, needed: Rights) -> Result<Via, SyscallError> {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    let entry = process
        .capabilities()
        .check_entry(handle, ObjectType::Endpoint, needed)
        .map_err(errno)?;
    match entry.capability().object() {
        ObjectRef::Endpoint(id) => Ok(Via::capability(id, &entry)),
        // `check_entry` compared the type.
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
unsafe fn output_message(addr: u64) -> Result<UserPtr<u8>, SyscallError> {
    let buffer = UserPtr::new(addr, MESSAGE_SIZE as u64)?;
    check_user_writable(buffer)?;
    Ok(buffer)
}

fn checked_message(bytes: [u8; MESSAGE_SIZE]) -> Result<Message, SyscallError> {
    let message = Message::from_bytes(&bytes);
    message.validate().map_err(|_| SyscallError::Invalid)?;
    Ok(message)
}

/// Decode `flags`, and `timeout`, in milliseconds, if they say that there is
/// one. Unknown bits are refused.
fn flags_arg(flags: u64, timeout: u64) -> Result<(Accept, Timeout), SyscallError> {
    if flags & !(IPC_ACCEPT_BUFFER | IPC_ACCEPT_CAPS | IPC_TIMEOUT) != 0 {
        return Err(SyscallError::Invalid);
    }
    let accept = Accept {
        buffer: flags & IPC_ACCEPT_BUFFER != 0,
        caps: flags & IPC_ACCEPT_CAPS != 0,
    };
    let timeout = if flags & IPC_TIMEOUT != 0 {
        Timeout::millis(timeout)
    } else {
        Timeout::NEVER
    };
    Ok((accept, timeout))
}
