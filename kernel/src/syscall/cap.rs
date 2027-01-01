//! Capability syscalls (ADR-0011, ADR-0015).
//!
//! Every handler validates its register arguments first: handle encoding,
//! rights width, and reserved rights bits. It then derives the caller from
//! the scheduler ([`registry::current`]), never from user input. A task
//! whose owner is not a registered process holds no capabilities, so its
//! capability syscalls fail with `EBADF`.
//!
//! A revoked handle is `EBADF` for every syscall here, `remove` included, and
//! its slot is reclaimed by that call (ADR-0011 §5).
//!
//! No handler allocates, takes a user pointer, or returns a kernel object
//! identity. `cap_info` returns only the object type and rights.

use core::num::NonZeroU64;

use ferrous_syscall::{decode_rights_arg, pack_cap_info, SyscallError, SyscallResult};

use crate::arch::x86_64::cpu::disable_interrupts;
use crate::cap::{self, CapError, CapHandle, ObjectType, Rights};
use crate::task::{registry, ProcessId};
use crate::{io, ipc};

/// Map a capability error to its syscall errno (ADR-0011 §2).
///
/// Every "not a live capability of yours" case collapses to `EBADF`, so
/// user space cannot tell stale from revoked from empty. The kernel keeps
/// the exact error in its denial counters and `cap.denied` events.
pub fn errno(error: CapError) -> SyscallError {
    match error {
        CapError::InvalidHandle
        | CapError::Null
        | CapError::NullSlot
        | CapError::EmptySlot
        | CapError::StaleHandle
        | CapError::Revoked => SyscallError::BadHandle,
        CapError::WrongType | CapError::InsufficientRights | CapError::AlreadyBadged => {
            SyscallError::Access
        }
        CapError::InvalidRights | CapError::OutOfRange => SyscallError::Invalid,
        CapError::TableFull | CapError::ReceiveQuotaFull => SyscallError::TooManyCaps,
        CapError::TreeFull => SyscallError::SystemCapsFull,
        CapError::ObjectGone => SyscallError::NoProcess,
    }
}

pub(super) fn handle_arg(raw: u64) -> Result<CapHandle, SyscallError> {
    CapHandle::from_raw(raw).map_err(errno)
}

/// Reject upper-half bits (`EINVAL`) and reserved rights bits (`EINVAL`);
/// never mask them.
pub(super) fn rights_arg(raw: u64) -> Result<Rights, SyscallError> {
    Rights::from_bits(decode_rights_arg(raw)?).map_err(errno)
}

pub(super) fn caller() -> Result<alloc::sync::Arc<crate::task::Process>, SyscallError> {
    registry::current().ok_or(SyscallError::BadHandle)
}

/// Authorize `sys_log`: `handle` must name a [`ObjectType::DebugLog`]
/// capability of the caller with [`Rights::WRITE`] (ADR-0012 §6).
///
/// # Errors
///
/// `EBADF` if it is not a live capability of the caller, `EACCES` for the
/// wrong type or a missing right.
pub fn authorize_log(handle: u64) -> Result<(), SyscallError> {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    process
        .capabilities()
        .check(handle, ObjectType::DebugLog, Rights::WRITE)
        .map_err(errno)?;
    Ok(())
}

/// `sys_cap_info(handle) -> (type << 32) | rights`.
pub fn sys_cap_info(handle: u64) -> SyscallResult {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    let cap = process.capabilities().lookup(handle).map_err(errno)?;
    Ok(pack_cap_info(
        cap.object_type().as_u8(),
        cap.rights().bits(),
    ))
}

/// `sys_cap_derive(handle, rights) -> new handle` in the caller's table.
pub fn sys_cap_derive(handle: u64, rights: u64) -> SyscallResult {
    let (handle, rights) = (handle_arg(handle)?, rights_arg(rights)?);
    let process = caller()?;
    let child = process
        .capabilities()
        .derive(handle, rights)
        .map_err(errno)?;
    Ok(child.raw())
}

/// `sys_cap_derive_endpoint(endpoint, rights, badge) -> new handle` in the
/// caller's table. Needs `READ` on `endpoint`, and that it has no badge yet
/// (ADR-0015 §1). Badge 0 means none, so it is `EINVAL`.
pub fn sys_cap_derive_endpoint(endpoint: u64, rights: u64, badge: u64) -> SyscallResult {
    let (handle, rights) = (handle_arg(endpoint)?, rights_arg(rights)?);
    let badge = NonZeroU64::new(badge).ok_or(SyscallError::Invalid)?;
    let process = caller()?;
    let child = process
        .capabilities()
        .derive_badged(handle, rights, badge)
        .map_err(errno)?;
    Ok(child.raw())
}

/// `sys_cap_delegate(handle, target_pid, rights) -> handle in the target's
/// table`. Needs `GRANT` on `handle`. An unknown pid is `ESRCH`.
///
/// The source handle is checked before the target is resolved, so a revoked
/// source is `EBADF` (and reclaimed) whatever the pid (ADR-0011 §5).
pub fn sys_cap_delegate(handle: u64, target_pid: u64, rights: u64) -> SyscallResult {
    let (handle, rights) = (handle_arg(handle)?, rights_arg(rights)?);
    let process = caller()?;
    process.capabilities().lookup(handle).map_err(errno)?;
    let target = registry::lookup(ProcessId::new(target_pid)).ok_or(SyscallError::NoProcess)?;
    let copy = cap::delegate(
        process.capabilities(),
        handle,
        target.capabilities(),
        rights,
    )
    .map_err(errno)?;
    Ok(copy.raw())
}

/// `sys_cap_revoke(handle) -> capabilities revoked` (the subtree size).
///
/// A task that is waiting in IPC with one of them stops waiting, with
/// `EBADF` (ADR-0015 §6). Hardware that is in use with one of them can no
/// longer be reached when this returns (ADR-0016 §4).
pub fn sys_cap_revoke(handle: u64) -> SyscallResult {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    // One scope, so that no message is exchanged with a revoked capability
    // before the waits end, and no driver runs before its access does. System
    // calls have interrupts off anyway.
    let _scope = disable_interrupts();
    let count = process.capabilities().revoke(handle).map_err(errno)?;
    ipc::end_revoked_waits();
    io::detach_revoked();
    Ok(count as u64)
}

/// `sys_cap_remove(handle) -> 0`: delete the caller's copy; descendants
/// survive. A revoked handle is `EBADF` (and reclaimed), like everywhere
/// else, so the result does not depend on call order (ADR-0011 §5). Hardware
/// that the caller uses with it is detached (ADR-0016 §4).
pub fn sys_cap_remove(handle: u64) -> SyscallResult {
    let handle = handle_arg(handle)?;
    let process = caller()?;
    let space = process.capabilities();
    let _scope = disable_interrupts();
    space.lookup(handle).map_err(errno)?;
    space.remove(handle).map_err(errno)?;
    io::detach_revoked();
    Ok(0)
}
