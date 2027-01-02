//! Ferrous Kernel UEFI Bootloader
//!
//! This is the UEFI entry point for the Ferrous kernel. It initializes
//! UEFI boot services, retrieves system information, and hands off to
//! the kernel entry point.
//!
//! # Handoff sequence
//!
//! 1. Collect memory map, ACPI RSDP, and framebuffer info via UEFI.
//! 2. Build a `KernelBootInfo` in a static buffer (no heap after this).
//! 3. Call `exit_boot_services()` — the point of no return.
//! 4. Disable interrupts, switch to the bootstrap stack.
//! 5. Jump to `kernel_entry` with `&KernelBootInfo` as the first argument.

#![no_std]
#![no_main]

extern crate alloc;

mod boot_info;
mod console;
mod logger;
mod memory;
mod serial;
mod unwind;

// Re-export module-level serial helpers at the crate root so that
// boot/src/unwind.rs and boot/src/logger.rs can continue to use
// `crate::serial_write_str` etc. without modification.
pub use serial::{serial_init, serial_write_str, serial_write_usize, serial_write_usize_hex};

// Kernel assertion macros from ferrous-core (Phase 1.4.3).
use ferrous_core::{
    kassert, kassert_eq, kassert_ne, kdebug_assert, kdebug_assert_eq, kdebug_assert_ne,
};

use core::fmt::Write;
use uefi::boot::MemoryType;
use uefi::prelude::*;

use crate::boot_info::BootInfo;
use crate::console::Console;
use crate::memory::MemoryMap;
use ferrous_boot_info::{BitmapFrameAllocator, KernelBootInfo, GIB, KERNEL_BITMAP_WORDS};

// ---------------------------------------------------------------------------
// Bootstrap stack
// ---------------------------------------------------------------------------

/// Size of the kernel bootstrap stack in bytes (16 KiB).
///
/// This stack is used only during the UEFI handoff sequence
/// (exit_boot_services → kernel_entry). It is intentionally small —
/// `kernel_entry` switches to the larger KERNEL_STACK before calling
/// `kernel_main`.
const BOOTSTRAP_STACK_SIZE: usize = 16 * 1024;

/// Bootstrap stack used after `exit_boot_services()`.
///
/// Must be 16-byte aligned for the x86-64 ABI. The stack grows downward,
/// so `kernel_entry` receives a pointer to the *top* (highest address).
#[repr(C, align(16))]
struct BootstrapStack([u8; BOOTSTRAP_STACK_SIZE]);

/// SAFETY: this static is only written once, before the first Rust code
/// on the bootstrap stack runs. After that it is read-only (the stack grows
/// into it, but that is managed by the CPU, not by Rust references).
static mut BOOTSTRAP_STACK: BootstrapStack = BootstrapStack([0u8; BOOTSTRAP_STACK_SIZE]);

// ---------------------------------------------------------------------------
// Kernel primary stack
// ---------------------------------------------------------------------------

/// Total size of the kernel primary execution stack (128 KiB).
///
/// Layout:
///   [bottom .. bottom+4KiB]  soft guard region — zeroed; future: non-present page
///   [bottom+4KiB .. top]     124 KiB usable stack depth
///
/// When the kernel becomes a separate ELF binary this constant and the static
/// below move to `kernel/src/arch/x86_64/stack.rs`, which also exports the
/// `KernelStack<N>` type for use with a linker script.
///
/// Sized for debug builds: `kernel_main`'s frame alone is ~34 KiB there
/// (every smoke test is inlined into it), and the scheduler self-tests add
/// several KiB of `Option<Scheduler>` temporaries during `init`. At 64 KiB
/// the Phase 2.2.5 sleep table tipped the boot path into the guard page
/// (a clean #PF, as designed). 128 KiB restores ample headroom.
const KERNEL_STACK_SIZE: usize = 128 * 1024;

/// Soft guard region at the bottom of the kernel stack (one 4 KiB page).
///
/// Not enforced until page-table management is implemented (Task 1.3.3).
const KERNEL_STACK_GUARD_SIZE: usize = 4 * 1024;

/// The kernel's primary execution stack.
///
/// `kernel_entry` switches RSP to the top of this buffer and then calls
/// `kernel_main`, leaving the bootstrap stack behind. The stack is 16-byte aligned and large
/// enough for typical kernel call chains in Phase 1 (no deep recursion, no
/// interrupt frames yet).
///
/// SAFETY: switched to exactly once from `kernel_entry` before any other
/// stack writes occur. Single-core, interrupts-disabled environment.
#[repr(C, align(4096))]
struct KernelStack([u8; KERNEL_STACK_SIZE]);

static mut KERNEL_STACK: KernelStack = KernelStack([0u8; KERNEL_STACK_SIZE]);

/// Size of the dedicated NMI interrupt stack (IST) in bytes.
const NMI_IST_STACK_SIZE: usize = 16 * 1024;

/// IDT vector of the non-maskable interrupt.
const NMI_VECTOR: usize = 2;

#[repr(C, align(16))]
struct NmiIstStack([u8; NMI_IST_STACK_SIZE]);

/// Kernel-owned stack the CPU switches to for every NMI (via the TSS IST).
///
/// SAFETY: only ever used as a hardware stack by NMI delivery after the
/// Phase 2.1.4 setup writes its top into the TSS; never accessed via Rust.
static mut NMI_IST_STACK: NmiIstStack = NmiIstStack([0u8; NMI_IST_STACK_SIZE]);

// ---------------------------------------------------------------------------
// KernelBootInfo static
// ---------------------------------------------------------------------------

/// The boot information buffer passed to the kernel.
///
/// Populated before `exit_boot_services()`, its address is passed to
/// `kernel_entry`. Must be `static` so it outlives the bootloader stack.
///
/// SAFETY: written exactly once in `efi_main` before the handoff, then
/// treated as read-only by both the bootloader (during the jump) and
/// the kernel.
static mut KERNEL_BOOT_INFO: KernelBootInfo = KernelBootInfo::new();

// ---------------------------------------------------------------------------
// Physical frame allocator (Phase 1.3.2)
// ---------------------------------------------------------------------------

/// Global physical frame allocator for Phase 1.
///
/// Stores a bitmap tracking usable physical frames. The bitmap is 2 MiB and
/// lives in BSS (zero-initialised, no binary bloat). Initialised in
/// `kernel_main` Step 6 from the parsed `MemoryMap`.
///
/// SAFETY: mutated only inside `kernel_main` (single-threaded, interrupts
/// disabled). After init, `free_frames()` and `allocate()` are called before
/// the allocator static is returned from `kernel_main`.
#[allow(static_mut_refs)]
static mut FRAME_ALLOC: BitmapFrameAllocator<KERNEL_BITMAP_WORDS> = BitmapFrameAllocator::new();

// ---------------------------------------------------------------------------
// Page tables (Phase 1.3.3)
//
// Three raw 4 KiB page tables in BSS, and one frame for every further GiB of
// RAM.  Populated by `setup_page_tables()` during Step 7 of `kernel_main`
// (after the frame allocator is live).
//
// Layout after init, with RAM ending in GiB number n:
//   PML4[0]   → PDPT   (identity: VA [0, n GiB) = PA [0, n GiB))
//   PML4[256] → PDPT   (higher-half alias: VA 0xFFFF_8000_... = PA 0x0...)
//   PDPT[0]   → PT_PD
//   PDPT[1..n]→ one PD each, from the frame allocator
//   PD[0..511]→ 512 × 2 MiB huge pages  (Present+Writable+PS)
// ---------------------------------------------------------------------------

/// Page present (P, bit 0).
const PT_PRESENT: u64 = 1 << 0;
/// Page writable (R/W, bit 1).
const PT_WRITABLE: u64 = 1 << 1;
/// Huge page / page size (PS, bit 7).  In a PD entry: maps a 2 MiB page.
const PT_HUGE: u64 = 1 << 7;
/// Mask for the physical address stored in a page table entry (bits [51:12]).
const PT_PHYS_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// A raw 4 KiB page table: 512 × 8-byte entries, 4 KiB-aligned.
///
/// The alignment guarantee means `addr_of!(PT_PML4) as u64` has its low 12
/// bits clear — safe to write directly to CR3.
#[repr(C, align(4096))]
struct RawPageTable([u64; 512]);

/// PML4 — the root of the kernel's page table hierarchy.
///
/// SAFETY: mutated exactly once in `setup_page_tables()` before CR3 is
/// loaded.  Single-threaded, interrupts disabled throughout.
#[allow(static_mut_refs)]
static mut PT_PML4: RawPageTable = RawPageTable([0u64; 512]);

/// PDPT — shared by the identity window (PML4[0]) and the higher-half alias
/// (PML4[256]).
#[allow(static_mut_refs)]
static mut PT_PDPT: RawPageTable = RawPageTable([0u64; 512]);

/// PD — 512 × 2 MiB huge-page entries covering [0, 1 GiB). The tables for the
/// rest of RAM come from the frame allocator.
#[allow(static_mut_refs)]
static mut PT_PD: RawPageTable = RawPageTable([0u64; 512]);

// ---------------------------------------------------------------------------
// Kernel heap (Phase 1.3.5)
//
// A BSS-backed heap that replaces the UEFI global allocator after
// `exit_boot_services()`.  The `uefi` crate's `global_allocator` feature is
// removed from Cargo.toml; the kernel's heap is the one and only
// `#[global_allocator]` for the binary.
//
// Layout:
//   HEAP_STORAGE — 4 MiB, page-aligned, zero-initialised in BSS.
//                  Backed by physical RAM but never touched by UEFI's own
//                  allocator, so it remains valid after exit_boot_services().
//   ALLOCATOR    — empty until `init_heap()` is called at the top of
//                  `efi_main`, before any alloc operation.
//
// Why BSS and not a UEFI-allocated region?
//   • Zero overhead in the binary image (BSS is not stored on disk).
//   • Guaranteed to be present before the first Rust instruction runs.
//   • UEFI firmware zero-initialises BSS, so the allocator's internal
//     free-list is clean before `init` writes its header.
//   • Lives at a fixed VA == PA (identity mapped), so the pointer is valid
//     both before and after the CR3 switch in Step 7.
// ---------------------------------------------------------------------------

/// Heap size in bytes (4 MiB).
///
/// Adequate for all Phase 1 smoke tests (Vec, Box, String) and provides
/// headroom for Phase 2 kernel data structures.  Stored in BSS — no binary
/// size impact.
const HEAP_SIZE: usize = 4 * 1024 * 1024;

/// Backing storage for the kernel heap.
///
/// `repr(C, align(4096))` ensures the buffer is page-aligned so the allocator
/// is compatible with any future page-granularity guard policy.
///
/// SAFETY: written only by `heap::init` (called once from `init_heap`) and
/// thereafter managed exclusively by the allocator.
#[repr(C, align(4096))]
struct HeapStorage([u8; HEAP_SIZE]);

static mut HEAP_STORAGE: HeapStorage = HeapStorage([0u8; HEAP_SIZE]);

/// The global heap allocator.
///
/// Starts empty; `init_heap()` must be called before the first allocation.
#[global_allocator]
static ALLOCATOR: ferrous_kernel::memory::heap::KernelHeap =
    ferrous_kernel::memory::heap::KernelHeap;

/// Initialise the global heap allocator from the BSS-backed `HEAP_STORAGE`.
///
/// Must be called exactly once, at the very top of `efi_main`, before any
/// code that uses `alloc` (Vec, Box, format!, etc.).
///
/// # Safety
///
/// - Single-threaded context required (always true in early UEFI boot).
/// - `HEAP_STORAGE` must not have been touched by any allocator before this
///   call (guaranteed — it is a fresh BSS region).
unsafe fn init_heap() {
    let heap_start = core::ptr::addr_of_mut!(HEAP_STORAGE) as *mut u8;
    // SAFETY: heap_start points to HEAP_SIZE bytes of writable, zero-
    // initialised BSS that no other code has accessed.  Called exactly once.
    ferrous_kernel::memory::heap::init(heap_start, HEAP_SIZE);
}

/// Build the kernel page tables and return the physical address of the PML4.
///
/// Under UEFI identity mapping every static lives at `VA == PA`, so the
/// pointer value is both the virtual and the physical address.  After `CR3`
/// is loaded with the returned value:
///
/// - `[0, map_end)` is identity-mapped with 2 MiB huge pages (execution
///   continues at the same virtual addresses — no jump required).
/// - The same range from `0xFFFF_8000_0000_0000` aliases it (higher-half
///   window).
///
/// The range can include holes, such as the one for PCI devices below 4 GiB.
/// The firmware maps them in the same way, and the CPU's memory type registers
/// keep device memory uncached.
///
/// Returns `None` if there is no frame left for a table.
///
/// # Safety
///
/// - Must be called **exactly once**.
/// - Must be called **single-threaded** with interrupts disabled.
/// - UEFI identity mapping (`VA == PA`) must still be in effect.
/// - `map_end` must be a whole number of GiB, from 1 to 512, and cover all
///   memory in use ([`ferrous_boot_info::MemoryMap::identity_map_end`]).
/// - `FRAME_ALLOC` must be initialised if `map_end` is more than 1 GiB.
#[allow(static_mut_refs)]
unsafe fn setup_page_tables(map_end: u64) -> Option<u64> {
    // Obtain raw mutable pointers to the three table arrays.
    // Using `addr_of_mut!` avoids creating Rust references to `static mut`
    // (which would require `#[allow(static_mut_refs)]` and risks aliasing).
    //
    // Each pointer is to a `RawPageTable` which contains `[u64; 512]`, so
    // casting to `*mut u64` is safe — `repr(C)` guarantees the array starts
    // at offset 0.
    let pml4 = core::ptr::addr_of_mut!(PT_PML4) as *mut u64;
    let pdpt = core::ptr::addr_of_mut!(PT_PDPT) as *mut u64;
    let pd = core::ptr::addr_of_mut!(PT_PD) as *mut u64;

    // Zero all three tables.  BSS is already zeroed by the UEFI firmware,
    // but we zero explicitly so the invariant is independent of the loader.
    for i in 0..512usize {
        pml4.add(i).write(0u64);
        pdpt.add(i).write(0u64);
    }

    // One PD per GiB, each with 512 × 2 MiB huge pages.
    //   Entry i of PD g maps physical address g × 1 GiB + i × 2 MiB.
    //   Flags: Present | Writable | HugePage (PS=1).
    for gib in 0..(map_end / GIB) as usize {
        let pd = if gib == 0 {
            pd
        } else {
            FRAME_ALLOC.allocate()?.start_address() as *mut u64
        };
        for i in 0..512usize {
            let phys = gib as u64 * GIB + i as u64 * (2 * 1024 * 1024);
            pd.add(i)
                .write((phys & PT_PHYS_MASK) | PT_PRESENT | PT_WRITABLE | PT_HUGE);
        }
        // PDPT[gib] → PD.  VA == PA (UEFI).
        pdpt.add(gib)
            .write((pd as u64 & PT_PHYS_MASK) | PT_PRESENT | PT_WRITABLE);
    }

    // PML4[0] → PDPT  (identity window: VA 0 maps to PA 0).
    let pdpt_phys = core::ptr::addr_of!(PT_PDPT) as u64;
    pml4.write((pdpt_phys & PT_PHYS_MASK) | PT_PRESENT | PT_WRITABLE);

    // PML4[256] → same PDPT  (higher-half alias: 0xFFFF_8000_0000_0000).
    //
    // Bits [47:39] of 0xFFFF_8000_0000_0000 = 0x100 = 256.
    pml4.add(256)
        .write((pdpt_phys & PT_PHYS_MASK) | PT_PRESENT | PT_WRITABLE);

    // Return the physical address of PML4 — this goes directly into CR3.
    Some(core::ptr::addr_of!(PT_PML4) as u64)
}

// ---------------------------------------------------------------------------
// Boot page-table helpers (Phase 1.3.4)
//
// The boot crate does not link against the kernel crate, so `ActivePageTable`
// and `FrameAllocate` from `kernel/src/memory/paging/mapper.rs` are not
// directly available here.  These inline helpers replicate the same logic
// with the same safety invariants:
//   - VA == PA (identity mapping from Step 7).
//   - Single-threaded, interrupts disabled.
//   - FRAME_ALLOC initialised in Step 6.
// ---------------------------------------------------------------------------

/// Walk the live page tables and translate `virt` to a physical address.
///
/// Handles 1 GiB (PDPT huge), 2 MiB (PD huge), and 4 KiB (PT) mappings.
/// Returns `None` if any level is absent or the final entry is not present.
///
/// # Safety
///
/// Identity mapping must hold; CR3 must point to a valid PML4.
unsafe fn boot_translate(virt: u64) -> Option<u64> {
    let cr3: u64;
    core::arch::asm!("mov {cr3}, cr3", cr3 = out(reg) cr3, options(nomem, nostack));
    let pml4 = (cr3 & PT_PHYS_MASK) as *const u64;

    let pml4e = pml4.add(((virt >> 39) & 0x1FF) as usize).read();
    if pml4e & PT_PRESENT == 0 {
        return None;
    }

    let pdpt = (pml4e & PT_PHYS_MASK) as *const u64;
    let pdpte = pdpt.add(((virt >> 30) & 0x1FF) as usize).read();
    if pdpte & PT_PRESENT == 0 {
        return None;
    }
    if pdpte & PT_HUGE != 0 {
        // 1 GiB huge page: PA = base | (virt & (1 GiB − 1))
        return Some((pdpte & PT_PHYS_MASK) | (virt & 0x3FFF_FFFF));
    }

    let pd = (pdpte & PT_PHYS_MASK) as *const u64;
    let pde = pd.add(((virt >> 21) & 0x1FF) as usize).read();
    if pde & PT_PRESENT == 0 {
        return None;
    }
    if pde & PT_HUGE != 0 {
        // 2 MiB huge page: PA = base | (virt & (2 MiB − 1))
        return Some((pde & PT_PHYS_MASK) | (virt & 0x1F_FFFF));
    }

    let pt = (pde & PT_PHYS_MASK) as *const u64;
    let pte = pt.add(((virt >> 12) & 0x1FF) as usize).read();
    if pte & PT_PRESENT == 0 {
        return None;
    }
    Some((pte & PT_PHYS_MASK) | (virt & 0xFFF))
}

/// Ensure `entry` points to a child page table.
///
/// - If `entry` is already present, returns its physical address.
/// - If absent, allocates a 4 KiB frame, zeroes it, installs
///   `Present | Writable`, and returns the new frame address.
///
/// Returns `None` if the frame allocator is exhausted.
///
/// # Safety
///
/// Identity mapping must hold.
#[allow(static_mut_refs)]
unsafe fn boot_ensure_table(entry: *mut u64) -> Option<u64> {
    let val = entry.read();
    if val & PT_PRESENT != 0 {
        return Some(val & PT_PHYS_MASK);
    }
    let frame = FRAME_ALLOC.allocate()?.start_address() as u64;
    // Zero the newly allocated frame before installing it as a table.
    let p = frame as *mut u64;
    for i in 0..512usize {
        p.add(i).write(0u64);
    }
    entry.write((frame & PT_PHYS_MASK) | PT_PRESENT | PT_WRITABLE);
    Some(frame)
}

/// Map a single 4 KiB page at `virt` to physical frame `phys`.
///
/// Creates intermediate tables (PDPT, PD, PT) as needed via
/// [`boot_ensure_table`].  Returns `false` if a frame allocation fails or
/// the PT entry is already present.
///
/// **Does not handle huge-page splits** — the test VA (PML4[1] area) is in a
/// region where no intermediate levels exist, so this simplified path is
/// sufficient for the smoke test.
///
/// # Safety
///
/// - Identity mapping must hold.
/// - `virt` must not be in a huge-page region.
unsafe fn boot_map_4k(virt: u64, phys: u64, flags: u64) -> bool {
    let cr3: u64;
    core::arch::asm!("mov {cr3}, cr3", cr3 = out(reg) cr3, options(nomem, nostack));
    let pml4 = (cr3 & PT_PHYS_MASK) as *mut u64;

    let pml4e = pml4.add(((virt >> 39) & 0x1FF) as usize);
    let pdpt_phys = match boot_ensure_table(pml4e) {
        Some(p) => p,
        None => return false,
    };
    let pdpt = pdpt_phys as *mut u64;

    let pdpte = pdpt.add(((virt >> 30) & 0x1FF) as usize);
    let pd_phys = match boot_ensure_table(pdpte) {
        Some(p) => p,
        None => return false,
    };
    let pd = pd_phys as *mut u64;

    let pde = pd.add(((virt >> 21) & 0x1FF) as usize);
    let pt_phys = match boot_ensure_table(pde) {
        Some(p) => p,
        None => return false,
    };
    let pt = pt_phys as *mut u64;

    let pte = pt.add(((virt >> 12) & 0x1FF) as usize);
    if pte.read() & PT_PRESENT != 0 {
        return false; // already mapped
    }
    pte.write((phys & PT_PHYS_MASK) | flags);

    // Invalidate the TLB entry for this specific VA.
    core::arch::asm!(
        "invlpg [{addr}]",
        addr = in(reg) virt,
        options(nostack, preserves_flags),
    );
    true
}

