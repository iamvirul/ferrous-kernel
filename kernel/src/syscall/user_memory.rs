//! Copying data across the user/kernel boundary (ADR-0007).
//!
//! The only audited path by which the kernel reads and writes user memory.
//! Every access is preceded by a page-table walk proving that each page of
//! the range is present, user-accessible and, for a write, writable. The
//! kernel therefore never faults on a user pointer and never touches memory
//! on a user's behalf that the user could not touch itself.

use ferrous_syscall::{SyscallError, UserPtr};

use crate::memory::address_space::{active_pml4_phys, is_user_readable_in, is_user_writable_in};
use crate::memory::frame_allocator::PAGE_SIZE;
use crate::memory::paging::VirtualAddress;

/// Copy `src.byte_len()` bytes from user memory into the front of `dst`.
///
/// # Errors
///
/// - [`SyscallError::Invalid`] if `dst` is shorter than the source range
///   (a kernel caller bug, reported instead of truncating silently).
/// - [`SyscallError::Fault`] if any page of the range is unmapped or not
///   user-accessible in the active address space. Nothing is copied.
///
/// # Safety
///
/// - CR3 must hold the calling process's address space. True for the whole
///   syscall path: a syscall that blocks switches away, and resumes with its
///   own CR3 (ADR-0013 §5).
/// - Single-threaded with interrupts disabled (SYSCALL masks IF), so the
///   mappings cannot change between the check and the copy.
/// - Identity mapping (VA == PA) must hold for page-table frames.
pub unsafe fn copy_from_user(dst: &mut [u8], src: UserPtr<u8>) -> Result<(), SyscallError> {
    let len = src.byte_len();
    let dst = dst.get_mut(..len).ok_or(SyscallError::Invalid)?;
    if src.is_empty() {
        return Ok(());
    }

    ensure_pages(src, is_user_readable_in)?;

    // SAFETY:
    // - `ensure_pages` proved every page in [addr, addr + len) is
    //   PRESENT | USER at all levels of the active page tables, so the reads
    //   cannot fault and touch only memory the caller can already read.
    // - `UserPtr::new` proved the range does not overflow and lies below
    //   USER_SPACE_END, so it cannot alias kernel memory or `dst` (a kernel
    //   stack buffer, which is supervisor-only and was rejected above).
    // - Interrupts are disabled and the kernel is single-threaded, so no
    //   mapping changes between the walk and the copy.
    // - SMAP is not enabled; when it is, this copy must be bracketed by
    //   `stac` / `clac`.
    core::ptr::copy_nonoverlapping(src.addr() as *const u8, dst.as_mut_ptr(), len);
    Ok(())
}

/// Check that all of `dst` can be written, without writing. Lets a syscall
/// refuse a bad output buffer before it consumes anything.
///
/// # Errors
///
/// [`SyscallError::Fault`] if any page of the range is unmapped, not
/// user-accessible or read-only in the active address space.
///
/// # Safety
///
/// Same as [`copy_from_user`].
pub unsafe fn check_user_writable(dst: UserPtr<u8>) -> Result<(), SyscallError> {
    if dst.is_empty() {
        return Ok(());
    }
    ensure_pages(dst, is_user_writable_in)
}

/// Copy all of `src` to user memory at `dst`.
///
/// # Errors
///
/// - [`SyscallError::Invalid`] if the lengths differ (a kernel caller bug).
/// - [`SyscallError::Fault`] as for [`check_user_writable`]. Nothing is
///   copied.
///
/// # Safety
///
/// Same as [`copy_from_user`].
pub unsafe fn copy_to_user(dst: UserPtr<u8>, src: &[u8]) -> Result<(), SyscallError> {
    if dst.byte_len() != src.len() {
        return Err(SyscallError::Invalid);
    }
    check_user_writable(dst)?;

    // SAFETY:
    // - `check_user_writable` proved every page of the range is PRESENT |
    //   USER | WRITABLE at all levels of the active page tables, so the
    //   write cannot fault and touches only memory the caller can write.
    // - `UserPtr::new` proved the range does not overflow and lies below
    //   USER_SPACE_END, so it cannot alias `src`, which is kernel memory.
    // - Interrupts are disabled and the kernel is single-threaded, so no
    //   mapping changes between the walk and the copy.
    // - SMAP: as in `copy_from_user`.
    core::ptr::copy_nonoverlapping(src.as_ptr(), dst.addr() as *mut u8, src.len());
    Ok(())
}

/// Verify that every page overlapping `range` passes `allowed`, a walk of
/// the active page tables.
///
/// `range` must not be empty. `UserPtr::new` validated it (no overflow, below
/// `USER_SPACE_END`), which also makes every address canonical. The loop
/// runs once per page, so its bound is `len / PAGE_SIZE + 2`, which is
/// bounded by the caller's own length cap.
///
/// # Safety
///
/// Same as [`copy_from_user`].
unsafe fn ensure_pages(
    range: UserPtr<u8>,
    allowed: unsafe fn(u64, VirtualAddress) -> bool,
) -> Result<(), SyscallError> {
    let pml4 = active_pml4_phys();
    let last = range.addr() + (range.byte_len() as u64 - 1);
    let mut page = range.addr() & !(PAGE_SIZE - 1);
    while page <= last {
        let virt = VirtualAddress::try_new(page).ok_or(SyscallError::Fault)?;
        if !allowed(pml4, virt) {
            return Err(SyscallError::Fault);
        }
        page += PAGE_SIZE;
    }
    Ok(())
}
