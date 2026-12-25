//! Kernel heap allocator (Phase 1.3.5).
//!
//! [`KernelHeap`] is the binary's `#[global_allocator]`: a first-fit linked
//! list (`linked_list_allocator`) over a buffer that the boot code provides.
//!
//! # Interrupts
//!
//! The heap is behind an [`IrqSpinLock`]. A plain spinlock would deadlock: the
//! timer could take the CPU from a kernel task in the middle of an allocation,
//! and a system call that then allocates, with interrupts off, would wait
//! forever for a lock whose holder cannot run.
//!
//! # Running out
//!
//! `Vec`, `Box` and `Arc` panic if there is no memory, which is right where the
//! kernel cannot go on. Where a program can bring it about, it has to be an
//! error: use `try_reserve_exact`, or ask [`has_room`] first.
//!
//! # Initialisation
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOCATOR: KernelHeap = KernelHeap;
//!
//! // Once, before any use:
//! unsafe { heap::init(heap_start, heap_size) };
//! ```
//!
//! # Future work
//!
//! | Phase | Planned change |
//! |-------|----------------|
//! | 3     | Per-CPU slab caches for common sizes (8 B – 4 KiB) |
//! | 4     | NUMA-aware allocation; zone-based frame reservations |
//! | 5+    | Kernel-object allocator integrated with the capability system |

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;

use linked_list_allocator::Heap;

use crate::sync::IrqSpinLock;

/// Empty, so that every allocation fails, until [`init`].
static HEAP: IrqSpinLock<Heap> = IrqSpinLock::new(Heap::empty());

/// The kernel's global allocator. A name for the one heap there is.
pub struct KernelHeap;

/// Give the heap its memory.
///
/// # Safety
///
/// - Called once, before any allocation.
/// - `start .. start + size` must be valid, writable, used by nothing else, and
///   stay so for as long as the kernel runs.
pub unsafe fn init(start: *mut u8, size: usize) {
    HEAP.lock().init(start, size);
}

/// Bytes that are free, though not necessarily in one piece.
pub fn free_bytes() -> usize {
    HEAP.lock().free()
}

/// Size of the heap in bytes.
pub fn total_bytes() -> usize {
    HEAP.lock().size()
}

/// Whether an allocation of `layout` would succeed. It still does when it is
/// made, as long as interrupts stay off in between. (One CPU only.)
///
/// This asks the heap itself. Allocating and freeing through `alloc::alloc`
/// would not do: the compiler may leave such a pair out, and take it that the
/// allocation succeeded.
pub fn has_room(layout: Layout) -> bool {
    let mut heap = HEAP.lock();
    match heap.allocate_first_fit(layout) {
        Ok(block) => {
            // SAFETY: just allocated with this layout, and used by nothing.
            unsafe { heap.deallocate(block, layout) };
            true
        }
        Err(()) => false,
    }
}

// SAFETY: `linked_list_allocator` returns blocks that fit the layout, inside
// the memory given to `init`, and never overlapping. The lock makes every
// operation exclusive. `alloc` returns null if there is no room.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        HEAP.lock()
            .allocate_first_fit(layout)
            .map_or(core::ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        // SAFETY: the caller passes a block from `alloc` with its layout, once.
        // Such a block is not null.
        HEAP.lock()
            .deallocate(NonNull::new_unchecked(block), layout);
    }
}