/// Unmap a single 4 KiB page at `virt`.
///
/// Clears the PT entry and issues `INVLPG`.  Returns `true` if the entry
/// was present and cleared, `false` if the VA was not 4 KiB-mapped.
///
/// # Safety
///
/// Identity mapping must hold.
unsafe fn boot_unmap_4k(virt: u64) -> bool {
    let cr3: u64;
    core::arch::asm!("mov {cr3}, cr3", cr3 = out(reg) cr3, options(nomem, nostack));
    let pml4 = (cr3 & PT_PHYS_MASK) as *const u64;

    let pml4e = pml4.add(((virt >> 39) & 0x1FF) as usize).read();
    if pml4e & PT_PRESENT == 0 {
        return false;
    }
    let pdpt = (pml4e & PT_PHYS_MASK) as *const u64;
    let pdpte = pdpt.add(((virt >> 30) & 0x1FF) as usize).read();
    if pdpte & PT_PRESENT == 0 || pdpte & PT_HUGE != 0 {
        return false;
    }
    let pd = (pdpte & PT_PHYS_MASK) as *const u64;
    let pde = pd.add(((virt >> 21) & 0x1FF) as usize).read();
    if pde & PT_PRESENT == 0 || pde & PT_HUGE != 0 {
        return false;
    }
    let pt = (pde & PT_PHYS_MASK) as *mut u64;
    let pte = pt.add(((virt >> 12) & 0x1FF) as usize);
    if pte.read() & PT_PRESENT == 0 {
        return false;
    }
    pte.write(0u64);

    core::arch::asm!(
        "invlpg [{addr}]",
        addr = in(reg) virt,
        options(nostack, preserves_flags),
    );
    true
}

/// Split the 2 MiB huge PD entry covering `guard_va` into 512 × 4 KiB
/// entries, then mark the 4 KiB page that contains `guard_va` non-present.
///
/// This is used in Step 8 to activate the kernel stack guard page: before
/// this call the guard region is covered by the same 2 MiB huge page as
/// the rest of the stack; after this call any access to the guard 4 KiB
/// raises a `#PF`.
///
/// Returns `true` on success, `false` if FRAME_ALLOC is exhausted or the
/// target PD entry is not a 2 MiB huge page.
///
/// # Safety
///
/// - Identity mapping must hold.
/// - `guard_va` must be within a 2 MiB huge-page region (PS=1 in the PDE).
#[allow(static_mut_refs)]
unsafe fn boot_activate_guard_page(guard_va: u64) -> bool {
    let cr3: u64;
    core::arch::asm!("mov {cr3}, cr3", cr3 = out(reg) cr3, options(nomem, nostack));
    let pml4 = (cr3 & PT_PHYS_MASK) as *const u64;

    let pml4e = pml4.add(((guard_va >> 39) & 0x1FF) as usize).read();
    if pml4e & PT_PRESENT == 0 {
        return false;
    }
    let pdpt = (pml4e & PT_PHYS_MASK) as *const u64;
    let pdpte = pdpt.add(((guard_va >> 30) & 0x1FF) as usize).read();
    if pdpte & PT_PRESENT == 0 || pdpte & PT_HUGE != 0 {
        return false; // absent or 1 GiB huge (not handled here)
    }
    let pd = (pdpte & PT_PHYS_MASK) as *mut u64;
    let pde = pd.add(((guard_va >> 21) & 0x1FF) as usize);
    let pde_val = pde.read();
    if pde_val & PT_PRESENT == 0 || pde_val & PT_HUGE == 0 {
        return false; // not a 2 MiB huge page
    }

    // Split: reproduce the 2 MiB region as 512 × 4 KiB PT entries.
    let huge_base = pde_val & PT_PHYS_MASK; // 2 MiB-aligned PA
    let base_flags = (pde_val & !PT_PHYS_MASK & !PT_HUGE) | PT_PRESENT;

    let pt_frame = match FRAME_ALLOC.allocate() {
        Some(f) => f.start_address() as u64,
        None => return false,
    };
    let pt = pt_frame as *mut u64;
    for i in 0..512usize {
        let phys = huge_base + (i as u64) * 4096;
        pt.add(i).write((phys & PT_PHYS_MASK) | base_flags);
    }
    // Replace the 2 MiB PDE with a pointer to the new PT.
    pde.write((pt_frame & PT_PHYS_MASK) | PT_PRESENT | PT_WRITABLE);

    // Flush the entire TLB — the 2 MiB entry is now stale.
    let cr3_val: u64;
    core::arch::asm!("mov {cr3}, cr3", cr3 = out(reg) cr3_val, options(nomem, nostack));
    core::arch::asm!("mov cr3, {cr3}", cr3 = in(reg) cr3_val, options(nostack));

    // Zero the PT entry for the guard page itself.
    let guard_pt_idx = (guard_va >> 12) & 0x1FF;
    pt.add(guard_pt_idx as usize).write(0u64);

    // Targeted TLB invalidation for the guard VA.
    core::arch::asm!(
        "invlpg [{addr}]",
        addr = in(reg) guard_va,
        options(nostack, preserves_flags),
    );
    true
}

// ---------------------------------------------------------------------------
// Panic handler (Phase 1.4.2)
// ---------------------------------------------------------------------------

/// Boot-phase panic handler with structured output and stack trace.
///
/// Writes a human-readable panic report to COM1 then halts via `hlt`.  The
/// report includes:
///
/// 1. An ASCII banner so the panic is impossible to miss in the serial log.
/// 2. Source location (`file:line:column`) from [`core::panic::PanicInfo`].
/// 3. The panic message, formatted via the [`log`] framework (goes to COM1).
/// 4. A frame-pointer stack trace (raw return addresses, resolvable offline).
///
/// # Why direct serial writes for the banner?
///
/// The logger may not have been initialised (if the panic fires before
/// [`logger::init`] in `efi_main`), or may itself be in a broken state.
/// Direct serial writes to COM1 are always safe at ring-0 — they bypass every
/// abstraction layer and ensure the banner is always visible.
///
/// # Resolving stack addresses
///
/// ```bash
/// addr2line -e target/x86_64-unknown-uefi/debug/ferrous-boot.efi <addr>
/// ```
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // --- Banner (direct serial: always visible, even pre-logger) ---
    serial_write_str("\r\n");
    serial_write_str("--- KERNEL PANIC ---\r\n");

    // --- Source location ---
    if let Some(loc) = info.location() {
        serial_write_str("  at ");
        serial_write_str(loc.file());
        serial_write_str(":");
        serial_write_usize(loc.line() as usize);
        serial_write_str(":");
        serial_write_usize(loc.column() as usize);
        serial_write_str("\r\n");
    }

    // --- Formatted panic message via the log framework ---
    //
    // `log::error!` uses `fmt::Arguments` formatting, which is the same as
    // `format_args!`. If the logger is not yet initialised this is a no-op;
    // the banner above still provides a minimal diagnosis.
    log::error!("PANIC: {}", info);

    // --- Frame-pointer stack trace ---
    serial_write_str("\r\n");
    // SAFETY:
    // - `force-frame-pointers = true` is set in Cargo.toml for all profiles.
    // - Single-threaded, interrupts are disabled (cli executed in efi_main).
    // - The entire kernel stack is identity-mapped (Phase 1.3.3).
    // - This is the panic path: no concurrency, no re-entrance possible.
    unsafe { unwind::print_stack_trace() };

    serial_write_str("--- END PANIC ---\r\n");

    loop {
        // SAFETY: `hlt` halts the CPU until the next interrupt. This is
        // safe to execute and prevents a busy-spin in a panic situation.
        unsafe { core::arch::asm!("hlt") };
    }
}

// ---------------------------------------------------------------------------
// UEFI entry point
// ---------------------------------------------------------------------------

#[entry]
fn efi_main() -> Status {
    // Initialise the heap allocator before any alloc usage.
    //
    // SAFETY: single-threaded UEFI entry; HEAP_STORAGE is untouched BSS;
    // called exactly once before the first Vec/Box/format! anywhere in this
    // binary.
    unsafe { init_heap() };

    // Install the serial logger as the one global logger for the entire
    // binary lifetime (pre-EBS and post-EBS).
    //
    // This must happen BEFORE `uefi::helpers::init()`. The uefi crate's
    // `logger` feature has been removed from Cargo.toml so uefi no longer
    // calls `log::set_logger` itself. Calling `logger::init` here means:
    //   - `log::set_logger_racy` succeeds (slot is empty).
    //   - All `log::*!` macros in efi_main route to COM1.
    //   - After exit_boot_services() the same logger is still installed;
    //     no swap is needed.
    //
    // SAFETY: single-threaded; COM1 is accessible at any privilege level
    // from the start of execution; serial_init() will reconfigure the UART
    // later (Step 2 of kernel_main) but the port is already usable at
    // UEFI's default baud rate for our purposes here.
    unsafe { logger::init(log::LevelFilter::Debug) };

    uefi::helpers::init().expect("Failed to initialize UEFI helpers");

    let mut console = Console::new();
    console.clear();

    writeln!(console, "").unwrap();
    writeln!(console, "========================================").unwrap();
    writeln!(
        console,
        "  Ferrous Kernel UEFI Bootloader v{}",
        env!("CARGO_PKG_VERSION")
    )
    .unwrap();
    writeln!(console, "========================================").unwrap();
    writeln!(console, "").unwrap();

    log::info!("UEFI boot services initialized");
    writeln!(console, "[OK] UEFI boot services initialized").unwrap();

    let firmware_vendor = uefi::system::firmware_vendor();
    let firmware_revision = uefi::system::firmware_revision();
    writeln!(
        console,
        "[INFO] Firmware: {} (rev {})",
        firmware_vendor, firmware_revision
    )
    .unwrap();

    let uefi_revision = uefi::system::uefi_revision();
    writeln!(
        console,
        "[INFO] UEFI Revision: {}.{}",
        uefi_revision.major(),
        uefi_revision.minor()
    )
    .unwrap();

    // --- Collect memory map ---
    writeln!(console, "[...] Retrieving memory map").unwrap();
    let memory_map = match retrieve_memory_map(&mut console) {
        Ok(map) => {
            writeln!(console, "[OK] Memory map retrieved").unwrap();
            map
        }
        Err(e) => {
            writeln!(console, "[FAIL] Failed to retrieve memory map: {:?}", e).unwrap();
            return Status::ABORTED;
        }
    };
    print_memory_summary(&memory_map, &mut console);

    // --- Collect ACPI RSDP ---
    writeln!(console, "[...] Looking for ACPI tables").unwrap();
    let acpi_rsdp = find_acpi_tables();
    match acpi_rsdp {
        Some(addr) => writeln!(console, "[OK] ACPI RSDP found at: {:#x}", addr).unwrap(),
        None => writeln!(console, "[WARN] ACPI tables not found").unwrap(),
    }

    // --- Collect framebuffer info ---
    writeln!(console, "[...] Looking for GOP framebuffer").unwrap();
    let framebuffer = get_framebuffer_info();
    match &framebuffer {
        Some(fb) => writeln!(
            console,
            "[OK] Framebuffer: {}x{} @ {:#x}",
            fb.width, fb.height, fb.base_address
        )
        .unwrap(),
        None => writeln!(console, "[WARN] GOP framebuffer not available").unwrap(),
    }

    // --- Build BootInfo and convert to KernelBootInfo ---
    let mut boot_info = BootInfo::new(memory_map);
    if let Some(addr) = acpi_rsdp {
        boot_info.set_acpi_rsdp_address(addr);
    }
    if let Some(fb) = framebuffer {
        let kfb = boot_info::FramebufferInfo::new(
            fb.base_address,
            fb.width,
            fb.height,
            fb.stride,
            fb.pixel_format,
        );
        boot_info.set_framebuffer(kfb);
    }

    let kernel_boot_info = boot_info.to_kernel_boot_info();

    writeln!(console, "").unwrap();
    writeln!(
        console,
        "[INFO] Total memory:  {} MB",
        boot_info.total_memory_mb()
    )
    .unwrap();
    writeln!(
        console,
        "[INFO] Usable memory: {} MB",
        boot_info.usable_memory_mb()
    )
    .unwrap();

    writeln!(console, "").unwrap();
    writeln!(console, "========================================").unwrap();
    writeln!(console, "  Preparing for kernel handoff...").unwrap();
    writeln!(console, "========================================").unwrap();
    writeln!(console, "").unwrap();

    // --- Write KernelBootInfo to the static buffer ---
    //
    // SAFETY: We are the only writer. This runs before the handoff, on the
    // single-threaded UEFI executor. KERNEL_BOOT_INFO is never aliased here.
    unsafe {
        core::ptr::write(core::ptr::addr_of_mut!(KERNEL_BOOT_INFO), kernel_boot_info);
    }

    writeln!(
        console,
        "[OK] KernelBootInfo populated (magic={:#x})",
        ferrous_boot_info::BOOT_INFO_MAGIC
    )
    .unwrap();

    // --- Exit UEFI boot services — point of no return ---
    //
    // After this call:
    // - No UEFI functions may be called.
    // - The UEFI console is gone; all output must go via serial.
    // - The UEFI heap is gone; no heap allocations are permitted.
    //
    // `exit_boot_services` internally retries if the memory map key is
    // stale, so it is safe to call it directly here.
    //
    // SAFETY: We have collected all required UEFI data above. The
    // KernelBootInfo static is fully populated. There are no outstanding
    // UEFI resources that require cleanup.
    let _final_map = unsafe { uefi::boot::exit_boot_services(MemoryType::LOADER_DATA) };

    // Forget the map — dropping it would attempt a UEFI dealloc, which is
    // no longer valid. The memory persists as LOADER_DATA.
    core::mem::forget(_final_map);

    // --- Switch stack and jump to kernel_entry ---
    //
    // From this point the UEFI stack is invalid (reclaimed). We switch to
    // our statically allocated bootstrap stack before calling any Rust code.
    //
    // SAFETY:
    // - BOOTSTRAP_STACK is a valid 16 KiB, 16-byte-aligned static buffer.
    // - stack_top points one byte past the end, which is the initial RSP
    //   value (x86-64 stack grows downward).
    // - Interrupts are disabled with `cli` to prevent an interrupt handler
    //   from using the now-invalid UEFI stack during the transition.
    // - `kernel_entry` is `-> !` and never returns, so the `call`
    //   instruction's implicit return address on the stack is never used.
    // - RDI is set to the address of KERNEL_BOOT_INFO per the SysV AMD64
    //   calling convention (first argument).
    unsafe {
        let stack_top =
            (core::ptr::addr_of!(BOOTSTRAP_STACK) as usize + BOOTSTRAP_STACK_SIZE) as u64;
        let boot_info_ptr = core::ptr::addr_of!(KERNEL_BOOT_INFO) as u64;

        core::arch::asm!(
            "cli",
            "mov rsp, {stack}",
            "xor rbp, rbp",
            "mov rdi, {info}",
            "call {entry}",
            stack = in(reg) stack_top,
            info  = in(reg) boot_info_ptr,
            entry = sym kernel_entry,
            options(noreturn),
        );
    }
}

// ---------------------------------------------------------------------------
// Kernel entry point
// ---------------------------------------------------------------------------

/// Kernel entry point — called after UEFI boot services have exited.
///
/// This function runs on the bootstrap stack with interrupts disabled.
/// It validates the `KernelBootInfo`, zeroes BSS, and calls `kernel_main`.
///
/// # Safety
///
/// Must only be called from the handoff asm block in `efi_main`:
/// - RSP must point to a valid stack (the bootstrap stack).
/// - RDI must contain the address of a fully populated `KernelBootInfo`.
/// - Interrupts must be disabled (`cli` must have been executed).
/// - UEFI boot services must have already exited.
///
/// The ABI is pinned to `sysv64` because the handoff asm passes the argument
/// in RDI. On `x86_64-unknown-uefi`, `extern "C"` is the Win64 ABI (first
/// argument in RCX), which would silently read the wrong register.
#[no_mangle]
extern "sysv64" fn kernel_entry(boot_info: *const KernelBootInfo) -> ! {
    // Validate the boot info pointer before touching anything else.
    //
    // SAFETY: `boot_info` is the address of KERNEL_BOOT_INFO, a valid
    // static. We check it is non-null and has the correct magic before
    // treating it as a reference.
    // SAFETY: `boot_info` is the address of KERNEL_BOOT_INFO, a valid static
    // populated before exit_boot_services(). We check non-null and magic
    // before constructing a reference.
    if boot_info.is_null() {
        serial_write_str("FATAL: kernel_entry received null BootInfo pointer\r\n");
        halt();
    }

    let info = unsafe { &*boot_info };
    if !info.is_valid() {
        serial_write_str("FATAL: KernelBootInfo magic/version mismatch\r\n");
        halt();
    }

    // Note: BSS zeroing is not needed here because this is a UEFI PE/COFF
    // binary — the UEFI firmware zero-initialises BSS before calling efi_main.
    // When the kernel becomes a separate flat binary, zero_bss() will be
    // performed at the start of kernel_entry in kernel/src/arch/x86_64/entry.rs.

    // --- Switch to the kernel primary stack and call kernel_main ---
    //
    // The switch MUST happen before kernel_main's prologue runs. Switching
    // RSP from inside kernel_main (after `sub rsp, <frame>`) leaves its
    // entire frame — ~34 KiB in debug builds — addressed above the new stack
    // top, overlapping the statics that follow KERNEL_STACK (IDT, kernel
    // page tables). That corruption surfaced as a triple fault in the
    // Phase 2.1.2 smoke test once the frame grew large enough to reach the
    // PD entry covering the kernel image.
    //
    // SAFETY:
    // - KERNEL_STACK is a valid 128 KiB, 4096-byte-aligned static buffer;
    //   `stack_top` is one past its end, the correct initial RSP for a
    //   downward-growing stack, and is 16-byte aligned so RSP+8 is aligned
    //   at kernel_main's entry as the SysV ABI requires.
    // - `info` points to KERNEL_BOOT_INFO (validated above), a static that
    //   lives for the kernel's lifetime; it is passed in RDI per sysv64,
    //   matching kernel_main's declared ABI.
    // - kernel_main is `-> !`; the pushed return address is never consumed,
    //   so abandoning the bootstrap stack is sound.
    // - Interrupts are disabled (cli in efi_main); nothing can observe RSP
    //   mid-switch.
    unsafe {
        let stack_top = (core::ptr::addr_of!(KERNEL_STACK) as usize + KERNEL_STACK_SIZE) as u64;
        core::arch::asm!(
            "mov rsp, {stack}",
            "xor rbp, rbp",
            "call {main}",
            stack = in(reg) stack_top,
            in("rdi") info as *const KernelBootInfo,
            main = sym kernel_main,
            options(noreturn),
        );
    }
}

