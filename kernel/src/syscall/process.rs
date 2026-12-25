//! Process syscalls (ADR-0003): exit, spawn and wait.

use alloc::vec::Vec;

use ferrous_syscall::{ExitStatus, SyscallError, SyscallResult, UserPtr};

use super::cap::{caller, errno, handle_arg, rights_arg};
use super::user_memory::copy_from_user;
use crate::cap::{ObjectRef, ObjectType, Rights};
use crate::task::program::{self, SpawnError, WaitError, MAX_IMAGE_SIZE};
use crate::task::ProcessId;

fn spawn_errno(error: SpawnError) -> SyscallError {
    match error {
        SpawnError::Image(_) => SyscallError::NotExecutable,
        SpawnError::OutOfMemory => SyscallError::NoMemory,
        SpawnError::TableFull => SyscallError::SystemCapsFull,
        SpawnError::Capability(error) => errno(error),
    }
}

/// `sys_exit(code)`: end the calling process. Never returns; the scheduler
/// runs the next task.
pub(super) fn sys_exit(code: i32) -> ! {
    log::info!(
        "sys_exit: process exited with code {code} ({} timer IRQs taken from ring 3)",
        crate::arch::x86_64::interrupts::user_mode_irqs()
    );
    program::end_current(ExitStatus::Exited(code))
}

/// `sys_process_spawn(frames, image, image_len, gift, gift_rights) ->
/// handle`: start the program in an ELF file.
///
/// `frames` must allow allocating memory (`FrameAllocator` with `WRITE`).
/// `gift` is lent to the child under the rules for sending a capability, or
/// is 0. Authority is checked before the image is looked at.
///
/// # Safety
///
/// Same as [`super::dispatch`].
pub unsafe fn sys_process_spawn(
    frames: u64,
    image: u64,
    image_len: u64,
    gift: u64,
    gift_rights: u64,
) -> SyscallResult {
    let frames = handle_arg(frames)?;
    let process = caller()?;
    let space = process.capabilities();
    space
        .check(frames, ObjectType::FrameAllocator, Rights::WRITE)
        .map_err(errno)?;
    let rights = rights_arg(gift_rights)?;
    if gift == 0 && !rights.is_empty() {
        return Err(SyscallError::Invalid);
    }
    let gift = match gift {
        0 => None,
        handle => Some(space.lend(handle_arg(handle)?, rights).map_err(errno)?),
    };
    let image = match read_image(image, image_len) {
        Ok(image) => image,
        Err(error) => {
            if let Some(gift) = gift {
                gift.release();
            }
            return Err(error);
        }
    };
    let child = program::spawn(&process, &image, gift).map_err(spawn_errno)?;
    Ok(child.raw())
}

/// Copy the image, so that what is checked is what is loaded.
unsafe fn read_image(address: u64, len: u64) -> Result<Vec<u8>, SyscallError> {
    if len == 0 || len > MAX_IMAGE_SIZE as u64 {
        return Err(SyscallError::Invalid);
    }
    let source = UserPtr::new(address, len)?;
    let mut image = Vec::new();
    image
        .try_reserve_exact(len as usize)
        .map_err(|_| SyscallError::NoMemory)?;
    image.resize(len as usize, 0);
    copy_from_user(&mut image, source)?;
    Ok(image)
}

/// `sys_process_wait(process) -> status`: blocks until the process has ended.
/// Needs `READ` on it. The status can be collected once.
pub fn sys_process_wait(process: u64) -> SyscallResult {
    let handle = handle_arg(process)?;
    let target = {
        let process = caller()?;
        let object = process
            .capabilities()
            .check(handle, ObjectType::Process, Rights::READ)
            .map_err(errno)?;
        let ObjectRef::Process(id) = object else {
            return Err(SyscallError::Access); // `check` compared the type
        };
        ProcessId::from_object_id(id)
    };
    match program::wait(target) {
        Ok(status) => Ok(status.to_raw()),
        Err(WaitError::Collected) => Err(SyscallError::NoProcess),
        Err(WaitError::Itself) => Err(SyscallError::Invalid),
    }
}