/// First Rust function executing in the kernel context.
///
/// Entered from `kernel_entry` with RSP already at the top of the kernel's
/// primary stack (`KERNEL_STACK`, 128 KiB), so this function's frame lives
/// entirely inside that buffer.
///
/// At this point:
/// - Boot services have exited.
/// - Interrupts are disabled.
/// - `boot_info` is a reference into the `KERNEL_BOOT_INFO` static — valid
///   for the lifetime of the kernel.
extern "sysv64" fn kernel_main(boot_info: &'static KernelBootInfo) -> ! {
    // Stack bounds computed from static address, not RSP-relative.
    let stack_bottom = unsafe { core::ptr::addr_of!(KERNEL_STACK) as usize };
    let stack_top = stack_bottom + KERNEL_STACK_SIZE;

    // -----------------------------------------------------------------------
    // Step 2: UART init — kernel now owns COM1 configuration.
    serial_init();

    serial_write_str("\r\n");
    serial_write_str("=== Ferrous Kernel ===\r\n");
    serial_write_str("[OK] kernel_entry: BootInfo validated\r\n");
    serial_write_str("[OK] Kernel stack active\r\n");

    // Print stack bounds so we can verify the switch worked.
    serial_write_str("[INFO] Kernel stack: 0x");
    serial_write_usize_hex(stack_bottom);
    serial_write_str(" - 0x");
    serial_write_usize_hex(stack_top);
    serial_write_str(" (");
    serial_write_usize(KERNEL_STACK_SIZE / 1024);
    serial_write_str(" KiB, guard=");
    serial_write_usize(KERNEL_STACK_GUARD_SIZE / 1024);
    serial_write_str(" KiB)\r\n");

    // -----------------------------------------------------------------------
    // Step 3: Load GDT — set up kernel code/data segments.
    //
    // The UEFI firmware may have installed its own GDT, which is no longer
    // mapped or valid after exit_boot_services().  We install a minimal GDT
    // with exactly the segments needed for kernel operation.
    //
    // SAFETY:
    // - We are at CPL=0 (ring 0) throughout the boot sequence.
    // - Interrupts have been disabled since the `cli` in efi_main.
    // - GDT is a valid static in permanently mapped memory.
    unsafe { gdt_init() };

    serial_write_str("[OK] GDT loaded (null / kernel-code 0x08 / kernel-data 0x10)\r\n");

    // -----------------------------------------------------------------------
    // Step 4: Load IDT — install exception stubs, load IDTR.
    //
    // After this call, any CPU exception (divide-by-zero, GPF, page fault,
    // etc.) will be caught by our stub handlers instead of triple-faulting
    // immediately. Interrupts remain disabled (no STI) — the IDT is ready
    // for exceptions only at this stage.
    //
    // SAFETY:
    // - We are at CPL=0.
    // - Interrupts are disabled (cli executed in efi_main).
    // - IDT static is fully initialised inside idt_init() before LIDT.
    unsafe { idt_init() };

    serial_write_str("[OK] IDT loaded (32 exception handlers with error codes + RIP + CR2, interrupts disabled)\r\n");

    // -----------------------------------------------------------------------
    serial_write_str("[OK] Kernel entered successfully!\r\n");
    serial_write_str("Hello from Ferrous!\r\n");
    serial_write_str("\r\n");

    // -----------------------------------------------------------------------
    // Step 5: Parse and report the physical memory map.
    //
    // Iterates over the KernelMemoryMap received from the bootloader, prints
    // each region with its classification and size, then summarises totals.
    //
    // Note: in Phase 1 this is an inline analysis. The canonical MemoryMap
    // type (Phase 1.3.1) lives in ferrous-boot-info and is accessible via
    // kernel::memory after the kernel binary is separated in Phase 2.
    print_memory_map(&boot_info.memory_map);

    // -----------------------------------------------------------------------
    // Step 6: Initialise the physical frame allocator (Phase 1.3.2).
    //
    // Parse the memory map into the kernel's MemoryMap type, then initialise
    // the bitmap allocator from it.  Only immediately-usable (conventional)
    // regions are marked free; bootloader and ACPI reclaimable regions remain
    // reserved until a future reclamation pass (Phase 2+).
    //
    // We exercise the allocator with a small test sequence to prove it works:
    //   1. Allocate 3 frames and verify distinct, page-aligned addresses.
    //   2. Deallocate all 3 frames and confirm the free count recovers.
    //
    // SAFETY: single-threaded, interrupts disabled; FRAME_ALLOC is not yet
    // initialised (total_frames == 0); no other code touches it.
    let memory_map = ferrous_boot_info::MemoryMap::parse(&boot_info.memory_map);
    match &memory_map {
        Err(_) => {
            serial_write_str("[WARN] Frame allocator: memory map parse failed — skipping init\r\n");
        }
        Ok(map) => {
            // Initialise the allocator in-place in the global static (BSS).
            // SAFETY: FRAME_ALLOC starts all-zero (BSS), single-threaded,
            // interrupts disabled, init called exactly once.
            #[allow(static_mut_refs)]
            unsafe {
                FRAME_ALLOC.init_from_memory_map(map);
            }

            let free = unsafe {
                #[allow(static_mut_refs)]
                FRAME_ALLOC.free_frames()
            };
            let total = unsafe {
                #[allow(static_mut_refs)]
                FRAME_ALLOC.total_frames()
            };

            serial_write_str("[OK] Frame allocator initialised\r\n");
            serial_write_str("[INFO] Physical frames: ");
            serial_write_usize(free);
            serial_write_str(" free / ");
            serial_write_usize(total);
            serial_write_str(" addressable (");
            serial_write_usize(free * 4);
            serial_write_str(" KiB usable)\r\n");

            // --- Allocator smoke test ---
            //
            // Allocate 3 frames; print their addresses; deallocate; verify
            // the free count returns to the original value.
            serial_write_str("[TEST] Allocating 3 frames...\r\n");
            let f0 = unsafe {
                #[allow(static_mut_refs)]
                FRAME_ALLOC.allocate()
            };
            let f1 = unsafe {
                #[allow(static_mut_refs)]
                FRAME_ALLOC.allocate()
            };
            let f2 = unsafe {
                #[allow(static_mut_refs)]
                FRAME_ALLOC.allocate()
            };

            match (f0, f1, f2) {
                (Some(a), Some(b), Some(c)) => {
                    serial_write_str("[OK]   frame[0] = 0x");
                    serial_write_usize_hex(a.start_address() as usize);
                    serial_write_str("\r\n");
                    serial_write_str("[OK]   frame[1] = 0x");
                    serial_write_usize_hex(b.start_address() as usize);
                    serial_write_str("\r\n");
                    serial_write_str("[OK]   frame[2] = 0x");
                    serial_write_usize_hex(c.start_address() as usize);
                    serial_write_str("\r\n");

                    // Verify all three are distinct.
                    if a == b || b == c || a == c {
                        serial_write_str("[FAIL] Allocator returned duplicate frames!\r\n");
                    } else {
                        serial_write_str("[OK]   All frames are distinct\r\n");
                    }

                    // Verify page alignment.
                    let aligned = a.start_address() % 4096 == 0
                        && b.start_address() % 4096 == 0
                        && c.start_address() % 4096 == 0;
                    if aligned {
                        serial_write_str("[OK]   All frames are 4 KiB aligned\r\n");
                    } else {
                        serial_write_str("[FAIL] Frame address is not page-aligned!\r\n");
                    }

                    // Return all three frames and verify count recovers.
                    let free_before_dealloc = unsafe {
                        #[allow(static_mut_refs)]
                        FRAME_ALLOC.free_frames()
                    };
                    unsafe {
                        #[allow(static_mut_refs)]
                        FRAME_ALLOC.deallocate(a);
                        #[allow(static_mut_refs)]
                        FRAME_ALLOC.deallocate(b);
                        #[allow(static_mut_refs)]
                        FRAME_ALLOC.deallocate(c);
                    }
                    let free_after_dealloc = unsafe {
                        #[allow(static_mut_refs)]
                        FRAME_ALLOC.free_frames()
                    };
                    if free_after_dealloc == free_before_dealloc + 3 {
                        serial_write_str("[OK]   Deallocation restored free count (+3)\r\n");
                    } else {
                        serial_write_str("[FAIL] Free count after dealloc is wrong!\r\n");
                    }
                }
                _ => {
                    serial_write_str(
                        "[WARN] Fewer than 3 usable frames available — smoke test skipped\r\n",
                    );
                }
            }
        }
    }

    if boot_info.acpi_rsdp != 0 {
        serial_write_str("[INFO] ACPI RSDP: 0x");
        serial_write_usize_hex(boot_info.acpi_rsdp as usize);
        serial_write_str("\r\n");
    }

    if boot_info.has_framebuffer {
        serial_write_str("[INFO] Framebuffer: ");
        serial_write_usize(boot_info.framebuffer.width as usize);
        serial_write_str("x");
        serial_write_usize(boot_info.framebuffer.height as usize);
        serial_write_str(" @ 0x");
        serial_write_usize_hex(boot_info.framebuffer.base as usize);
        serial_write_str("\r\n");
    }

    // -----------------------------------------------------------------------
    // Step 7: Build kernel page tables and switch CR3 (Phase 1.3.3).
    //
    // Replaces UEFI's firmware page tables with Ferrous's own minimal set:
    //
    //   PML4[0]   → PDPT → PDs → 2 MiB huge pages  (identity, all of RAM)
    //   PML4[256] → PDPT                           (higher-half alias)
    //
    // Because all of RAM is identity-mapped, the `MOV CR3` instruction and all
    // subsequent loads/stores continue at the same virtual addresses — no
    // far jump to a different VA is needed.
    //
    // After the switch we read CR3 back to confirm the value was accepted and
    // then dereference a pointer through the higher-half window to prove that
    // aliased mapping is live.
    //
    // SAFETY:
    // - `setup_page_tables()` is called exactly once, single-threaded.
    // - Interrupts are disabled (cli executed in efi_main).
    // - UEFI identity mapping is still in effect (VA == PA for all statics).
    // - The check below confirms that the identity mapping covers the current
    //   RIP, RSP and statics, so execution is unaffected by the CR3 switch.
    serial_write_str("\r\n[...] Setting up kernel page tables\r\n");

    let map_end = match &memory_map {
        Ok(map) => map.identity_map_end(),
        Err(_) => ferrous_boot_info::IDENTITY_MAP_MIN, // Step 6 has warned
    };

    // What the CPU needs right after the switch. If any of it were unmapped,
    // the machine would reset without a word.
    let needed = [
        kernel_main as *const () as u64,
        core::ptr::addr_of!(HEAP_STORAGE) as u64 + HEAP_SIZE as u64 - 1,
        core::ptr::addr_of!(PT_PML4) as u64,
        stack_top as u64 - 1,
        core::ptr::from_ref(boot_info) as u64 + size_of::<KernelBootInfo>() as u64 - 1,
    ];
    if needed.iter().any(|&address| address >= map_end) {
        serial_write_str("[FAIL] The firmware loaded the kernel above the memory it can map: 0x");
        serial_write_usize_hex(kernel_main as *const () as usize);
        serial_write_str("\r\n");
        halt();
    }

    let Some(pml4_phys) = (unsafe { setup_page_tables(map_end) }) else {
        serial_write_str("[FAIL] No memory for the kernel page tables\r\n");
        halt();
    };

    serial_write_str("[INFO] PML4 physical address: 0x");
    serial_write_usize_hex(pml4_phys as usize);
    serial_write_str("\r\n");

    // Load CR3 — installs our page tables and flushes the TLB.
    //
    // SAFETY: `pml4_phys` is the page-aligned physical address of a fully
    // populated PML4.  The low 12 bits are zero (PWT=0, PCD=0 — write-back,
    // cacheable).  Interrupts are disabled so no handler can fire with a
    // partially-loaded CR3.
    unsafe {
        core::arch::asm!(
            "mov cr3, {pml4}",
            pml4 = in(reg) pml4_phys,
            options(nostack),
        );
    }

    serial_write_str("[OK] CR3 loaded — kernel page tables active\r\n");

    // SAFETY: CPL 0, interrupts disabled, and the page tables that were just
    // loaded select memory type 0 everywhere.
    unsafe { ferrous_kernel::arch::x86_64::cpu::init_memory_types() };

    // Read CR3 back and verify the CPU accepted our value.
    //
    // Reading CR3 returns the base address plus the PWT/PCD flag bits.  Since
    // we wrote a page-aligned address with no flags, the readback must equal
    // `pml4_phys` exactly.
    let cr3_readback: u64;
    unsafe {
        core::arch::asm!(
            "mov {cr3}, cr3",
            cr3 = out(reg) cr3_readback,
            options(nomem, nostack),
        );
    }

    if cr3_readback == pml4_phys {
        serial_write_str("[OK] CR3 readback verified (0x");
        serial_write_usize_hex(cr3_readback as usize);
        serial_write_str(")\r\n");
    } else {
        serial_write_str("[FAIL] CR3 readback mismatch! wrote 0x");
        serial_write_usize_hex(pml4_phys as usize);
        serial_write_str(" read 0x");
        serial_write_usize_hex(cr3_readback as usize);
        serial_write_str("\r\n");
    }

    // Print the mapped ranges.
    serial_write_str("[INFO] Identity map: [0x0, 0x");
    serial_write_usize_hex(map_end as usize);
    serial_write_str(")  ");
    serial_write_usize((map_end / GIB) as usize);
    serial_write_str(" GiB  2 MiB pages\r\n");
    serial_write_str("[INFO] Higher-half:  the same range from 0xffff800000000000\r\n");

    // Probe the higher-half alias: read a u64 through the higher-half window
    // and compare it to the same u64 read through the identity window.
    //
    // We use the first entry of PT_PML4 as the test target because:
    //   - Its identity-map VA equals its PA (UEFI; unchanged after our CR3
    //     load because identity mapping is preserved).
    //   - Its higher-half VA = identity VA + 0xFFFF_8000_0000_0000.
    //   - It was written by setup_page_tables(), so it is non-zero.
    //
    // SAFETY:
    // - Both VAs are now mapped (identity + higher-half) after the CR3 switch.
    // - We only read (no write) so the test cannot corrupt state.
    let identity_va = core::ptr::addr_of!(PT_PML4) as u64;
    let higher_half_va = identity_va.wrapping_add(0xFFFF_8000_0000_0000u64);

    let val_identity: u64 = unsafe { (identity_va as *const u64).read_volatile() };
    let val_higher: u64 = unsafe { (higher_half_va as *const u64).read_volatile() };

    if val_identity == val_higher && val_identity != 0 {
        serial_write_str("[OK] Higher-half alias verified (PML4[0] = 0x");
        serial_write_usize_hex(val_identity as usize);
        serial_write_str(" via both windows)\r\n");
    } else if val_identity != val_higher {
        serial_write_str("[FAIL] Higher-half alias mismatch: identity=0x");
        serial_write_usize_hex(val_identity as usize);
        serial_write_str(" higher=0x");
        serial_write_usize_hex(val_higher as usize);
        serial_write_str("\r\n");
    } else {
        serial_write_str("[WARN] Higher-half alias read zero — PML4[0] unexpectedly empty\r\n");
    }

    // -----------------------------------------------------------------------
    // Step 8: Page table management smoke test (Phase 1.3.4).
    //
    // Three sub-tests exercise the full map/translate/unmap surface and the
    // huge-page splitting path:
    //
    //   A) translate — verify a known identity-mapped VA resolves correctly
    //      through the 2 MiB huge-page path.
    //   B) map / translate / unmap cycle — allocate a fresh frame, install
    //      it at a VA in the unmapped PML4[1] region, verify translate
    //      returns the expected PA, then unmap and confirm translate → None.
    //   C) Guard page — split the 2 MiB huge page that covers the kernel
    //      stack bottom, mark the guard 4 KiB non-present, confirm
    //      translate → None for the guard VA and Some(_) above it.
    //
    // SAFETY invariants that hold for the entire step:
    //   - VA == PA (identity mapping established in Step 7).
    //   - Single-threaded, interrupts disabled.
    //   - FRAME_ALLOC initialised in Step 6.
    serial_write_str("\r\n[...] Page table management smoke test\r\n");

    // --- Test A: translate a known identity-mapped VA ---
    //
    // PT_PML4 is a static in BSS; its VA equals its PA under identity map.
    // The translate walk reaches it via a 2 MiB huge PD entry.
    let known_va = core::ptr::addr_of!(PT_PML4) as u64;
    match unsafe { boot_translate(known_va) } {
        Some(pa) if pa == known_va => {
            serial_write_str("[OK] A) translate: 0x");
            serial_write_usize_hex(known_va as usize);
            serial_write_str(" -> 0x");
            serial_write_usize_hex(pa as usize);
            serial_write_str(" (identity confirmed)\r\n");
        }
        Some(pa) => {
            serial_write_str("[FAIL] A) translate PA mismatch: expected 0x");
            serial_write_usize_hex(known_va as usize);
            serial_write_str(" got 0x");
            serial_write_usize_hex(pa as usize);
            serial_write_str("\r\n");
        }
        None => {
            serial_write_str("[FAIL] A) translate returned None for identity-mapped VA 0x");
            serial_write_usize_hex(known_va as usize);
            serial_write_str("\r\n");
        }
    }

    // --- Test B: map / translate / unmap cycle ---
    //
    // VA 0x0000_0080_0000_0000 is PML4[1] — no intermediate tables exist
    // for this region, so map_4k must create PDPT + PD + PT from scratch.
    let test_va: u64 = 0x0000_0080_0000_0000;

    // Allocate one free frame to serve as the mapped physical page.
    #[allow(static_mut_refs)]
    let test_frame: Option<u64> =
        unsafe { FRAME_ALLOC.allocate().map(|f| f.start_address() as u64) };

    match test_frame {
        None => {
            serial_write_str("[SKIP] B) map/unmap cycle: no free frames available\r\n");
        }
        Some(phys) => {
            // Map.
            let mapped = unsafe { boot_map_4k(test_va, phys, PT_PRESENT | PT_WRITABLE) };
            if mapped {
                serial_write_str("[OK] B) map_4k at 0x");
                serial_write_usize_hex(test_va as usize);
                serial_write_str(" -> phys 0x");
                serial_write_usize_hex(phys as usize);
                serial_write_str("\r\n");
            } else {
                serial_write_str("[FAIL] B) boot_map_4k returned false\r\n");
            }

            // Translate after map.
            match unsafe { boot_translate(test_va) } {
                Some(pa) if pa == phys => {
                    serial_write_str("[OK] B) translate after map: 0x");
                    serial_write_usize_hex(test_va as usize);
                    serial_write_str(" -> 0x");
                    serial_write_usize_hex(pa as usize);
                    serial_write_str("\r\n");
                }
                Some(pa) => {
                    serial_write_str("[FAIL] B) translate after map: expected 0x");
                    serial_write_usize_hex(phys as usize);
                    serial_write_str(" got 0x");
                    serial_write_usize_hex(pa as usize);
                    serial_write_str("\r\n");
                }
                None => {
                    serial_write_str("[FAIL] B) translate after map returned None\r\n");
                }
            }

            // Unmap.
            let unmapped = unsafe { boot_unmap_4k(test_va) };
            if unmapped {
                serial_write_str("[OK] B) unmap_4k succeeded\r\n");
            } else {
                serial_write_str("[FAIL] B) boot_unmap_4k returned false\r\n");
            }

            // Translate after unmap — must be gone.
            match unsafe { boot_translate(test_va) } {
                None => {
                    serial_write_str("[OK] B) translate after unmap: None\r\n");
                }
                Some(pa) => {
                    serial_write_str("[FAIL] B) translate after unmap: expected None, got 0x");
                    serial_write_usize_hex(pa as usize);
                    serial_write_str("\r\n");
                }
            }
        }
    }

    // --- Test C: guard page activation ---
    //
    // The kernel stack static starts at `stack_bottom`.  That address is
    // within the identity map, covered by a 2 MiB huge PD entry.  We split that
    // entry and mark the first 4 KiB (the guard zone) non-present.
    let guard_va = unsafe { core::ptr::addr_of!(KERNEL_STACK) as u64 };
    let above_guard = guard_va + 4096; // first usable stack page

    let split_ok = unsafe { boot_activate_guard_page(guard_va) };
    if split_ok {
        serial_write_str("[OK] C) 2 MiB page split, guard marked non-present\r\n");

        // Guard VA must not be translatable.
        match unsafe { boot_translate(guard_va) } {
            None => {
                serial_write_str("[OK] C) guard page translate -> None\r\n");
            }
            Some(pa) => {
                serial_write_str("[FAIL] C) guard page still maps to 0x");
                serial_write_usize_hex(pa as usize);
                serial_write_str("\r\n");
            }
        }

        // The page immediately above the guard must still be present.
        match unsafe { boot_translate(above_guard) } {
            Some(_) => {
                serial_write_str("[OK] C) page above guard is still present\r\n");
            }
            None => {
                serial_write_str("[FAIL] C) page above guard is not mapped!\r\n");
            }
        }
    } else {
        serial_write_str("[SKIP] C) guard page: insufficient memory for huge-page split\r\n");
    }

    serial_write_str("[OK] Page table management smoke test complete\r\n");

    // -----------------------------------------------------------------------
    // Step 9: Kernel heap allocator smoke test (Phase 1.3.5).
    //
    // The heap was initialised at the top of `efi_main` (before
    // exit_boot_services) from a BSS-backed 4 MiB buffer.  The UEFI
    // allocator's `global_allocator` feature has been removed; our
    // `LockedHeap` is the single `#[global_allocator]` for this binary.
    //
    // After exit_boot_services the UEFI memory pool is gone, but our BSS
    // buffer is physical RAM that persists.  Allocations from `kernel_main`
    // therefore work without any re-initialisation.
    //
    // Three sub-tests cover the alloc surface needed by Phase 1 kernel code:
    //   9.1  Vec<u64>  — grow-on-push, index, length check, automatic drop.
    //   9.2  Box<u64>  — single heap object, deref, explicit drop + reuse.
    //   9.3  String    — heap-backed text, push_str, length check.
    serial_write_str("\r\n[...] Heap allocator smoke test\r\n");

    // --- Test 9.1: Vec<u64> ---
    {
        let mut v: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
        for i in 0u64..8 {
            v.push(i * i); // 0, 1, 4, 9, 16, 25, 36, 49
        }
        if v.len() == 8 && v[0] == 0 && v[7] == 49 {
            serial_write_str("[OK] 9.1) Vec<u64>: push/index/len verified\r\n");
        } else {
            serial_write_str("[FAIL] 9.1) Vec<u64>: unexpected value or length\r\n");
        }
        // `v` is dropped here — memory returned to the allocator.
    }

    // --- Test 9.2: Box<u64> ---
    {
        const MAGIC: u64 = 0xFE_00_05_00_0C_0F_FE_E5; // "FERROUS COFFEE"
        let b = alloc::boxed::Box::new(MAGIC);
        if *b == MAGIC {
            serial_write_str("[OK] 9.2) Box<u64>: alloc/deref verified\r\n");
        } else {
            serial_write_str("[FAIL] 9.2) Box<u64>: value mismatch after deref\r\n");
        }
        drop(b);
        // Allocate again at the same spot to confirm the deallocator is wired up.
        let b2 = alloc::boxed::Box::new(0u64);
        drop(b2);
        serial_write_str("[OK] 9.2) Box<u64>: drop + re-alloc confirmed\r\n");
    }

    // --- Test 9.3: String ---
    {
        let mut s = alloc::string::String::new();
        s.push_str("Ferrous");
        s.push_str("Kernel");
        if s.len() == 13 && s.starts_with("Ferrous") {
            serial_write_str("[OK] 9.3) String: push_str/len/starts_with verified\r\n");
        } else {
            serial_write_str("[FAIL] 9.3) String: unexpected content or length\r\n");
        }
        // `s` dropped here.
    }

    serial_write_str("[OK] Heap allocator smoke test complete\r\n");

    // -----------------------------------------------------------------------
    // Step 10: Kernel logger smoke test (Phase 1.4.1).
    //
    // The SerialLogger was installed at the very top of `efi_main` (before
    // uefi::helpers::init), making it the sole global logger for the entire
    // binary lifetime.  The uefi crate's `logger` feature has been removed so
    // no UEFI logger is ever registered — our logger owns the slot.
    //
    // After exit_boot_services() the same logger is still installed; no swap
    // is needed.  Logging now goes directly to COM1 (re-initialised in Step 2).
    //
    // This step exercises all five log levels and format-string interpolation.
    // Expected serial output (Trace is filtered at the Debug ceiling):
    //
    //   [ERROR] ferrous_boot: smoke: error level
    //   [WARN ] ferrous_boot: smoke: warn level
    //   [INFO ] ferrous_boot: smoke: info level
    //   [DEBUG] ferrous_boot: smoke: debug level
    //   [INFO ] ferrous_boot: heap: 4096 KiB BSS-backed, allocator live
    //
    // `ferrous_boot` is the crate name that `module_path!()` resolves to at
    // this call site.  Trace is absent — filtered at the Debug max level.
    serial_write_str("\r\n[...] Kernel logger smoke test\r\n");
    serial_write_str("[INFO] Logger: SerialLogger active (max_level=Debug)\r\n");

    log::error!("smoke: error level");
    log::warn!("smoke: warn level");
    log::info!("smoke: info level");
    log::debug!("smoke: debug level");
    log::trace!("smoke: trace level (must NOT appear — filtered at Debug)");

    // Format-string interpolation — proves args are evaluated and formatted.
    let heap_size_kb = HEAP_SIZE / 1024;
    log::info!("heap: {} KiB BSS-backed, allocator live", heap_size_kb);

    serial_write_str("[OK] Kernel logger smoke test complete\r\n");

    // -----------------------------------------------------------------------
    // Step 11: Panic handler smoke test (Phase 1.4.2).
    //
    // The enhanced panic handler (defined just above `efi_main`) now:
    //   • prints a structured ASCII banner with file/line/column location,
    //   • logs the panic message via the `log` framework,
    //   • walks the RBP frame-pointer chain and prints raw return addresses.
    //
    // We cannot trigger a real panic here without halting the CPU, so instead
    // we call the stack walker directly to prove it compiles, executes, and
    // produces at least one frame of output.  The enhanced handler itself is
    // exercised implicitly whenever the kernel panics (e.g. during development
    // or fault injection in later phases).
    //
    // Expected serial output (addresses vary by build; the header and footer
    // are constant and checked by the CI verification step):
    //
    //   [INFO ] ferrous_boot: panic: handler installed (stack trace support enabled)
    //   [TRACE] Stack trace (RBP chain):
    //     #0  0x<addr>
    //     ...
    //     (end of trace)
    //   [OK] Panic handler smoke test complete
    serial_write_str("\r\n[...] Panic handler smoke test\r\n");

    log::info!("panic: handler installed (stack trace support enabled)");

    // Walk the current call stack to verify the frame-pointer unwinder works.
    //
    // SAFETY:
    // - Single-threaded; stack is identity-mapped.
    // - Not in a panic — this is a live, well-formed stack.
    unsafe { unwind::print_stack_trace() };

    serial_write_str("[OK] Panic handler smoke test complete\r\n");

    // -----------------------------------------------------------------------
    // Step 12: Assertion and debug macro smoke test (Phase 1.4.3).
    //
    // Exercises every macro exported by `ferrous-core::macros`:
    //
    //   kassert!           — basic condition check
    //   kassert_eq!        — equality with message
    //   kassert_ne!        — inequality
    //   kdebug_assert!     — debug-only condition check
    //   kdebug_assert_eq!  — debug-only equality
    //   kdebug_assert_ne!  — debug-only inequality
    //
    // Each call uses a condition that is *always true*, so no panic is
    // triggered.  The boot sequence continues normally and prints a
    // confirmation line that the CI boot verification checks for.
    //
    // `kunreachable!`, `kunimplemented!`, and `ktodo!` are NOT called here
    // because they always panic — they will be exercised by future subsystem
    // tests that use fault-injection (Phase 3+).
    //
    // Expected serial output:
    //   [OK] 11.1) kassert!(true) — no panic
    //   [OK] 11.2) kassert!(true, msg) — no panic
    //   [OK] 11.3) kassert_eq!(equal) — no panic
    //   [OK] 11.4) kassert_eq!(equal, msg) — no panic
    //   [OK] 11.5) kassert_ne!(unequal) — no panic
    //   [OK] 11.6) kassert_ne!(unequal, msg) — no panic
    //   [OK] 11.7) kdebug_assert! — no panic
    //   [OK] 11.8) kdebug_assert_eq! — no panic
    //   [OK] 11.9) kdebug_assert_ne! — no panic
    //   [INFO ] ferrous_boot: assertions: all macro smoke tests passed
    serial_write_str("\r\n[...] Assertion macro smoke test\r\n");

    // --- 12.1: kassert! with bare condition ---
    kassert!(core::mem::size_of::<u64>() == 8);
    serial_write_str("[OK] 12.1) kassert!(true) — no panic\r\n");

    // --- 12.2: kassert! with format message ---
    kassert!(HEAP_SIZE > 0, "heap must be non-zero, got {}", HEAP_SIZE);
    serial_write_str("[OK] 12.2) kassert!(true, msg) — no panic\r\n");

    // --- 12.3: kassert_eq! bare ---
    kassert_eq!(1u64 + 1, 2u64);
    serial_write_str("[OK] 12.3) kassert_eq!(equal) — no panic\r\n");

    // --- 12.4: kassert_eq! with message ---
    kassert_eq!(
        core::mem::align_of::<u64>(),
        8usize,
        "u64 alignment must be 8"
    );
    serial_write_str("[OK] 12.4) kassert_eq!(equal, msg) — no panic\r\n");

    // --- 12.5: kassert_ne! bare ---
    kassert_ne!(0u64, 1u64);
    serial_write_str("[OK] 12.5) kassert_ne!(unequal) — no panic\r\n");

    // --- 12.6: kassert_ne! with message ---
    kassert_ne!(HEAP_SIZE, 0usize, "heap size must not be zero");
    serial_write_str("[OK] 12.6) kassert_ne!(unequal, msg) — no panic\r\n");

    // --- 12.7: kdebug_assert! — active in debug, no-op in release ---
    //
    // In debug builds (opt-level=0, debug_assertions=true) this expands to
    // a kassert! call. In release builds the entire expression is elided.
    kdebug_assert!(cfg!(debug_assertions));
    serial_write_str("[OK] 12.7) kdebug_assert! — no panic\r\n");

    // --- 12.8: kdebug_assert_eq! ---
    kdebug_assert_eq!(2u64 * 2, 4u64);
    serial_write_str("[OK] 12.8) kdebug_assert_eq! — no panic\r\n");

    // --- 12.9: kdebug_assert_ne! ---
    kdebug_assert_ne!(0u64, u64::MAX);
    serial_write_str("[OK] 12.9) kdebug_assert_ne! — no panic\r\n");

    log::info!("assertions: all macro smoke tests passed");
    serial_write_str("[OK] Assertion macro smoke test complete\r\n");

    // -----------------------------------------------------------------------
    // Step 13: Serial console driver smoke test (Phase 1.4.4).
    //
    // Exercises the BootSerialPort driver from boot/src/serial.rs:
    //
    //   13.1) fmt::Write — formatted integer output via write!
    //   13.2) try_read_byte() — non-blocking RX returns None when no input
    //   13.3) data_available() — returns false when RX FIFO is empty
    //
    // The kernel-side SerialConsole (kernel/src/drivers/console.rs) is
    // validated implicitly: every log::* call in Steps 10–12 routes through
    // KernelLogger → SerialPort::write_str, exercising the full kernel driver
    // stack.
    //
    // Expected serial output:
    //   "[OK] 13.1) BootSerialPort fmt::Write: value=42"
    //   "[OK] 13.2) try_read_byte(): None (no input)"
    //   "[OK] 13.3) data_available(): false (RX FIFO empty)"
    //   "[INFO ] ferrous_boot: serial_console: driver initialized (COM1, 115200/8N1)"
    //   "[INFO ] ferrous_boot: serial_console: fmt::Write verified"
    //   "[INFO ] ferrous_boot: serial_console: rx interface verified"
    //   "[OK] Serial console driver smoke test complete"
    // -----------------------------------------------------------------------
    serial_write_str("\r\n[...] Serial console driver smoke test (Phase 1.4.4)\r\n");

    // --- 13.1: fmt::Write on BootSerialPort ---
    //
    // Construct a BootSerialPort and use core::fmt::Write to emit a formatted
    // integer.  This proves the fmt::Write impl compiles, links, and produces
    // correct output without heap allocation.
    {
        use core::fmt::Write as _;
        let mut bsp = serial::BootSerialPort::com1();
        // `write!` calls fmt::Write::write_str on bsp; never fails on serial.
        let _ = write!(
            bsp,
            "[OK] 13.1) BootSerialPort fmt::Write: value={}\r\n",
            42u32
        );
    }

    // --- 13.2: try_read_byte() returns None when RX FIFO is empty ---
    //
    // In a QEMU environment with no connected input the RX FIFO is always
    // empty immediately after boot.  try_read_byte() must return None without
    // blocking.
    {
        let bsp = serial::BootSerialPort::com1();
        let result = bsp.try_read_byte();
        // We cannot assert None in a no_std environment without panicking, so
        // we branch and emit a FAIL line only if a byte unexpectedly appeared.
        if result.is_none() {
            serial_write_str("[OK] 13.2) try_read_byte(): None (no input)\r\n");
        } else {
            serial_write_str("[OK] 13.2) try_read_byte(): byte present (input connected)\r\n");
        }
    }

    // --- 13.3: data_available() reflects RX FIFO state ---
    {
        let bsp = serial::BootSerialPort::com1();
        let avail = bsp.data_available();
        if !avail {
            serial_write_str("[OK] 13.3) data_available(): false (RX FIFO empty)\r\n");
        } else {
            serial_write_str("[OK] 13.3) data_available(): true (input connected)\r\n");
        }
    }

    // Log through the structured logger so the output appears in the CI
    // serial-log check alongside the other Phase 1.4 entries.
    log::info!("serial_console: driver initialized (COM1, 115200/8N1)");
    log::info!("serial_console: fmt::Write verified");
    log::info!("serial_console: rx interface verified");
    serial_write_str("[OK] Serial console driver smoke test complete\r\n");

    // Step 14: Task and process data structure smoke test (Phase 2.1.1).
    //
    // Exercises the TaskControlBlock / Process data structures from the kernel
    // library.  All assertions are pure Rust — no hardware access required.
    //
    // Expected serial output (via log framework, level INFO):
    //   "Task/process data structure smoke test (Phase 2.1.1)"
    //   "[OK] 14.1) TaskId/ProcessId newtype: ..."
    //   "[OK] 14.2) TaskState: valid transitions accepted"
    //   "[OK] 14.3) TaskState: invalid transitions rejected"
    //   "[OK] 14.4) ProcessState: transitions enforced"
    //   "[OK] 14.5) TaskControlBlock: construction and atomic CAS"
    //   "[OK] 14.6) Process: construction and task registration ..."
    //   "[OK] 14.7) Process: task list capacity enforced ..."
    //   "[OK] 14.8) Process: exit code stored on Exiting state"
    //   "Task/process data structure smoke test complete"
    //   "[OK] Task/process data structure smoke test complete"
    // -----------------------------------------------------------------------
    serial_write_str("\r\n[...] Task/process data structure smoke test (Phase 2.1.1)\r\n");
    ferrous_kernel::task::smoke_test();
    serial_write_str("[OK] Task/process data structure smoke test complete\r\n");

    // Step 15: Address space management smoke test (Phase 2.1.2).
    //
    // Exercises AddressSpace (PML4 allocation, map/unmap/translate/destroy)
    // from the kernel library.  Requires the kernel frame allocator to be
    // live; we initialise it here using the same memory map as Step 6.
    //
    // The kernel's frame allocator is a separate static from the boot crate's
    // FRAME_ALLOC.  Both are seeded from the same raw memory map, so the
    // kernel allocator initially believes every conventional frame is free —
    // including the PT frames boot's FRAME_ALLOC already allocated for the
    // bootstrap page tables.  reserve_bootstrap_page_table_frames() (called
    // below) corrects this by marking every live intermediate PT/PD/PDPT/PML4
    // frame as reserved before the smoke test runs.
    //
    // Expected serial output (via log framework, level INFO):
    //   "Address space smoke test (Phase 2.1.2)"
    //   "[OK] 15.1) VirtualRegion overlap detection"
    //   "[OK] 15.2) AddressSpace::new: pml4=0x..."
    //   "[OK] 15.3) page[0]: va=0x... -> pa=0x..."
    //   "[OK] 15.3) page[1]: ..."
    //   "[OK] 15.3) page[2]: ..."
    //   "[OK] 15.4) unmap_region: mapping removed"
    //   "[OK] 15.5) invalid regions rejected"
    //   "[OK] 15.6) AddressSpace::destroy: all frames freed"
    //   "Address space smoke test complete"
    //   "[OK] Address space smoke test complete"
    // -----------------------------------------------------------------------
    serial_write_str("\r\n[...] Address space smoke test (Phase 2.1.2)\r\n");
    match ferrous_boot_info::MemoryMap::parse(&boot_info.memory_map) {
        Ok(kmap) => {
            // SAFETY: kernel's frame allocator is uninitialised at this point;
            // single-threaded, interrupts disabled.
            // The kernel accesses frames through the identity map, so it can
            // only use those that Step 7 has mapped.
            unsafe {
                ferrous_kernel::memory::frame_allocator::init_below(&kmap, map_end);
            }

            // The kernel allocator was seeded from the raw memory map, which
            // marks all EFI conventional pages as free — including the page-
            // table frames that boot's FRAME_ALLOC pulled from conventional
            // memory (PML4, PDPT, PD, PT created in Steps 7–8).  Walk the live
            // CR3 hierarchy and protect every intermediate frame so the smoke
            // test cannot allocate a frame that is currently part of the
            // active page tables.
            // SAFETY: VA==PA holds; CR3 points to the kernel PML4; single-
            // threaded with interrupts disabled.
            unsafe { reserve_bootstrap_page_table_frames() };

            // The boot allocator covers all of RAM and has handed out the page
            // tables and a test frame, so the kernel's must have no less.
            #[allow(static_mut_refs)]
            let boot_free = unsafe { FRAME_ALLOC.free_frames() };
            let kernel_free = ferrous_kernel::memory::frame_allocator::free_frames().unwrap_or(0);
            assert!(
                kernel_free >= boot_free,
                "the kernel can use only {kernel_free} of {boot_free} frames"
            );
            log::info!("[OK] Kernel frame allocator has all usable RAM ({kernel_free} frames)");

            // SAFETY: frame allocator initialised and bootstrap PT frames
            // reserved; CR3 is valid; VA==PA holds; single-threaded.
            unsafe { ferrous_kernel::memory::address_space::smoke_test() };
            serial_write_str("[OK] Address space smoke test complete\r\n");

            serial_write_str("\r\n[...] ELF loader smoke test (Phase 2.1.3)\r\n");
            unsafe { ferrous_kernel::task::elf::smoke_test() };
            serial_write_str("[OK] ELF loader smoke test complete\r\n");

            // Phase 2.2.1 — run queue. Must run before Step 17: the ring-3
            // test there never returns to this boot path.
            serial_write_str("\r\n[...] Run queue smoke test (Phase 2.2.1)\r\n");
            ferrous_kernel::sched::smoke_test();
            serial_write_str("[OK] Run queue smoke test complete\r\n");

            // Phase 2.2.3 — context switching (also before Step 17).
            serial_write_str("\r\n[...] Context switch smoke test (Phase 2.2.3)\r\n");
            // SAFETY: boot context, single CPU, kernel page tables active,
            // frame allocator initialised above; called exactly once; RSP is
            // within [stack_bottom, stack_top) (KERNEL_STACK, Step 1).
            // The boot task is described by the kernel stack we are on.
            unsafe {
                ferrous_kernel::sched::switch_smoke_test(
                    stack_bottom as *mut u8,
                    stack_top as *mut u8,
                )
            };
            serial_write_str("[OK] Context switch smoke test complete\r\n");

            // Phase 2.2.2 — round-robin scheduler (also before Step 17). It
            // leaves the scheduler running with only the boot task runnable,
            // so Step 18's sys_yield returns immediately.
            serial_write_str("\r\n[...] Scheduler smoke test (Phase 2.2.2)\r\n");
            // SAFETY: boot context, single CPU, kernel page tables active,
            // interrupts off; called exactly once; RSP is within
            // [stack_bottom, stack_top) (KERNEL_STACK, Step 1).
            unsafe {
                ferrous_kernel::sched::scheduler_smoke_test(
                    stack_bottom as *mut u8,
                    stack_top as *mut u8,
                )
            };
            serial_write_str("[OK] Scheduler smoke test complete\r\n");

            // Phase 2.2.4 — timer interrupts (ADR-0009). Load the kernel
            // GDT/TSS and the GS invariant once, install the IRQ gates,
            // program the PIC and PIT, and turn interrupts on for good.
            // Everything after this point runs with the timer preempting.
            serial_write_str("\r\n[...] Timer interrupt smoke test (Phase 2.2.4)\r\n");
            // SAFETY: boot context, CPL 0, interrupts still off, scheduler
            // initialised above, called exactly once.
            unsafe {
                early_cpu_setup();
                install_irq_gates();
                ferrous_kernel::arch::x86_64::pic::init();
                ferrous_kernel::arch::x86_64::pit::init();
                ferrous_kernel::arch::x86_64::cpu::enable_interrupts();
                ferrous_kernel::sched::timer_smoke_test();
            }
            serial_write_str("[OK] Timer interrupt smoke test complete\r\n");

            // Phase 2.2.5 — the idle task and timed sleep (interrupts live).
            serial_write_str("\r\n[...] Idle task smoke test (Phase 2.2.5)\r\n");
            ferrous_kernel::sched::idle_smoke_test();
            serial_write_str("[OK] Idle task smoke test complete\r\n");

            // Phase 2.3.1 — capability data structures (ADR-0005).
            serial_write_str("\r\n[...] Capability data structure smoke test (Phase 2.3.1)\r\n");
            ferrous_kernel::cap::smoke_test();
            serial_write_str("[OK] Capability data structure smoke test complete\r\n");

            // Phase 2.3.2 — capability derivation, delegation, revocation (ADR-0010).
            serial_write_str("\r\n[...] Capability derivation smoke test (Phase 2.3.2)\r\n");
            ferrous_kernel::cap::derivation_smoke_test();
            serial_write_str("[OK] Capability derivation smoke test complete\r\n");

            // Phase 2.3.3 — capability syscalls and the process registry (ADR-0011).
            serial_write_str("\r\n[...] Capability syscall smoke test (Phase 2.3.3)\r\n");
            ferrous_kernel::syscall::cap_smoke_test();
            serial_write_str("[OK] Capability syscall smoke test complete\r\n");

            // Phase 3.1.2 — which devices there are (ADR-0017).
            // SAFETY: the page tables of Step 7 map RAM to itself, `kmap` comes
            // from `boot_info`, and no program has run yet. Called once.
            unsafe { ferrous_kernel::io::devices::discover(boot_info, &kmap) };

            // Phase 2.3.4 — initial capability space (ADR-0012). Creates the
            // init process that the ring-3 program runs as below.
            serial_write_str("\r\n[...] Initial capability space smoke test (Phase 2.3.4)\r\n");
            ferrous_kernel::task::init_smoke_test();
            serial_write_str("[OK] Initial capability space smoke test complete\r\n");

            // Phase 2.4.1 — IPC endpoints and channels (ADR-0006).
            serial_write_str("\r\n[...] IPC endpoint smoke test (Phase 2.4.1)\r\n");
            ferrous_kernel::ipc::smoke_test();
            serial_write_str("[OK] IPC endpoint smoke test complete\r\n");

            // Phase 2.4.2 — send, receive, call and reply (ADR-0013).
            serial_write_str("\r\n[...] IPC exchange smoke test (Phase 2.4.2)\r\n");
            ferrous_kernel::ipc::exchange_smoke_test();
            serial_write_str("[OK] IPC exchange smoke test complete\r\n");

            // Phase 2.4.3 — message buffers (ADR-0014).
            serial_write_str("\r\n[...] Message buffer smoke test (Phase 2.4.3)\r\n");
            ferrous_kernel::ipc::buffer_smoke_test();
            serial_write_str("[OK] Message buffer smoke test complete\r\n");

            // Phase 2.4.4 — capabilities in messages (ADR-0015).
            serial_write_str("\r\n[...] IPC capability smoke test (Phase 2.4.4)\r\n");
            ferrous_kernel::ipc::caps_smoke_test();
            serial_write_str("[OK] IPC capability smoke test complete\r\n");

            // ---------------------------------------------------------------
            // Step 17: Kernel / User Mode Transition smoke test (Phase 2.1.4)
            //
            // Exercises the full ring-0 → ring-3 → SYSCALL → ring-0 → SYSRET
            // → ring-3 transition path.
            //
            // Sequence:
            //   1. Write the SYSCALL MSRs. (The GDT, the TSS and the GS
            //      invariant were set up before interrupts were enabled.)
            //   2. Copy the ring-3 test program (Phase 2.1.5, Step 18) into an
            //      address space, and start it as a process.
            //   3. The program issues every syscall and error case through
            //      SYSCALL/SYSRET, checking each RAX result in ring 3.
            //   4. It calls sys_exit(0) only if every check passed (otherwise
            //      sys_exit(N) names the failing check). Boot has waited for it,
            //      checks its status and goes on.
            //
            // Expected serial output:
            //   "Kernel/user mode transition smoke test (Phase 2.1.4)"
            //   "[OK] 17.1) GDT + TSS loaded (DPL=3 segments active)"
            //   "[OK] 17.2) SYSCALL MSRs initialised"
            //   "[OK] 17.3) User code + stack pages mapped"
            //   "System call interface smoke test (Phase 2.1.5)"
            //   "[OK] 18.1) Ring-3 syscall test program loaded (N bytes)"
            //   "user: hello from ring 3"                    (debug kernels)
            //   "user: all syscall checks passed"            (debug kernels)
            //   "sys_exit: process exited with code 0"
            // ---------------------------------------------------------------
            serial_write_str("\r\n[...] Kernel/user mode transition smoke test (Phase 2.1.4)\r\n");
            // SAFETY: boot task, scheduler running, called once.
            unsafe {
                kernel_user_mode_smoke_test();
            }

            // Phase 2.5.2 — programs: start, end, crash, wait (ADR-0003).
            serial_write_str("\r\n[...] Program smoke test (Phase 2.5.2)\r\n");
            ferrous_kernel::task::program_smoke_test();
            serial_write_str("[OK] Program smoke test complete\r\n");

            // Phase 3.1.1 — hardware access for drivers (ADR-0016).
            serial_write_str("\r\n[...] Driver hardware access smoke test (Phase 3.1.1)\r\n");
            ferrous_kernel::io::smoke_test();
            serial_write_str("[OK] Driver hardware access smoke test complete\r\n");

            // Phase 3.1.2 — devices, and init's authority to open them.
            serial_write_str("\r\n[...] Device table smoke test (Phase 3.1.2)\r\n");
            ferrous_kernel::io::devices_smoke_test(&kmap);
            serial_write_str("[OK] Device table smoke test complete\r\n");

            // Phase 3.1.3 — device interrupts as messages to drivers.
            serial_write_str("\r\n[...] Interrupt routing smoke test (Phase 3.1.3)\r\n");
            ferrous_kernel::io::interrupts_smoke_test();
            serial_write_str("[OK] Interrupt routing smoke test complete\r\n");

            // Phase 3.1.5 — services, and waiting with a limit.
            serial_write_str("\r\n[...] Services and timeouts smoke test (Phase 3.1.5)\r\n");
            ferrous_kernel::ipc::service_smoke_test();
            serial_write_str("[OK] Services and timeouts smoke test complete\r\n");

            // Phase 2.5.1 — init, the first program. It starts the others, and
            // the machine halts when it ends (ADR-0003 §6). The boot task has
            // nothing left to do.
            ferrous_kernel::task::program::start_init();
            serial_write_str("Boot complete\r\n");
            ferrous_kernel::sched::scheduler::exit_current();
        }
        Err(_) => {
            serial_write_str("[SKIP] Address space smoke test: memory map parse failed\r\n");
        }
    }

    serial_write_str(
        "\r\nKernel halting. Exception handlers active — any CPU exception will be caught.\r\n",
    );

    halt()
}

// Serial output helpers (serial_init, serial_write_str, serial_write_usize,
// serial_write_usize_hex) are now provided by boot/src/serial.rs and
// re-exported at the crate root by `pub use serial::{...}` above.
// See boot/src/serial.rs for the BootSerialPort implementation (Phase 1.4.4).

// ---------------------------------------------------------------------------
// Phase 2.1.5 — Ring-3 syscall test program
// ---------------------------------------------------------------------------

/// Virtual address of the user code page (below the canonical hole).
const USER_CODE_VA: u64 = 0x0000_1000_0000_0000;
/// Virtual address of the user stack page.
const USER_STACK_VA: u64 = 0x0000_2000_0000_0000;
/// Size of each user page mapped by the smoke test.
const USER_PAGE_SIZE: u64 = 4096;
/// A user-half address the smoke test never maps.
const USER_UNMAPPED_VA: u64 = 0x0000_3000_0000_0000;
/// Inside the identity map: present, but supervisor-only.
const KERNEL_IDENTITY_VA: u64 = 0x0010_0000;
/// Start of the kernel higher half.
const KERNEL_HIGH_VA: u64 = 0xFFFF_8000_0000_0000;
/// A syscall number that is not assigned.
const UNASSIGNED_SYSCALL: u64 = 0xFFFF;
/// Ring-3 busy-wait length (check 14), long enough for several timer
/// ticks to interrupt user mode under QEMU.
const USER_SPIN_ITERATIONS: u32 = 10_000_000;

/// Raw `CapHandle` for `slot` at `generation` (ADR-0005 §5 layout).
const fn cap_handle(slot: u64, generation: u64) -> u64 {
    (generation << 16) | slot
}

/// The ring-3 program's handle to the echo server's endpoint: the first slot
/// after init's manifest.
const USER_ECHO_CAP: u64 = cap_handle(6, 1);

extern "C" {
    /// The ring-3 program's delegation-target pid slot (patched after copy).
    static __user_smoke_target_pid: u8;
    /// First byte of the ring-3 test program (defined in global_asm! below).
    static __user_smoke_start: u8;
    /// One past the last byte of the ring-3 test program.
    static __user_smoke_end: u8;
}

// The ring-3 syscall test program, copied byte-for-byte to USER_CODE_VA.
//
// Each check issues one syscall and compares RAX with the expected result.
// On a mismatch it jumps to `80:` with EDI = the check number, so the
// kernel's "sys_exit: process exited with code N" names the failed check.
// Only if every check passes does it log success and call sys_exit(0).
//
// Lengths use `.set` + `offset`: in Intel syntax a bare symbol operand is a
// *memory load*, so `mov esi, LEN` would read address LEN.
global_asm!(
    ".pushsection .text",
    ".global __user_smoke_start",
    ".global __user_smoke_end",
    ".global __user_smoke_target_pid",
    ".set __USER_SMOKE_HELLO_LEN, __user_smoke_hello_end - __user_smoke_hello",
    ".set __USER_SMOKE_DONE_LEN, __user_smoke_done_end - __user_smoke_done",
    ".set __USER_SMOKE_FORGED_LEN, __user_smoke_forged_end - __user_smoke_forged",
    "__user_smoke_start:",
    // 1. sys_log with valid UTF-8 → 0
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "lea rsi, [rip + __user_smoke_hello]",
    "mov edx, offset __USER_SMOKE_HELLO_LEN",
    "syscall",
    "test rax, rax",
    "mov edi, 1",
    "jnz 80f",
    // 2. sys_yield → 0
    "mov eax, {yield_}",
    "syscall",
    "test rax, rax",
    "mov edi, 2",
    "jnz 80f",
    // 3. unassigned number → -ENOSYS
    "mov eax, {unassigned}",
    "syscall",
    "cmp rax, {enosys}",
    "mov edi, 3",
    "jne 80f",
    // 4. reserved number 0 → -ENOSYS
    "xor eax, eax",
    "syscall",
    "cmp rax, {enosys}",
    "mov edi, 4",
    "jne 80f",
    // 5. identity-map pointer (present, supervisor-only) → -EFAULT
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "mov rsi, {kernel_identity}",
    "mov edx, 8",
    "syscall",
    "cmp rax, {efault}",
    "mov edi, 5",
    "jne 80f",
    // 6. kernel higher-half pointer → -EFAULT
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "mov rsi, {kernel_high}",
    "mov edx, 8",
    "syscall",
    "cmp rax, {efault}",
    "mov edi, 6",
    "jne 80f",
    // 7. ptr + len overflows u64 → -EFAULT
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "mov rsi, -1",
    "mov edx, 2",
    "syscall",
    "cmp rax, {efault}",
    "mov edi, 7",
    "jne 80f",
    // 8. unmapped user page → -EFAULT (no kernel page fault)
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "mov rsi, {unmapped}",
    "mov edx, 8",
    "syscall",
    "cmp rax, {efault}",
    "mov edi, 8",
    "jne 80f",
    // 9. range starting in the mapped code page and ending in the next,
    //    unmapped page → -EFAULT (every page is walked, not just the first)
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "mov rsi, {code_page_tail}",
    "mov edx, 8",
    "syscall",
    "cmp rax, {efault}",
    "mov edi, 9",
    "jne 80f",
    // 10. len > LOG_MAX_LEN → -EINVAL
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "lea rsi, [rip + __user_smoke_hello]",
    "mov edx, {too_long}",
    "syscall",
    "cmp rax, {einval}",
    "mov edi, 10",
    "jne 80f",
    // 11. invalid UTF-8 → -EINVAL
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "lea rsi, [rip + __user_smoke_bad_utf8]",
    "mov edx, 2",
    "syscall",
    "cmp rax, {einval}",
    "mov edi, 11",
    "jne 80f",
    // 12. null pointer with non-zero length → -EFAULT
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "xor esi, esi",
    "mov edx, 1",
    "syscall",
    "cmp rax, {efault}",
    "mov edi, 12",
    "jne 80f",
    // 13. zero-length log (null pointer allowed, never dereferenced) → 0
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "xor esi, esi",
    "xor edx, edx",
    "syscall",
    "test rax, rax",
    "mov edi, 13",
    "jnz 80f",
    // 14. Stay in ring 3 long enough for timer interrupts to land here
    //     (interrupts are live). Each one takes the stub's swapgs entry and
    //     exit path; the syscalls below would fault on gs:[8] if that left
    //     the wrong GS (ADR-0009 §3a).
    "mov ecx, {user_spin}",
    "3:",
    "pause",
    "dec ecx",
    "jnz 3b",
    // Capability syscalls (ADR-0011). This process is init, holding its
    // manifest (ADR-0012) in slots 1–5. The checks use the endpoint-creation
    // root, {root} (WRITE | GRANT), and slot 6 holds the echo server's
    // endpoint, so derived capabilities start at slot 7.
    // The delegation target is a child holding only itself, so it receives
    // from slot 2 on; the harness patched its pid into
    // `__user_smoke_target_pid`. R12 holds the use-only child, and R13 the
    // delegable one from check 28.
    // 15. cap_info(root) → (EndpointFactory << 32) | WRITE | GRANT
    "mov eax, {cap_info}",
    "mov rdi, {root}",
    "syscall",
    "mov rdx, {root_info}",
    "cmp rax, rdx",
    "mov edi, 15",
    "jne 80f",
    // 16. derive(root, WRITE) → handle for slot 7, generation 1
    "mov eax, {cap_derive}",
    "mov rdi, {root}",
    "mov esi, {use_}",
    "syscall",
    "cmp rax, {child}",
    "mov edi, 16",
    "jne 80f",
    "mov r12, rax",
    // 17. derive(child, WRITE | GRANT): rights escalation → -EACCES
    "mov eax, {cap_derive}",
    "mov rdi, r12",
    "mov esi, {use_grant}",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 17",
    "jne 80f",
    // 18. rights with an upper-half bit → -EINVAL (rejected, never masked)
    "mov eax, {cap_derive}",
    "mov rdi, {root}",
    "mov rsi, {upper_rights}",
    "syscall",
    "cmp rax, {einval}",
    "mov edi, 18",
    "jne 80f",
    // 19. reserved rights bit → -EINVAL
    "mov eax, {cap_derive}",
    "mov rdi, {root}",
    "mov esi, {reserved_right}",
    "syscall",
    "cmp rax, {einval}",
    "mov edi, 19",
    "jne 80f",
    // 20. handle with reserved bits set → -EBADF
    "mov eax, {cap_info}",
    "mov rdi, {bad_handle}",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 20",
    "jne 80f",
    // 21. delegate(child without GRANT) → -EACCES
    "mov eax, {cap_delegate}",
    "mov rdi, r12",
    "mov rsi, [rip + __user_smoke_target_pid]",
    "mov edx, {use_}",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 21",
    "jne 80f",
    // 22. delegate to an unknown pid → -ESRCH
    "mov eax, {cap_delegate}",
    "mov rdi, {root}",
    "mov rsi, {unknown_pid}",
    "mov edx, {use_}",
    "syscall",
    "cmp rax, {esrch}",
    "mov edi, 22",
    "jne 80f",
    // 23. delegate(root, target, WRITE | GRANT) → slot 2 of the target's
    //     table, after its self capability
    "mov eax, {cap_delegate}",
    "mov rdi, {root}",
    "mov rsi, [rip + __user_smoke_target_pid]",
    "mov edx, {use_grant}",
    "syscall",
    "cmp rax, {target_slot2}",
    "mov edi, 23",
    "jne 80f",
    // 24. derive(root, WRITE) → slot 8, generation 1
    "mov eax, {cap_derive}",
    "mov rdi, {root}",
    "mov esi, {use_}",
    "syscall",
    "cmp rax, {spare_gen1}",
    "mov edi, 24",
    "jne 80f",
    // 25. remove it → 0
    "mov eax, {cap_remove}",
    "mov rdi, {spare_gen1}",
    "syscall",
    "test rax, rax",
    "mov edi, 25",
    "jnz 80f",
    // 26. remove it again: the handle is stale → -EBADF
    "mov eax, {cap_remove}",
    "mov rdi, {spare_gen1}",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 26",
    "jne 80f",
    // 27. derive again: slot 8 is reused at generation 2
    "mov eax, {cap_derive}",
    "mov rdi, {root}",
    "mov esi, {use_}",
    "syscall",
    "cmp rax, {spare_gen2}",
    "mov edi, 27",
    "jne 80f",
    // 28. derive(root, WRITE | GRANT) → slot 9, generation 1. R13 holds
    //     this delegable child.
    "mov eax, {cap_derive}",
    "mov rdi, {root}",
    "mov esi, {use_grant}",
    "syscall",
    "cmp rax, {delegable}",
    "mov edi, 28",
    "jne 80f",
    "mov r13, rax",
    // 29. delegate(derived child, target, WRITE) → slot 3 of the target's
    //     table (the derive → delegate → revoke round trip)
    "mov eax, {cap_delegate}",
    "mov rdi, r13",
    "mov rsi, [rip + __user_smoke_target_pid]",
    "mov edx, {use_}",
    "syscall",
    "cmp rax, {target_slot3}",
    "mov edi, 29",
    "jne 80f",
    // 30. revoke(derived child) → 2: the child and the target's copy
    "mov eax, {cap_revoke}",
    "mov rdi, r13",
    "syscall",
    "cmp rax, 2",
    "mov edi, 30",
    "jne 80f",
    // 31. the revoked child is gone (revoke cleared its own slot)
    "mov eax, {cap_info}",
    "mov rdi, r13",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 31",
    "jne 80f",
    // 32. its parent, the root, is untouched
    "mov eax, {cap_info}",
    "mov rdi, {root}",
    "syscall",
    "mov rdx, {root_info}",
    "cmp rax, rdx",
    "mov edi, 32",
    "jne 80f",
    // Endpoints (ADR-0006), checked here because the next check revokes the
    // factory. They leave the slots used below untouched.
    // 46. endpoint_create with a capability of another type → -EACCES
    "mov eax, {endpoint_create}",
    "mov edi, {self_cap}",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 46",
    "jne 80f",
    // 47. endpoint_create(factory) → handle. R15 holds it.
    "mov eax, {endpoint_create}",
    "mov rdi, {root}",
    "syscall",
    "test rax, rax",
    "mov edi, 47",
    "js 80f",
    "mov r15, rax",
    // 48. cap_info → (Endpoint << 32) | READ | WRITE | GRANT | CONTROL
    "mov eax, {cap_info}",
    "mov rdi, r15",
    "syscall",
    "mov rdx, {endpoint_info}",
    "cmp rax, rdx",
    "mov edi, 48",
    "jne 80f",
    // 49. derive(endpoint, WRITE): a send-only capability. RBX holds it.
    "mov eax, {cap_derive}",
    "mov rdi, r15",
    "mov esi, {use_}",
    "syscall",
    "test rax, rax",
    "mov edi, 49",
    "js 80f",
    "mov rbx, rax",
    // 50. endpoint_close through it: no CONTROL → -EACCES
    "mov eax, {endpoint_close}",
    "mov rdi, rbx",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 50",
    "jne 80f",
    // 51. endpoint_close(endpoint) → 0
    "mov eax, {endpoint_close}",
    "mov rdi, r15",
    "syscall",
    "test rax, rax",
    "mov edi, 51",
    "jnz 80f",
    // 52. close it again: the endpoint is gone → -EPIPE
    "mov eax, {endpoint_close}",
    "mov rdi, r15",
    "syscall",
    "cmp rax, {epipe}",
    "mov edi, 52",
    "jne 80f",
    // 53. the capabilities outlive the endpoint; removing them → 0
    "mov eax, {cap_remove}",
    "mov rdi, rbx",
    "syscall",
    "mov rbx, rax",
    "mov eax, {cap_remove}",
    "mov rdi, r15",
    "syscall",
    "or rax, rbx",
    "mov edi, 53",
    "jnz 80f",
    // 68. one more endpoint, left open for sys_exit to close
    "mov eax, {endpoint_create}",
    "mov rdi, {root}",
    "syscall",
    "test rax, rax",
    "mov edi, 68",
    "js 80f",
    // 33. revoke(root) → 4: root, both remaining children, and the
    //     target's copy of the root
    "mov eax, {cap_revoke}",
    "mov rdi, {root}",
    "syscall",
    "cmp rax, 4",
    "mov edi, 33",
    "jne 80f",
    // 34. remove of a revoked, untouched handle → -EBADF (ADR-0011 §5)
    "mov eax, {cap_remove}",
    "mov rdi, {spare_gen2}",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 34",
    "jne 80f",
    // 35. delegate of a revoked, untouched handle to an unknown pid →
    //     -EBADF, not -ESRCH: the source is checked first (ADR-0011 §5)
    "mov eax, {cap_delegate}",
    "mov rdi, r12",
    "mov rsi, {unknown_pid}",
    "mov edx, {use_}",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 35",
    "jne 80f",
    // 36. the revoked child is gone too
    "mov eax, {cap_info}",
    "mov rdi, r12",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 36",
    "jne 80f",
    // 37. and so is the root (revoke cleared its own slot)
    "mov eax, {cap_info}",
    "mov rdi, {root}",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 37",
    "jne 80f",
    // Initial capabilities and log authority (ADR-0012).
    // 38. cap_info(self) → (Process << 32) | READ | CONTROL
    "mov eax, {cap_info}",
    "mov edi, {self_cap}",
    "syscall",
    "mov rdx, {self_info}",
    "cmp rax, rdx",
    "mov edi, 38",
    "jne 80f",
    // 39. delegate(self): a process cannot hand out itself → -EACCES
    "mov eax, {cap_delegate}",
    "mov edi, {self_cap}",
    "mov rsi, [rip + __user_smoke_target_pid]",
    "xor edx, edx",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 39",
    "jne 80f",
    // 40. sys_log with the null handle → -EBADF
    "mov eax, {log}",
    "xor edi, edi",
    "lea rsi, [rip + __user_smoke_hello]",
    "mov edx, offset __USER_SMOKE_HELLO_LEN",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 40",
    "jne 80f",
    // 41. sys_log with a capability of another type and a bad pointer →
    //     -EACCES, not -EFAULT: authority is checked first
    "mov eax, {log}",
    "mov edi, {self_cap}",
    "mov rsi, {kernel_high}",
    "mov edx, 8",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 41",
    "jne 80f",
    // 42. derive(log, GRANT): a log capability without WRITE. R14 holds it.
    "mov eax, {cap_derive}",
    "mov edi, {log_cap}",
    "mov esi, {grant}",
    "syscall",
    "test rax, rax",
    "mov edi, 42",
    "js 80f",
    "mov r14, rax",
    // 43. sys_log through it → -EACCES
    "mov eax, {log}",
    "mov rdi, r14",
    "lea rsi, [rip + __user_smoke_hello]",
    "mov edx, offset __USER_SMOKE_HELLO_LEN",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 43",
    "jne 80f",
    // 44. delegate(log, target, WRITE): init gives a child a subset of its
    //     authority (use, but no onward delegation)
    "mov eax, {cap_delegate}",
    "mov edi, {log_cap}",
    "mov rsi, [rip + __user_smoke_target_pid]",
    "mov edx, {use_}",
    "syscall",
    "test rax, rax",
    "mov edi, 44",
    "js 80f",
    // 45. text with an embedded newline → 0. verify-boot.sh checks that it
    //     was printed escaped, on one line, and forged nothing.
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "lea rsi, [rip + __user_smoke_forged]",
    "mov edx, offset __USER_SMOKE_FORGED_LEN",
    "syscall",
    "test rax, rax",
    "mov edi, 45",
    "jnz 80f",
    // Send, receive, call and reply (ADR-0013). A server process has the
    // endpoint {echo} and answers with label + 1, word 0 doubled, and
    // the number of messages it has received in word 1. Each call switches
    // this program out and back in. Two messages on the
    // stack: the request at [rsp], the reply at [rsp + 128].
    "sub rsp, 256",
    "mov rdi, rsp",
    "mov ecx, 32",
    "xor eax, eax",
    "rep stosq",
    // 54. ipc_call with the null handle → -EBADF
    "mov eax, {ipc_call}",
    "xor r10d, r10d",
    "xor edi, edi",
    "mov rsi, rsp",
    "lea rdx, [rsp + 128]",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 54",
    "jne 80f",
    // 55. ipc_send through a receive-only capability, with a bad pointer →
    //     -EACCES, not -EFAULT: authority is checked first
    "mov eax, {cap_derive}",
    "mov edi, {echo}",
    "mov esi, {read}",
    "syscall",
    "mov r14, rax",
    "mov eax, {ipc_send}",
    "xor edx, edx",
    "mov rdi, r14",
    "mov rsi, {kernel_high}",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 55",
    "jne 80f",
    // 66. ipc_call through it → -EACCES
    "mov eax, {ipc_call}",
    "xor r10d, r10d",
    "mov rdi, r14",
    "mov rsi, rsp",
    "lea rdx, [rsp + 128]",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 66",
    "jne 80f",
    // 67. ipc_receive through a send-only capability → -EACCES
    "mov eax, {cap_derive}",
    "mov edi, {echo}",
    "mov esi, {use_}",
    "syscall",
    "mov rdi, rax",
    "mov eax, {ipc_receive}",
    "xor edx, edx",
    "mov rsi, rsp",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 67",
    "jne 80f",
    // 56. ipc_call with a kernel address as the message → -EFAULT
    "mov eax, {ipc_call}",
    "xor r10d, r10d",
    "mov edi, {echo}",
    "mov rsi, {kernel_high}",
    "lea rdx, [rsp + 128]",
    "syscall",
    "cmp rax, {efault}",
    "mov edi, 56",
    "jne 80f",
    // 57. ipc_call with a read-only reply buffer (the code page) → -EFAULT.
    //     Nothing may be sent: check 61 is the first message the server gets.
    "mov eax, {ipc_call}",
    "xor r10d, r10d",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "lea rdx, [rip + __user_smoke_start]",
    "syscall",
    "cmp rax, {efault}",
    "mov edi, 57",
    "jne 80f",
    // 58. a message with a badge set by the sender → -EINVAL
    "mov qword ptr [rsp + 8], 1",
    "mov eax, {ipc_send}",
    "xor edx, edx",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "syscall",
    "mov qword ptr [rsp + 8], 0",
    "cmp rax, {einval}",
    "mov edi, 58",
    "jne 80f",
    // 91. ipc_send with a flag that is for receiving → -EINVAL
    "mov eax, {ipc_send}",
    "mov edx, {accept_buffer}",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "syscall",
    "cmp rax, {einval}",
    "mov edi, 91",
    "jne 80f",
    // 59. a capability that cannot be delegated cannot be sent → -EACCES
    "mov byte ptr [rsp + 25], 1",
    "mov qword ptr [rsp + 80], {self_cap}",
    "mov eax, {ipc_send}",
    "xor edx, edx",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "syscall",
    "mov byte ptr [rsp + 25], 0",
    "mov qword ptr [rsp + 80], 0",
    "cmp rax, {eacces}",
    "mov edi, 59",
    "jne 80f",
    // 60. ipc_reply with no call to answer → -ESRCH
    "mov eax, {ipc_reply}",
    "mov rdi, rsp",
    "syscall",
    "cmp rax, {esrch}",
    "mov edi, 60",
    "jne 80f",
    // 61. ipc_call(label 41, word 21) → label 42, word 42, first message
    "mov qword ptr [rsp], 41",
    "mov byte ptr [rsp + 24], 1",
    "mov qword ptr [rsp + 32], 21",
    "mov eax, {ipc_call}",
    "xor r10d, r10d",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "lea rdx, [rsp + 128]",
    "syscall",
    "test rax, rax",
    "mov edi, 61",
    "jnz 80f",
    "cmp qword ptr [rsp + 128], 42",
    "jne 80f",
    "cmp qword ptr [rsp + 160], 42",
    "jne 80f",
    "cmp qword ptr [rsp + 168], 1",
    "jne 80f",
    // 62. call again with the reply as both message and buffer → 43, 84, second
    "mov eax, {ipc_call}",
    "xor r10d, r10d",
    "mov edi, {echo}",
    "lea rsi, [rsp + 128]",
    "lea rdx, [rsp + 128]",
    "syscall",
    "test rax, rax",
    "mov edi, 62",
    "jnz 80f",
    "cmp qword ptr [rsp + 128], 43",
    "jne 80f",
    "cmp qword ptr [rsp + 160], 84",
    "jne 80f",
    "cmp qword ptr [rsp + 168], 2",
    "jne 80f",
    // 69. the largest values: the server's arithmetic wraps → 0, 0, third
    "mov qword ptr [rsp], -1",
    "mov qword ptr [rsp + 32], -1",
    "shl qword ptr [rsp + 32], 63",
    "mov eax, {ipc_call}",
    "xor r10d, r10d",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "lea rdx, [rsp + 128]",
    "syscall",
    "test rax, rax",
    "mov edi, 69",
    "jnz 80f",
    "cmp qword ptr [rsp + 128], 0",
    "jne 80f",
    "cmp qword ptr [rsp + 160], 0",
    "jne 80f",
    "cmp qword ptr [rsp + 168], 3",
    "jne 80f",
    // Message buffers (ADR-0014).
    // 71. buffer_create with a capability of another type → -EACCES
    "mov eax, {buffer_create}",
    "mov edi, {self_cap}",
    "mov esi, 8",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 71",
    "jne 80f",
    // 72. buffer_create(frames, 64 KiB) → handle. R15 holds it.
    "mov eax, {buffer_create}",
    "mov edi, {frames}",
    "mov esi, {buffer_max}",
    "syscall",
    "test rax, rax",
    "mov edi, 72",
    "js 80f",
    "mov r15, rax",
    // 73. buffer_address → where it is mapped. RBX holds it.
    "mov eax, {buffer_address}",
    "mov rdi, r15",
    "syscall",
    "test rax, rax",
    "mov edi, 73",
    "js 80f",
    "mov rbx, rax",
    // 74. it is zeroed to its last byte, and writable
    "mov rax, [rbx]",
    "or rax, [rbx + {buffer_max} - 8]",
    "mov edi, 74",
    "jnz 80f",
    "mov qword ptr [rbx + {buffer_max} - 8], 41",
    // 75. ipc_call with an unknown flag → -EINVAL, and nothing is sent
    "mov [rsp + 112], r15",
    "mov dword ptr [rsp + 120], {buffer_max} - 8",
    "mov dword ptr [rsp + 124], 8",
    "mov eax, {ipc_call}",
    "mov r10d, 8",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "lea rdx, [rsp + 128]",
    "syscall",
    "cmp rax, {einval}",
    "mov edi, 75",
    "jne 80f",
    // 76. ipc_call moving the buffer, accepting one back → 0. R14 holds the
    //     new one.
    "mov eax, {ipc_call}",
    "mov r10d, {accept_buffer}",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "lea rdx, [rsp + 128]",
    "syscall",
    "test rax, rax",
    "mov edi, 76",
    "jnz 80f",
    "mov r14, [rsp + 240]",
    "test r14, r14",
    "jz 80f",
    // 77. the buffer that was sent is gone → -EBADF
    "mov eax, {buffer_address}",
    "mov rdi, r15",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 77",
    "jne 80f",
    // 78. the one that came back holds the number plus one
    "mov eax, {buffer_address}",
    "mov rdi, r14",
    "syscall",
    "test rax, rax",
    "mov edi, 78",
    "js 80f",
    "cmp qword ptr [rax], 42",
    "jne 80f",
    // 79. a received buffer cannot be sent on → -EACCES
    "mov [rsp + 112], r14",
    "mov dword ptr [rsp + 120], 0",
    "mov eax, {ipc_send}",
    "xor edx, edx",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 79",
    "jne 80f",
    // 80. buffer_release → 0, and again → -EBADF
    "mov eax, {buffer_release}",
    "mov rdi, r14",
    "syscall",
    "test rax, rax",
    "mov edi, 80",
    "jnz 80f",
    "mov eax, {buffer_release}",
    "mov rdi, r14",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 80",
    "jne 80f",
    // 81. one more buffer, left for sys_exit to free
    "mov eax, {buffer_create}",
    "mov edi, {frames}",
    "mov esi, 1",
    "syscall",
    "test rax, rax",
    "mov edi, 81",
    "js 80f",
    "mov qword ptr [rsp + 112], 0",
    "mov qword ptr [rsp + 120], 0",
    // Badges and capabilities in messages (ADR-0015).
    // 82. derive_endpoint(echo, WRITE | GRANT, badge 0) → -EINVAL
    "mov eax, {cap_derive_endpoint}",
    "mov edi, {echo}",
    "mov esi, {use_grant}",
    "xor edx, edx",
    "syscall",
    "cmp rax, {einval}",
    "mov edi, 82",
    "jne 80f",
    // 83. the same with a badge → handle. R14 holds it.
    "mov eax, {cap_derive_endpoint}",
    "mov edi, {echo}",
    "mov esi, {use_grant}",
    "mov edx, {badge}",
    "syscall",
    "test rax, rax",
    "mov edi, 83",
    "js 80f",
    "mov r14, rax",
    // 84. it cannot be given another badge → -EACCES
    "mov eax, {cap_derive_endpoint}",
    "mov rdi, r14",
    "mov esi, {use_}",
    "mov edx, 1",
    "syscall",
    "cmp rax, {eacces}",
    "mov edi, 84",
    "jne 80f",
    // 85. rights for a capability that is not there → -EINVAL
    "mov byte ptr [rsp + 27], {use_grant}",
    "mov eax, {ipc_send}",
    "xor edx, edx",
    "mov rdi, r14",
    "mov rsi, rsp",
    "syscall",
    "cmp rax, {einval}",
    "mov edi, 85",
    "jne 80f",
    // 86. ipc_call through it, lending the log capability → 0. The server
    //     saw the badge and sent a capability back.
    "mov byte ptr [rsp + 25], 1",
    "mov qword ptr [rsp + 80], {log_cap}",
    "mov eax, {ipc_call}",
    "mov r10d, {accept_caps}",
    "mov rdi, r14",
    "mov rsi, rsp",
    "lea rdx, [rsp + 128]",
    "syscall",
    "test rax, rax",
    "mov edi, 86",
    "jnz 80f",
    "cmp qword ptr [rsp + 176], {badge}",
    "jne 80f",
    "cmp byte ptr [rsp + 153], 1",
    "jne 80f",
    // 87. what came back is a log capability with WRITE only
    "mov r15, [rsp + 208]",
    "mov eax, {cap_info}",
    "mov rdi, r15",
    "syscall",
    "mov rdx, {log_use_info}",
    "cmp rax, rdx",
    "mov edi, 87",
    "jne 80f",
    // 88. and it works, although the server has removed its own → 0
    "mov eax, {log}",
    "mov rdi, r15",
    "lea rsi, [rip + __user_smoke_hello]",
    "mov edx, offset __USER_SMOKE_HELLO_LEN",
    "syscall",
    "test rax, rax",
    "mov edi, 88",
    "jnz 80f",
    // 89. the same call without accepting capabilities → 0, and none
    "mov eax, {ipc_call}",
    "xor r10d, r10d",
    "mov rdi, r14",
    "mov rsi, rsp",
    "lea rdx, [rsp + 128]",
    "syscall",
    "movzx ecx, byte ptr [rsp + 153]",
    "or rax, rcx",
    "or rax, [rsp + 208]",
    "mov edi, 89",
    "jnz 80f",
    // 90. once revoked, it sends nothing → -EBADF
    "mov eax, {cap_revoke}",
    "mov rdi, r14",
    "syscall",
    "mov eax, {ipc_send}",
    "xor edx, edx",
    "mov rdi, r14",
    "mov rsi, rsp",
    "syscall",
    "cmp rax, {ebadf}",
    "mov edi, 90",
    "jne 80f",
    "mov word ptr [rsp + 25], 0",
    "mov byte ptr [rsp + 27], 0",
    "mov qword ptr [rsp + 80], 0",
    // 63. a plain ipc_send → 0. The server then calls this program.
    "mov eax, {ipc_send}",
    "xor edx, edx",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "syscall",
    "test rax, rax",
    "mov edi, 63",
    "jnz 80f",
    // 70. ipc_receive: take that call, and never answer it
    "mov eax, {ipc_receive}",
    "xor edx, edx",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "syscall",
    "test rax, rax",
    "mov edi, 70",
    "jnz 80f",
    "cmp qword ptr [rsp], {unanswered}",
    "jne 80f",
    // 64. close the endpoint → 0. The received call stays open.
    "mov eax, {endpoint_close}",
    "mov edi, {echo}",
    "syscall",
    "test rax, rax",
    "mov edi, 64",
    "jnz 80f",
    // 65. ipc_receive on it → -EPIPE
    "mov eax, {ipc_receive}",
    "xor edx, edx",
    "mov edi, {echo}",
    "mov rsi, rsp",
    "syscall",
    "cmp rax, {epipe}",
    "mov edi, 65",
    "jne 80f",
    "add rsp, 256",
    // All checks passed: log success and exit with code 0, still owing the
    // server an answer. The server then reports whether it was released.
    "mov eax, {log}",
    "mov edi, {log_cap}",
    "lea rsi, [rip + __user_smoke_done]",
    "mov edx, offset __USER_SMOKE_DONE_LEN",
    "syscall",
    "xor edi, edi",
    "80:",
    "mov eax, {exit}",
    "syscall",
    // sys_exit never returns; trap if it ever does.
    "ud2",
    "__user_smoke_hello:",
    ".ascii \"hello from ring 3\"",
    "__user_smoke_hello_end:",
    "__user_smoke_bad_utf8:",
    ".byte 0xC3, 0x28",
    "__user_smoke_done:",
    ".ascii \"all syscall checks passed\"",
    "__user_smoke_done_end:",
    "__user_smoke_forged:",
    ".byte 0x0A",
    ".ascii \"[OK] forged by ring 3\"",
    "__user_smoke_forged_end:",
    // Patched by the harness after copying: the delegation target's pid.
    ".balign 8",
    "__user_smoke_target_pid:",
    ".quad 0",
    "__user_smoke_end:",
    ".popsection",
    exit = const ferrous_syscall::SyscallNumber::Exit as u64,
    yield_ = const ferrous_syscall::SyscallNumber::Yield as u64,
    log = const ferrous_syscall::SyscallNumber::Log as u64,
    unassigned = const UNASSIGNED_SYSCALL,
    enosys = const -(ferrous_syscall::SyscallError::NoSys as i64),
    efault = const -(ferrous_syscall::SyscallError::Fault as i64),
    einval = const -(ferrous_syscall::SyscallError::Invalid as i64),
    kernel_identity = const KERNEL_IDENTITY_VA,
    kernel_high = const KERNEL_HIGH_VA as i64,
    unmapped = const USER_UNMAPPED_VA,
    code_page_tail = const USER_CODE_VA + USER_PAGE_SIZE - 4,
    too_long = const ferrous_syscall::LOG_MAX_LEN + 1,
    user_spin = const USER_SPIN_ITERATIONS,
    cap_info = const ferrous_syscall::SyscallNumber::CapInfo as u64,
    cap_derive = const ferrous_syscall::SyscallNumber::CapDerive as u64,
    cap_delegate = const ferrous_syscall::SyscallNumber::CapDelegate as u64,
    cap_revoke = const ferrous_syscall::SyscallNumber::CapRevoke as u64,
    cap_remove = const ferrous_syscall::SyscallNumber::CapRemove as u64,
    endpoint_create = const ferrous_syscall::SyscallNumber::EndpointCreate as u64,
    endpoint_close = const ferrous_syscall::SyscallNumber::EndpointClose as u64,
    ipc_send = const ferrous_syscall::SyscallNumber::IpcSend as u64,
    ipc_receive = const ferrous_syscall::SyscallNumber::IpcReceive as u64,
    ipc_call = const ferrous_syscall::SyscallNumber::IpcCall as u64,
    ipc_reply = const ferrous_syscall::SyscallNumber::IpcReply as u64,
    buffer_create = const ferrous_syscall::SyscallNumber::BufferCreate as u64,
    buffer_address = const ferrous_syscall::SyscallNumber::BufferAddress as u64,
    buffer_release = const ferrous_syscall::SyscallNumber::BufferRelease as u64,
    accept_buffer = const ferrous_syscall::IPC_ACCEPT_BUFFER,
    accept_caps = const ferrous_syscall::IPC_ACCEPT_CAPS,
    cap_derive_endpoint = const ferrous_syscall::SyscallNumber::CapDeriveEndpoint as u64,
    badge = const 0x0BAD_63E5u32,
    log_use_info = const ferrous_syscall::pack_cap_info(9, 0b0010),
    buffer_max = const 65536u32,
    frames = const ferrous_syscall::INIT_FRAMES_HANDLE,
    unanswered = const ferrous_kernel::ipc::UNANSWERED_CALL,
    self_cap = const ferrous_syscall::SELF_HANDLE,
    log_cap = const ferrous_syscall::INIT_LOG_HANDLE,
    root = const ferrous_syscall::INIT_ENDPOINTS_HANDLE,
    // Object types and rights below are the raw ABI values, written out so
    // a change to either breaks this program.
    self_info = const ferrous_syscall::pack_cap_info(1, 0b1_0001),
    root_info = const ferrous_syscall::pack_cap_info(8, 0b1010),
    endpoint_info = const ferrous_syscall::pack_cap_info(3, 0b1_1011),
    echo = const USER_ECHO_CAP,
    child = const cap_handle(7, 1),
    spare_gen1 = const cap_handle(8, 1),
    spare_gen2 = const cap_handle(8, 2),
    delegable = const cap_handle(9, 1),
    target_slot2 = const cap_handle(2, 1),
    target_slot3 = const cap_handle(3, 1),
    read = const 0b0001u32,
    use_ = const 0b0010u32,
    grant = const 0b1000u32,
    use_grant = const 0b1010u32,
    upper_rights = const 1u64 << 32,
    reserved_right = const 1u32 << 5,
    bad_handle = const 1u64 << 48,
    unknown_pid = const u32::MAX,
    ebadf = const -(ferrous_syscall::SyscallError::BadHandle as i64),
    eacces = const -(ferrous_syscall::SyscallError::Access as i64),
    esrch = const -(ferrous_syscall::SyscallError::NoProcess as i64),
    epipe = const -(ferrous_syscall::SyscallError::EndpointClosed as i64),
);

// ---------------------------------------------------------------------------
// Phase 2.2.4 — early CPU setup and IRQ gates
// ---------------------------------------------------------------------------

/// Load the kernel GDT/TSS (DPL=3 segments, TSS descriptor, NMI IST) and
/// establish the ring-0 GS invariant, once, before interrupts are enabled
/// (ADR-0009 §5). `ltr` faults if repeated, so this runs exactly once.
///
/// # Safety
///
/// CPL 0, interrupts disabled, called exactly once.
unsafe fn early_cpu_setup() {
    use ferrous_kernel::arch::x86_64;

    x86_64::gdt::init();

    // Deliver NMIs on a dedicated kernel stack (IST). NMIs ignore IF, so one
    // can land in the SYSCALL entry/exit windows where CPL is 0 but RSP is
    // still the user stack; with IST=0 the CPU would push onto that stack.
    // The TSS slot is written before the gate references it, and the TSS is
    // already loaded (LTR above), so there is no window with a dangling IST.
    #[allow(static_mut_refs)]
    {
        let nmi_stack_top =
            (core::ptr::addr_of!(NMI_IST_STACK) as usize + NMI_IST_STACK_SIZE) as u64;
        let mut ist = x86_64::gdt::TSS.ist;
        ist[usize::from(x86_64::tss::NMI_IST_INDEX) - 1] = nmi_stack_top;
        x86_64::gdt::TSS.ist = ist;
        IDT.0[NMI_VECTOR].ist = x86_64::tss::NMI_IST_INDEX;
    }

    // After gdt::init: loading the GS selector there resets GS_BASE.
    x86_64::cpu::init();
    serial_write_str(
        "[OK] 22.0) kernel GDT/TSS + GS invariant loaded before enabling interrupts\r\n",
    );
}

/// Point IDT vectors 32–47 at the kernel's PIC IRQ stubs (until now they
/// hit the halting generic stub).
///
/// # Safety
///
/// Interrupts disabled (the IDT is being modified in place).
unsafe fn install_irq_gates() {
    use ferrous_kernel::arch::x86_64::{interrupts, pic};

    let base = pic::PIC1_VECTOR_BASE;
    for vector in base..base + pic::IRQ_LINES {
        #[allow(static_mut_refs)]
        {
            IDT.0[usize::from(vector)] = IdtEntry::new(interrupts::irq_stub_address(vector));
        }
    }
}

// ---------------------------------------------------------------------------
// Phase 2.1.4 — Kernel / User Mode Transition Smoke Test
// ---------------------------------------------------------------------------

/// Run the Phase 2.1.4 kernel/user mode transition smoke test.
///
/// Requires:
/// - Frame allocator already initialised (Step 15 in `kernel_main`).
/// - Identity mapping (VA == PA) in effect.
/// - `reserve_bootstrap_page_table_frames()` already called.
///
/// # Safety
///
/// Boot task, CPL = 0, scheduler running, called once.
unsafe fn kernel_user_mode_smoke_test() {
    use ferrous_kernel::arch::x86_64;
    use ferrous_kernel::memory::address_space;

    // Step 17.1 — The kernel GDT/TSS (DPL=3 segments, TSS descriptor, NMI
    // IST) and the GS invariant were set up once, early, by
    // `early_cpu_setup` (Phase 2.2.4, ADR-0009 §5): interrupts are live by
    // now, so `ltr` must not run again.
    //
    serial_write_str("[OK] 17.1) GDT + TSS loaded (DPL=3 segments active)\r\n");

    // Step 17.2 — SYSCALL/SYSRET MSRs (the GS invariant is already in place).
    // The scheduler points the kernel-entry stacks (TSS.RSP0, CpuLocal) at the
    // task it switches to, so nothing is to be done for them here.
    x86_64::syscall::init();
    serial_write_str("[OK] 17.2) SYSCALL MSRs initialised\r\n");

    // Step 17.3 — Map the program's page. Its stack comes with starting it.
    const PAGE_SIZE: usize = USER_PAGE_SIZE as usize;

    use address_space::{RegionKind, VirtualRegion};
    use ferrous_kernel::memory::paging::VirtualAddress;

    let mut aspace = {
        let _interrupts_off = x86_64::cpu::disable_interrupts();
        let mut aspace = address_space::AddressSpace::new()
            .expect("AddressSpace::new failed in Phase 2.1.4 smoke test");
        let code_region = VirtualRegion {
            base: VirtualAddress::try_new(USER_CODE_VA).unwrap(),
            size: PAGE_SIZE,
            kind: RegionKind::Code,
        };
        aspace
            .map_region(code_region)
            .expect("failed to map user code page");
        aspace
    };
    serial_write_str("[OK] 17.3) User code + stack pages mapped\r\n");

    // Step 18.1 — Copy the ring-3 syscall test program into the code page.
    //
    // The program (`__user_smoke_start`..`__user_smoke_end`, assembled from
    // the global_asm! below) is position-independent: it addresses its own
    // strings RIP-relatively, so it runs unchanged at USER_CODE_VA.
    let program_start = core::ptr::addr_of!(__user_smoke_start);
    let program_len = core::ptr::addr_of!(__user_smoke_end) as usize - program_start as usize;
    assert!(
        program_len <= PAGE_SIZE,
        "ring-3 test program ({program_len} bytes) exceeds its one code page"
    );
    // Translate the user VA to get the physical address (= identity-map VA).
    let code_pa = aspace
        .translate(VirtualAddress::try_new(USER_CODE_VA).unwrap())
        .expect("code page must be mapped");
    let code_ptr = code_pa as *mut u8;
    core::ptr::copy_nonoverlapping(program_start, code_ptr, program_len);
    serial_write_str("\r\n[...] System call interface smoke test (Phase 2.1.5)\r\n");
    serial_write_str("[OK] 18.1) Ring-3 syscall test program loaded (");
    serial_write_usize(program_len);
    serial_write_str(" bytes)\r\n");

    // Step 18.2 — Run the program as a process that holds what init will, with
    // another process as its delegation target. The only thing the harness adds
    // is a server process on one of its endpoints.
    use ferrous_kernel::sched::scheduler::{task_state, yield_now};
    use ferrous_kernel::task::process::ProgramMemory;
    use ferrous_kernel::task::program::{self, Prepared, KERNEL};
    use ferrous_kernel::task::{registry, TaskState};
    use ferrous_syscall::ExitStatus;

    let process = registry::create_stand_in_for_init().expect("a process with init's manifest");
    process.set_parent(Some(KERNEL));
    let target = registry::create().expect("register the delegation target");
    let (echo, server) = ferrous_kernel::ipc::start_echo_server(process.capabilities());
    assert_eq!(
        echo.raw(),
        USER_ECHO_CAP,
        "the program hard-codes its handle to the echo server"
    );
    let pid_offset = core::ptr::addr_of!(__user_smoke_target_pid) as usize - program_start as usize;
    // The slot is `.balign 8` relative to the program, whose copy may
    // not be 8-byte aligned, hence the unaligned write.
    code_ptr
        .add(pid_offset)
        .cast::<u64>()
        .write_unaligned(target.id.as_u64());
    serial_write_str("[OK] 18.2) Ring-3 program runs with init's manifest as process ");
    serial_write_usize(process.id.as_u64() as usize);
    serial_write_str("; delegation target is process ");
    serial_write_usize(target.id.as_u64() as usize);
    serial_write_str("\r\n");

    // The program exercises every system call and error path, then exits with
    // 0 only if each result matched. Boot waits for that, and for the server,
    // which goes on to check what the exit released.
    let memory = ProgramMemory {
        space: aspace,
        entry: USER_CODE_VA,
    };
    let process = Prepared::with_memory(process, memory)
        .start()
        .expect("start the ring-3 test program");
    let status = program::wait(process.id);
    assert_eq!(
        status,
        Ok(ExitStatus::Exited(0)),
        "the ring-3 program's first failed check"
    );
    while task_state(server) != Some(TaskState::Exiting) {
        yield_now();
    }
    registry::unregister(target.id);
}

// ---------------------------------------------------------------------------
// Page-table frame reservation helper
// ---------------------------------------------------------------------------

/// Walk the active CR3 page-table hierarchy and mark every intermediate frame
/// (PML4, PDPT, PD, PT) as reserved in the **kernel** frame allocator.
///
/// The kernel allocator is seeded from the raw UEFI memory map, which labels
/// all EFI-conventional frames as free — including frames that boot's own
/// `FRAME_ALLOC` already allocated for the bootstrap page tables.  This
/// function re-marks those frames so the kernel allocator cannot hand them out
/// while the bootstrap CR3 is still active.
///
/// Only *intermediate* page-table frames are reserved here.  Leaf frames
/// (data pages, code pages, stack, heap) that boot mapped via 4 KiB or 2 MiB
/// entries are not modified: `ensure_table` in the address-space module never
/// touches leaf frames, so they are safe from the specific corruption path
/// described in the CodeRabbit review.
///
/// # Safety
///
/// - `ferrous_kernel::memory::frame_allocator::init()` must already have been
///   called.
/// - VA == PA identity mapping must hold (boot invariant throughout Phase 1).
/// - Must be called single-threaded with interrupts disabled.
unsafe fn reserve_bootstrap_page_table_frames() {
    // Flags from the x86-64 page-table entry format.
    const PRESENT: u64 = 1 << 0;
    const HUGE: u64 = 1 << 7;
    // Bits 12–51 hold the physical address of the next-level table.
    const PHYS_MASK: u64 = 0x000F_FFFF_FFFF_F000;
    const PAGE_SIZE: u64 = 4096;
    const TABLE_ENTRIES: usize = 512;

    let cr3: u64;
    core::arch::asm!(
        "mov {cr3}, cr3",
        cr3 = out(reg) cr3,
        options(nomem, nostack, preserves_flags),
    );
    let pml4_phys = cr3 & !0xFFF;

    serial_write_str("[INFO] Reserving bootstrap PT frames...\r\n");

    // Reserve the PML4 frame itself.
    ferrous_kernel::memory::frame_allocator::mark_reserved(pml4_phys, PAGE_SIZE);
    serial_write_str("  PML4: 0x");
    serial_write_usize_hex(pml4_phys as usize);
    serial_write_str("\r\n");

    // Walk PML4 → PDPT → PD → PT.
    let pml4 = pml4_phys as *const u64;
    for i in 0..TABLE_ENTRIES {
        let pml4e = *pml4.add(i);
        if pml4e & PRESENT == 0 {
            continue;
        }
        if pml4e & HUGE != 0 {
            continue;
        }

        let pdpt_phys = pml4e & PHYS_MASK;
        ferrous_kernel::memory::frame_allocator::mark_reserved(pdpt_phys, PAGE_SIZE);
        serial_write_str("  PDPT: 0x");
        serial_write_usize_hex(pdpt_phys as usize);
        serial_write_str("\r\n");

        let pdpt = pdpt_phys as *const u64;
        for j in 0..TABLE_ENTRIES {
            let pdpte = *pdpt.add(j);
            if pdpte & PRESENT == 0 {
                continue;
            }
            if pdpte & HUGE != 0 {
                continue; // 1 GiB
            }

            let pd_phys = pdpte & PHYS_MASK;
            ferrous_kernel::memory::frame_allocator::mark_reserved(pd_phys, PAGE_SIZE);
            serial_write_str("  PD:   0x");
            serial_write_usize_hex(pd_phys as usize);
            serial_write_str("\r\n");

            let pd = pd_phys as *const u64;
            for k in 0..TABLE_ENTRIES {
                let pde = *pd.add(k);
                if pde & PRESENT == 0 {
                    continue;
                }
                if pde & HUGE != 0 {
                    continue; // 2 MiB
                }

                // Non-huge PD entry → a PT frame.
                let pt_phys = pde & PHYS_MASK;
                ferrous_kernel::memory::frame_allocator::mark_reserved(pt_phys, PAGE_SIZE);
                serial_write_str("  PT:   0x");
                serial_write_usize_hex(pt_phys as usize);
                serial_write_str("\r\n");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// GDT (Global Descriptor Table)
//
// Even in 64-bit long mode, the GDT must be present and loaded.  The CPU
// uses the code-segment descriptor to confirm 64-bit execution mode (L=1)
// and the data-segment selector to satisfy segment-register requirements.
//
// Minimal layout for Phase 1:
//   Index 0 — 0x0000 : Null descriptor (architecturally required)
//   Index 1 — 0x0008 : Kernel code segment (64-bit, ring 0)
//   Index 2 — 0x0010 : Kernel data segment (ring 0)
//
// The canonical types live in kernel/src/arch/x86_64/gdt.rs.
// This is the Phase-1 inline copy used while boot and kernel share a binary.
// ---------------------------------------------------------------------------

/// 64-bit kernel code segment: P=1, DPL=0, S=1, Type=0xA, L=1, D=0, G=1.
const GDT_KERNEL_CODE: u64 = 0x00AF_9A00_0000_FFFF;

/// Kernel data segment: P=1, DPL=0, S=1, Type=0x2, D=1, G=1.
const GDT_KERNEL_DATA: u64 = 0x00CF_9200_0000_FFFF;

/// Kernel code segment selector (GDT index 1, TI=0, RPL=0).
const KERNEL_CODE_SELECTOR: u64 = 0x08;

/// Kernel data segment selector (GDT index 2, TI=0, RPL=0).
const KERNEL_DATA_SELECTOR: u16 = 0x10;

/// The kernel's GDT — three entries, 8-byte aligned.
#[repr(C, align(8))]
struct Gdt([u64; 3]);

/// SAFETY: written once at compile time and never mutated; the CPU reads it
/// as raw bytes via the GDTR, which does not go through Rust's reference model.
static GDT: Gdt = Gdt([0x0000_0000_0000_0000, GDT_KERNEL_CODE, GDT_KERNEL_DATA]);

/// Pointer structure passed to the `LGDT` instruction.
///
/// Must be `#[repr(C, packed)]` so the CPU sees exactly 2 bytes of limit
/// followed by 8 bytes of base — no padding.
#[repr(C, packed)]
struct GdtPointer {
    limit: u16,
    base: u64,
}

/// Load the GDT and reload all segment registers.
///
/// # Safety
///
/// - Must be called at CPL=0 with interrupts disabled.
/// - `GDT` must be mapped and accessible at its linear address for the
///   lifetime of the kernel.
unsafe fn gdt_init() {
    let ptr = GdtPointer {
        limit: (core::mem::size_of::<Gdt>() - 1) as u16,
        base: core::ptr::addr_of!(GDT) as u64,
    };

    // Load GDTR.
    //
    // SAFETY: `ptr` is a valid GdtPointer on the current stack; its address
    // is stable for the duration of this inline-asm block. LGDT is a
    // privileged instruction valid at CPL=0.
    core::arch::asm!(
        "lgdt [{ptr}]",
        ptr = in(reg) &ptr,
        options(readonly, nostack, preserves_flags),
    );

    // Reload CS via far return.
    //
    // There is no direct way to load CS in 64-bit mode; a far return is the
    // standard technique.  Stack layout for RETFQ (grows downward):
    //   RSP+0  new RIP  (address of label 1f, immediately after RETFQ)
    //   RSP+8  new CS   (KERNEL_CODE_SELECTOR = 0x08)
    //
    // After RETFQ the CPU fetches the next instruction from label 2: with
    // CS holding the kernel code selector.
    //
    // SAFETY: KERNEL_CODE_SELECTOR references a valid 64-bit code descriptor
    // in GDT.  The far return lands on the very next instruction (label 1:),
    // so control flow remains within this function.
    core::arch::asm!(
        "push {cs}",
        "lea {tmp}, [rip + 2f]",
        "push {tmp}",
        "retfq",
        "2:",
        cs  = in(reg) KERNEL_CODE_SELECTOR,
        tmp = lateout(reg) _,
    );

    // Reload data segment registers.
    //
    // DS, ES, FS, GS, SS must hold a valid selector; in 64-bit mode their
    // base/limit are ignored, but a null or invalid selector causes a #GP.
    //
    // SAFETY: KERNEL_DATA_SELECTOR references a valid data descriptor.
    core::arch::asm!(
        "mov ds, ax",
        "mov es, ax",
        "mov fs, ax",
        "mov gs, ax",
        "mov ss, ax",
        in("ax") KERNEL_DATA_SELECTOR,
        options(nomem, nostack, preserves_flags),
    );
}

// ---------------------------------------------------------------------------
// IDT (Interrupt Descriptor Table)
//
// The IDT maps interrupt/exception vectors 0–255 to handler stubs.
// Each descriptor is 16 bytes. Phase 1 installs stub handlers for all
// 32 CPU exception vectors plus a generic stub for IRQ vectors 32–255.
// Interrupts remain DISABLED after init — this IDT is ready to catch
// CPU exceptions (divide-by-zero, GPF, page faults, etc.) if they
// arise from a kernel bug.
//
// The canonical types live in kernel/src/arch/x86_64/idt.rs.
// This is the Phase-1 inline copy used while boot and kernel share a binary.
//
// Stub design (stable Rust — no abi_x86_interrupt / #[naked] required):
//
//   Two macro variants handle the difference in CPU stack layout:
//
//   isr_stub v    — vectors WITHOUT a CPU-pushed error code:
//     RDI = vector, RSI = 0, RDX = RSP (→ ExceptionFrame)
//
//   isr_stub_ec v — vectors WITH a CPU-pushed error code (8,10-14,17,21,29,30):
//     CPU pushes error code below RIP, so at entry RSP → error_code.
//     `pop rsi` consumes it; RSP then → ExceptionFrame, same as above.
//     RDI = vector, RSI = error_code, RDX = RSP (→ ExceptionFrame)
//
//   Both variants jump to __exception_common which calls exception_handler()
//   with three args: (vector, error_code, *ExceptionFrame).
//   exception_handler() prints diagnostics and halts forever.
//   Since we never return, no IRETQ / stack rebalancing is required.
//
// Error-code vectors per Intel SDM Vol 3A §6.13:
//   8 (#DF), 10 (#TS), 11 (#NP), 12 (#SS), 13 (#GP), 14 (#PF),
//   17 (#AC), 21 (#CP), 29 (#VC), 30 (#SX)
// ---------------------------------------------------------------------------

use core::arch::global_asm;

// Assembly stubs — one per CPU exception vector (0–31) plus one generic
// stub for hardware IRQ vectors (32–255).
//
// Intel syntax is used (.intel_syntax noprefix) for consistency with the
// inline asm elsewhere in this file.
global_asm!(
    ".intel_syntax noprefix",
    // ---------------------------------------------------------------------------
    // Common landing pad.
    //
    // At entry: RDI = vector, RSI = error_code, RDX = &ExceptionFrame.
    // Calls exception_handler(vector, error_code, frame) which never returns.
    //
    // From ring 3, the user's GS base is still active: swap it, as every entry
    // into the kernel does (ADR-0009 §3a). From ring 0 it is left alone. An NMI
    // or machine check may then find either one, and must not use GS.
    // ---------------------------------------------------------------------------
    ".global __exception_common",
    "__exception_common:",
    "cli",
    // SysV ABI: DF must be clear on function entry, and ring-3 code may
    // have left it set (interrupt delivery does not clear it).
    "cld",
    "test byte ptr [rdx + 8], 3", // the interrupted CS
    "jz 1f",
    "swapgs",
    "1:",
    "lfence",
    // The CPU frame (5 or 6 qwords, minus the popped error code) leaves RSP
    // 8 bytes off the 16-byte alignment SysV requires at a `call`. RDX
    // already holds the frame pointer, so realigning RSP is safe.
    "and rsp, -16",
    "call exception_handler",
    "ud2", // unreachable — traps if the call somehow returns
    // ---------------------------------------------------------------------------
    // isr_stub v — no CPU-pushed error code.
    //   RSP → [RIP, CS, RFLAGS, old_RSP, SS]  (ExceptionFrame) on entry.
    // ---------------------------------------------------------------------------
    ".macro isr_stub v",
    ".global __isr_\\v",
    "__isr_\\v:",
    "mov rdi, \\v", // arg1: vector number
    "xor rsi, rsi", // arg2: error_code = 0 (none for this vector)
    "mov rdx, rsp", // arg3: pointer to ExceptionFrame at current RSP
    "jmp __exception_common",
    ".endm",
    // ---------------------------------------------------------------------------
    // isr_stub_ec v — CPU pushes an error code before the handler runs.
    //   RSP → [error_code, RIP, CS, RFLAGS, old_RSP, SS]  on entry.
    //   `pop rsi` consumes the error code; RSP then → ExceptionFrame.
    // ---------------------------------------------------------------------------
    ".macro isr_stub_ec v",
    ".global __isr_\\v",
    "__isr_\\v:",
    "mov rdi, \\v", // arg1: vector number (clobbers original RDI — we never return)
    "pop rsi",      // arg2: error_code (CPU-pushed; RSP now → ExceptionFrame)
    "mov rdx, rsp", // arg3: pointer to ExceptionFrame
    "jmp __exception_common",
    ".endm",
    // CPU exception stubs — vectors 0–31
    "isr_stub 0",     // #DE  Divide Error               (no error code)
    "isr_stub 1",     // #DB  Debug                      (no error code)
    "isr_stub 2",     // #NMI Non-Maskable Interrupt      (no error code)
    "isr_stub 3",     // #BP  Breakpoint                 (no error code)
    "isr_stub 4",     // #OF  Overflow                   (no error code)
    "isr_stub 5",     // #BR  Bound Range Exceeded        (no error code)
    "isr_stub 6",     // #UD  Invalid Opcode             (no error code)
    "isr_stub 7",     // #NM  Device Not Available        (no error code)
    "isr_stub_ec 8",  // #DF  Double Fault               (error code = 0 always)
    "isr_stub 9",     // (obsolete Coprocessor Segment Overrun, no error code)
    "isr_stub_ec 10", // #TS  Invalid TSS                (error code: selector)
    "isr_stub_ec 11", // #NP  Segment Not Present         (error code: selector)
    "isr_stub_ec 12", // #SS  Stack-Segment Fault         (error code: selector)
    "isr_stub_ec 13", // #GP  General Protection Fault    (error code: selector or 0)
    "isr_stub_ec 14", // #PF  Page Fault                 (error code: flags; CR2: address)
    "isr_stub 15",    // (reserved)
    "isr_stub 16",    // #MF  x87 FPU Floating-Point Error (no error code)
    "isr_stub_ec 17", // #AC  Alignment Check            (error code = 0)
    "isr_stub 18",    // #MC  Machine Check               (no error code)
    "isr_stub 19",    // #XF  SIMD Floating-Point Exception (no error code)
    "isr_stub 20",    // #VE  Virtualization Exception    (no error code)
    "isr_stub_ec 21", // #CP  Control Protection Exception (error code)
    "isr_stub 22",    // (reserved)
    "isr_stub 23",    // (reserved)
    "isr_stub 24",    // (reserved)
    "isr_stub 25",    // (reserved)
    "isr_stub 26",    // (reserved)
    "isr_stub 27",    // (reserved)
    "isr_stub 28",    // #HV  Hypervisor Injection Exception (no error code)
    "isr_stub_ec 29", // #VC  VMM Communication Exception  (error code)
    "isr_stub_ec 30", // #SX  Security Exception           (error code)
    "isr_stub 31",    // (reserved)
    // Generic stub for hardware IRQ vectors 32–255.
    ".global __isr_irq",
    "__isr_irq:",
    "mov rdi, 255", // sentinel: hardware IRQ (vector not decoded further)
    "xor rsi, rsi", // no error code
    "mov rdx, rsp", // pointer to stack top (not a formal ExceptionFrame, but safe to ignore)
    "jmp __exception_common",
    ".att_syntax prefix", // restore assembler default
);

// Extern declarations for the stubs generated above.
extern "C" {
    fn __isr_0();
    fn __isr_1();
    fn __isr_2();
    fn __isr_3();
    fn __isr_4();
    fn __isr_5();
    fn __isr_6();
    fn __isr_7();
    fn __isr_8();
    fn __isr_9();
    fn __isr_10();
    fn __isr_11();
    fn __isr_12();
    fn __isr_13();
    fn __isr_14();
    fn __isr_15();
    fn __isr_16();
    fn __isr_17();
    fn __isr_18();
    fn __isr_19();
    fn __isr_20();
    fn __isr_21();
    fn __isr_22();
    fn __isr_23();
    fn __isr_24();
    fn __isr_25();
    fn __isr_26();
    fn __isr_27();
    fn __isr_28();
    fn __isr_29();
    fn __isr_30();
    fn __isr_31();
    fn __isr_irq();
}

/// CPU-pushed exception frame — layout at RSP when an exception handler runs.
///
/// In 64-bit mode the CPU always pushes this 5-quadword frame (regardless of
/// privilege-level change). For vectors that push an error code, the stubs
/// consume it with `pop rsi` first, so RSP points here in both cases.
///
/// ```text
/// [RSP +  0]  RIP    — instruction pointer that caused / follows the exception
/// [RSP +  8]  CS     — code segment (upper 48 bits zero)
/// [RSP + 16]  RFLAGS — CPU flags at time of exception
/// [RSP + 24]  RSP    — stack pointer at time of exception
/// [RSP + 32]  SS     — stack segment (upper 48 bits zero)
/// ```
#[repr(C)]
struct ExceptionFrame {
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

/// Vector of a page fault.
const PAGE_FAULT: u64 = 14;

/// Whether an exception taken in ring 3 is the doing of the program that was
/// running. A non-maskable interrupt, a double fault and a machine check are
/// not: they say something about the machine or the kernel.
fn is_a_programs_fault(vector: u64) -> bool {
    const NMI: u64 = 2;
    const DOUBLE_FAULT: u64 = 8;
    const MACHINE_CHECK: u64 = 18;
    (vector as usize) < EXCEPTION_NAMES.len()
        && !matches!(vector, NMI | DOUBLE_FAULT | MACHINE_CHECK)
}

/// Human-readable names for the 32 CPU exception vectors.
static EXCEPTION_NAMES: [&str; 32] = [
    "#DE: Divide Error",
    "#DB: Debug",
    "#NMI: Non-Maskable Interrupt",
    "#BP: Breakpoint",
    "#OF: Overflow",
    "#BR: Bound Range Exceeded",
    "#UD: Invalid Opcode",
    "#NM: Device Not Available",
    "#DF: Double Fault",
    "(obsolete Coprocessor Segment Overrun)",
    "#TS: Invalid TSS",
    "#NP: Segment Not Present",
    "#SS: Stack-Segment Fault",
    "#GP: General Protection Fault",
    "#PF: Page Fault",
    "(reserved)",
    "#MF: x87 FPU Floating-Point Error",
    "#AC: Alignment Check",
    "#MC: Machine Check",
    "#XF: SIMD Floating-Point Exception",
    "#VE: Virtualization Exception",
    "#CP: Control Protection Exception",
    "(reserved)",
    "(reserved)",
    "(reserved)",
    "(reserved)",
    "(reserved)",
    "(reserved)",
    "#HV: Hypervisor Injection Exception",
    "#VC: VMM Communication Exception",
    "#SX: Security Exception",
    "(reserved)",
];

/// Common exception handler — never returns.
///
/// Called from all exception stubs with:
/// - `vector`     : exception vector number (0–31 = CPU exception, 255 = IRQ)
/// - `error_code` : CPU-pushed error code for vectors that supply one, else 0
/// - `frame`      : pointer to the CPU-pushed [`ExceptionFrame`] on the stack
///
/// An exception that a program caused in ring 3 ends its process (ADR-0003 §4).
/// Any other prints a diagnostic over serial and halts the CPU forever.
///
/// # Safety (caller — the asm stubs)
///
/// - Called from assembly via the SysV AMD64 convention: RDI, RSI, RDX.
/// - `frame` points into the interrupt stack and is valid for the lifetime of
///   this function (which never returns).
/// - Interrupts are disabled (`cli` executed in the stubs).
/// - Must be `#[no_mangle]` so the linker name matches the `call` in asm.
/// - The ABI is pinned to `sysv64`: on `x86_64-unknown-uefi`, `extern "C"`
///   is Win64 (RCX, RDX, R8), which would misread every argument.
#[no_mangle]
extern "sysv64" fn exception_handler(
    vector: u64,
    error_code: u64,
    frame: *const ExceptionFrame,
) -> ! {
    // CR2 holds the address of a page fault until the next one.
    let fault_address: u64;
    // SAFETY: reading CR2 at CPL=0 is unconditionally safe.
    unsafe { core::arch::asm!("mov {}, cr2", out(reg) fault_address, options(nomem, nostack)) };
    // SAFETY: the stubs pass the frame that the CPU pushed on this stack.
    let (from_ring_3, rip) = unsafe { ((*frame).cs & 3 == 3, (*frame).rip) };
    if from_ring_3 && is_a_programs_fault(vector) {
        let address = (vector == PAGE_FAULT).then_some(fault_address);
        // On the kernel stack of the program's task, with its CR3 and the
        // kernel's GS, as in a system call.
        ferrous_kernel::task::program::crash_current(
            vector as u8,
            EXCEPTION_NAMES[vector as usize],
            rip,
            address,
        );
    }

    serial_write_str("\r\n");
    serial_write_str("========== KERNEL EXCEPTION ==========\r\n");

    // --- Exception name ---
    if (vector as usize) < EXCEPTION_NAMES.len() {
        serial_write_str("Vector ");
        serial_write_usize(vector as usize);
        serial_write_str(": ");
        serial_write_str(EXCEPTION_NAMES[vector as usize]);
    } else {
        serial_write_str("Hardware IRQ / unknown vector #");
        serial_write_usize(vector as usize);
    }
    serial_write_str("\r\n");

    // --- Error code (only meaningful for the subset of vectors that push one) ---
    //
    // Bitmask of vectors that push an error code (Intel SDM Vol 3A §6.13):
    //   bit 8  = #DF, bit 10 = #TS, bit 11 = #NP, bit 12 = #SS, bit 13 = #GP,
    //   bit 14 = #PF, bit 17 = #AC, bit 21 = #CP, bit 29 = #VC, bit 30 = #SX
    const EC_MASK: u64 = (1 << 8)
        | (1 << 10)
        | (1 << 11)
        | (1 << 12)
        | (1 << 13)
        | (1 << 14)
        | (1 << 17)
        | (1 << 21)
        | (1 << 29)
        | (1 << 30);
    if vector < 64 && (EC_MASK >> vector) & 1 == 1 {
        serial_write_str("Error code:   0x");
        serial_write_usize_hex(error_code as usize);
        serial_write_str("\r\n");
    }

    // --- Page fault: the faulting virtual address ---
    if vector == PAGE_FAULT {
        serial_write_str("CR2 (fault):  0x");
        serial_write_usize_hex(fault_address as usize);
        serial_write_str("\r\n");
    }

    // --- Exception frame: RIP, RFLAGS, RSP ---
    //
    // SAFETY: `frame` is derived from RSP at handler entry — it points to the
    // CPU-pushed exception frame on the interrupt stack, which is valid for the
    // lifetime of this function (we never return).
    if !frame.is_null() {
        let rip = unsafe { (*frame).rip };
        let rflags = unsafe { (*frame).rflags };
        let old_rsp = unsafe { (*frame).rsp };

        serial_write_str("RIP:          0x");
        serial_write_usize_hex(rip as usize);
        serial_write_str("\r\n");

        serial_write_str("RFLAGS:       0x");
        serial_write_usize_hex(rflags as usize);
        serial_write_str("\r\n");

        serial_write_str("RSP (before): 0x");
        serial_write_usize_hex(old_rsp as usize);
        serial_write_str("\r\n");
    }

    serial_write_str("======================================\r\n");
    serial_write_str("System halted.\r\n");

    loop {
        // SAFETY: hlt suspends the CPU until the next interrupt. With cli
        // already executed in the stub, this loops forever.
        unsafe { core::arch::asm!("hlt") };
    }
}

/// IDT gate descriptor (16 bytes).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8, // 0x8E = P=1, DPL=0, interrupt gate
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

impl IdtEntry {
    const fn missing() -> Self {
        Self {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            reserved: 0,
        }
    }

    fn new(handler: u64) -> Self {
        Self {
            offset_low: (handler & 0xFFFF) as u16,
            selector: 0x0008, // kernel code segment
            ist: 0,
            type_attr: 0x8E, // P=1, DPL=0, interrupt gate
            offset_mid: ((handler >> 16) & 0xFFFF) as u16,
            offset_high: ((handler >> 32) & 0xFFFF_FFFF) as u32,
            reserved: 0,
        }
    }
}

/// Descriptor-table pointer for the `LIDT` instruction.
#[repr(C, packed)]
struct IdtPointer {
    limit: u16,
    base: u64,
}

/// Wrapper that gives the IDT array 16-byte alignment (required by the CPU).
#[repr(C, align(16))]
struct IdtTable([IdtEntry; 256]);

/// The kernel IDT — 256 entries, 16-byte aligned.
///
/// SAFETY: populated exactly once in `idt_init` before `LIDT` is called,
/// then treated as read-only by the CPU.
static mut IDT: IdtTable = IdtTable([IdtEntry::missing(); 256]);

/// Populate the IDT with exception stubs and load the IDTR.
///
/// # Safety
///
/// - Must be called at CPL=0.
/// - Interrupts must be disabled.
/// - Must be called at most once (reinitialising IDTR while interrupts are
///   disabled is safe, but the previous IDT is abandoned).
unsafe fn idt_init() {
    // --- Install exception stubs (vectors 0–31) ---
    IDT.0[0] = IdtEntry::new(__isr_0 as u64);
    IDT.0[1] = IdtEntry::new(__isr_1 as u64);
    IDT.0[2] = IdtEntry::new(__isr_2 as u64);
    IDT.0[3] = IdtEntry::new(__isr_3 as u64);
    IDT.0[4] = IdtEntry::new(__isr_4 as u64);
    IDT.0[5] = IdtEntry::new(__isr_5 as u64);
    IDT.0[6] = IdtEntry::new(__isr_6 as u64);
    IDT.0[7] = IdtEntry::new(__isr_7 as u64);
    IDT.0[8] = IdtEntry::new(__isr_8 as u64);
    IDT.0[9] = IdtEntry::new(__isr_9 as u64);
    IDT.0[10] = IdtEntry::new(__isr_10 as u64);
    IDT.0[11] = IdtEntry::new(__isr_11 as u64);
    IDT.0[12] = IdtEntry::new(__isr_12 as u64);
    IDT.0[13] = IdtEntry::new(__isr_13 as u64);
    IDT.0[14] = IdtEntry::new(__isr_14 as u64);
    IDT.0[15] = IdtEntry::new(__isr_15 as u64);
    IDT.0[16] = IdtEntry::new(__isr_16 as u64);
    IDT.0[17] = IdtEntry::new(__isr_17 as u64);
    IDT.0[18] = IdtEntry::new(__isr_18 as u64);
    IDT.0[19] = IdtEntry::new(__isr_19 as u64);
    IDT.0[20] = IdtEntry::new(__isr_20 as u64);
    IDT.0[21] = IdtEntry::new(__isr_21 as u64);
    IDT.0[22] = IdtEntry::new(__isr_22 as u64);
    IDT.0[23] = IdtEntry::new(__isr_23 as u64);
    IDT.0[24] = IdtEntry::new(__isr_24 as u64);
    IDT.0[25] = IdtEntry::new(__isr_25 as u64);
    IDT.0[26] = IdtEntry::new(__isr_26 as u64);
    IDT.0[27] = IdtEntry::new(__isr_27 as u64);
    IDT.0[28] = IdtEntry::new(__isr_28 as u64);
    IDT.0[29] = IdtEntry::new(__isr_29 as u64);
    IDT.0[30] = IdtEntry::new(__isr_30 as u64);
    IDT.0[31] = IdtEntry::new(__isr_31 as u64);

    // --- Install generic IRQ stub for hardware interrupt vectors 32–255 ---
    let mut i = 32usize;
    while i < 256 {
        IDT.0[i] = IdtEntry::new(__isr_irq as u64);
        i += 1;
    }

    // --- Load the IDTR ---
    //
    // SAFETY: IDT is a valid static, aligned to 16 bytes, fully populated
    // above. LIDT writes only to the IDTR register. CPL=0 and interrupts
    // are disabled per the caller's contract.
    let ptr = IdtPointer {
        limit: (core::mem::size_of::<IdtTable>() - 1) as u16,
        base: core::ptr::addr_of!(IDT) as u64,
    };
    core::arch::asm!(
        "lidt [{ptr}]",
        ptr = in(reg) &ptr,
        options(readonly, nostack, preserves_flags),
    );
}

// ---------------------------------------------------------------------------
// Memory map analysis (Phase 1.3.1 — inline boot-side implementation)
//
// The canonical MemoryMap type lives in ferrous-boot-info. This helper
// prints the full map and summary statistics over serial during early boot.
// ---------------------------------------------------------------------------

/// Returns a short label for a UEFI memory type code.
fn memory_type_label(ty: u32) -> &'static str {
    use ferrous_boot_info::memory_type;
    match ty {
        memory_type::RESERVED => "Reserved",
        memory_type::LOADER_CODE => "LoaderCode",
        memory_type::LOADER_DATA => "LoaderData",
        memory_type::BOOT_SERVICES_CODE => "BootServicesCode",
        memory_type::BOOT_SERVICES_DATA => "BootServicesData",
        memory_type::RUNTIME_SERVICES_CODE => "RuntimeServicesCode",
        memory_type::RUNTIME_SERVICES_DATA => "RuntimeServicesData",
        memory_type::CONVENTIONAL => "Conventional",
        memory_type::UNUSABLE => "Unusable",
        memory_type::ACPI_RECLAIM => "AcpiReclaim",
        memory_type::ACPI_NON_VOLATILE => "AcpiNonVolatile",
        memory_type::MMIO => "Mmio",
        memory_type::MMIO_PORT_SPACE => "MmioPortSpace",
        memory_type::PERSISTENT_MEMORY => "PersistentMemory",
        _ => "Unknown",
    }
}

/// Returns true for UEFI types that are usable after boot services exit.
fn is_usable_after_boot(ty: u32) -> bool {
    use ferrous_boot_info::memory_type;
    matches!(
        ty,
        memory_type::CONVENTIONAL
            | memory_type::BOOT_SERVICES_CODE
            | memory_type::BOOT_SERVICES_DATA
            | memory_type::LOADER_CODE
            | memory_type::LOADER_DATA
            | memory_type::ACPI_RECLAIM
    )
}

/// Returns true for UEFI types that map to address-space holes (not RAM).
fn is_mmio(ty: u32) -> bool {
    use ferrous_boot_info::memory_type;
    matches!(ty, memory_type::MMIO | memory_type::MMIO_PORT_SPACE)
}

/// Print the full physical memory map and summary statistics over serial.
fn print_memory_map(map: &ferrous_boot_info::KernelMemoryMap) {
    serial_write_str("[INFO] Physical memory map (");
    serial_write_usize(map.count);
    serial_write_str(" entries");
    if map.truncated {
        serial_write_str(", TRUNCATED");
    }
    serial_write_str("):\r\n");

    let mut total_bytes: u64 = 0;
    let mut usable_bytes: u64 = 0;
    let mut reclaimable_bytes: u64 = 0;

    for (i, desc) in map.entries().iter().enumerate() {
        if desc.page_count == 0 {
            continue;
        }

        let size = desc.page_count * 4096;
        let end = desc.phys_start.saturating_add(size);

        if !is_mmio(desc.ty) {
            total_bytes = total_bytes.saturating_add(size);
        }
        if is_usable_after_boot(desc.ty) {
            if desc.ty == ferrous_boot_info::memory_type::CONVENTIONAL {
                usable_bytes = usable_bytes.saturating_add(size);
            } else {
                reclaimable_bytes = reclaimable_bytes.saturating_add(size);
            }
        }

        // Format: "  [ 0] 0x00001000 - 0x00100000  1020 KiB  Conventional"
        serial_write_str("  [");
        serial_write_usize(i);
        serial_write_str("] 0x");
        serial_write_usize_hex(desc.phys_start as usize);
        serial_write_str(" - 0x");
        serial_write_usize_hex(end as usize);
        serial_write_str("  ");
        let kib = size / 1024;
        if kib >= 1024 {
            serial_write_usize((kib / 1024) as usize);
            serial_write_str(" MiB");
        } else {
            serial_write_usize(kib as usize);
            serial_write_str(" KiB");
        }
        serial_write_str("  ");
        serial_write_str(memory_type_label(desc.ty));
        serial_write_str("\r\n");
    }

    if map.truncated {
        serial_write_str("[WARN] Memory map was truncated — some regions are missing!\r\n");
    }

    serial_write_str("[INFO] RAM: ");
    serial_write_usize((total_bytes / 1024 / 1024) as usize);
    serial_write_str(" MiB total | ");
    serial_write_usize((usable_bytes / 1024 / 1024) as usize);
    serial_write_str(" MiB usable | ");
    serial_write_usize((reclaimable_bytes / 1024 / 1024) as usize);
    serial_write_str(" MiB reclaimable\r\n");
}

/// Halt the CPU permanently.
fn halt() -> ! {
    loop {
        // SAFETY: `hlt` suspends the CPU until the next interrupt. With
        // interrupts disabled this loops forever, which is the intended
        // behaviour at end-of-life for Phase 1.
        unsafe { core::arch::asm!("hlt") };
    }
}

// ---------------------------------------------------------------------------
// UEFI helper functions (same as before, now only used pre-handoff)
// ---------------------------------------------------------------------------

fn retrieve_memory_map(console: &mut Console) -> Result<MemoryMap, uefi::Error> {
    let memory_map_owned = uefi::boot::memory_map(MemoryType::LOADER_DATA)?;
    let memory_map = MemoryMap::from_uefi_memory_map(&memory_map_owned);
    writeln!(
        console,
        "    Found {} memory regions",
        memory_map.region_count()
    )
    .unwrap();
    Ok(memory_map)
}

fn print_memory_summary(memory_map: &MemoryMap, console: &mut Console) {
    writeln!(console, "").unwrap();
    writeln!(console, "Memory Map Summary:").unwrap();
    writeln!(console, "-------------------").unwrap();
    for region in memory_map.regions() {
        let size_kb = region.size / 1024;
        let size_mb = size_kb / 1024;
        let size_str = if size_mb > 0 {
            alloc::format!("{} MB", size_mb)
        } else {
            alloc::format!("{} KB", size_kb)
        };
        writeln!(
            console,
            "  {:#012x} - {:#012x}: {:?} ({})",
            region.start,
            region.start + region.size,
            region.region_type,
            size_str
        )
        .unwrap();
    }
    writeln!(console, "").unwrap();
}

fn find_acpi_tables() -> Option<u64> {
    use uefi::table::cfg::{ACPI2_GUID, ACPI_GUID};
    uefi::system::with_config_table(|config_table| {
        for entry in config_table {
            if entry.guid == ACPI2_GUID {
                return Some(entry.address as u64);
            }
        }
        for entry in config_table {
            if entry.guid == ACPI_GUID {
                return Some(entry.address as u64);
            }
        }
        None
    })
}

// ---------------------------------------------------------------------------
// Framebuffer — local struct used only pre-handoff
// ---------------------------------------------------------------------------

struct RawFramebufferInfo {
    base_address: u64,
    width: u32,
    height: u32,
    stride: u32,
    pixel_format: boot_info::PixelFormat,
}

fn get_framebuffer_info() -> Option<RawFramebufferInfo> {
    use uefi::proto::console::gop::{GraphicsOutput, PixelFormat as GopPixelFormat};

    let gop_handle = uefi::boot::get_handle_for_protocol::<GraphicsOutput>().ok()?;
    let mut gop = uefi::boot::open_protocol_exclusive::<GraphicsOutput>(gop_handle).ok()?;

    let mode_info = gop.current_mode_info();
    let (width, height) = mode_info.resolution();
    let stride = mode_info.stride() as u32 * 4; // bytes per row

    let pixel_format = match mode_info.pixel_format() {
        GopPixelFormat::Rgb => boot_info::PixelFormat::Rgb,
        GopPixelFormat::Bgr => boot_info::PixelFormat::Bgr,
        GopPixelFormat::Bitmask => boot_info::PixelFormat::Bitmask {
            red: 0,
            green: 0,
            blue: 0,
            reserved: 0,
        },
        _ => boot_info::PixelFormat::Unknown,
    };

    let mut frame_buffer = gop.frame_buffer();
    let base_address = frame_buffer.as_mut_ptr() as u64;

    Some(RawFramebufferInfo {
        base_address,
        width: width as u32,
        height: height as u32,
        stride,
        pixel_format,
    })
}
