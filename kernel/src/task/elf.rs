//! Loading a program into an address space (Phase 2.1.3, ADR-0003 §3).
//!
//! `ferrous-elf` decides whether an image is acceptable and what goes where.
//! This module only maps and copies what it says.

use ferrous_elf::{AddressRange, ElfError, Limits, Segment, PAGE_SIZE};

use crate::memory::address_space::{AddressSpace, RegionKind, RegionMapError, VirtualRegion};
use crate::memory::paging::VirtualAddress;

/// Where programs are linked, and what they may take (ADR-0003 §2, §3).
const LIMITS: Limits = Limits {
    addresses: AddressRange {
        start: 0x1000_0000_0000,
        end: 0x1FFF_0000_0000,
    },
    memory: 4 * 1024 * 1024,
};

/// Why a program could not be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadError {
    /// The image is not acceptable.
    Image(ElfError),
    /// Its memory could not be mapped.
    Map(RegionMapError),
}

/// Load the program in `image` into `space`. Returns its entry point.
///
/// # Errors
///
/// [`LoadError`]. `space` may then hold a part of the program, so it is only
/// good for being destroyed.
///
/// # Safety
///
/// As [`AddressSpace::map_region`].
pub unsafe fn load(image: &[u8], space: &mut AddressSpace) -> Result<u64, LoadError> {
    let program = ferrous_elf::parse(image, LIMITS).map_err(LoadError::Image)?;
    for segment in program.segments() {
        let region = VirtualRegion {
            base: address(segment.first_page),
            size: (segment.pages * PAGE_SIZE) as usize, // <= LIMITS.memory
            kind: if segment.writable {
                RegionKind::Data
            } else {
                RegionKind::Code
            },
        };
        // SAFETY: the caller's contract. The pages arrive cleared, which is
        // what the part of a segment beyond the file has to be.
        unsafe { space.map_region(region) }.map_err(LoadError::Map)?;
        // SAFETY: the segment was just mapped.
        unsafe { copy_segment(image, segment, space) };
    }
    Ok(program.entry())
}

/// Copy a segment's bytes from the file, through the identity map: `space` is
/// not the active one, and the segment may not be writable in it.
///
/// # Safety
///
/// Every page of `segment` must be mapped in `space` to a frame that nothing
/// else uses.
unsafe fn copy_segment(image: &[u8], segment: &Segment, space: &AddressSpace) {
    let mut at = segment.address;
    let mut rest = &image[segment.file.clone()];
    while !rest.is_empty() {
        let in_page = (PAGE_SIZE - at % PAGE_SIZE) as usize;
        let (chunk, tail) = rest.split_at(in_page.min(rest.len()));
        let frame = space.translate(address(at)).expect("just mapped");
        // SAFETY: `translate` returns where `at` is in its frame, the chunk
        // ends within that page, and frames are identity-mapped.
        unsafe { core::ptr::copy_nonoverlapping(chunk.as_ptr(), frame as *mut u8, chunk.len()) };
        at += chunk.len() as u64;
        rest = tail;
    }
}

fn address(at: u64) -> VirtualAddress {
    VirtualAddress::try_new(at).expect("LIMITS lie in the user half")
}

/// Load a small program and check what is in memory. What makes an image
/// acceptable is covered by the host tests of `ferrous-elf`.
///
/// # Panics
///
/// On any failed check.
///
/// # Safety
///
/// As [`load`].
pub unsafe fn smoke_test() {
    log::info!("ELF loader smoke test (Phase 2.1.3)");
    const CODE: u64 = 0x1000_0000_0FFC; // four bytes before a page boundary
    let mut image = [0_u8; 128];
    image[..8].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]);
    for (at, bytes) in [
        (16, &2_u16.to_le_bytes()[..]), // ET_EXEC
        (18, &62_u16.to_le_bytes()),    // x86-64
        (24, &CODE.to_le_bytes()),
        (32, &64_u64.to_le_bytes()), // program headers
        (54, &56_u16.to_le_bytes()),
        (56, &1_u16.to_le_bytes()),
        (64, &1_u32.to_le_bytes()), // PT_LOAD
        (68, &5_u32.to_le_bytes()), // read, execute
        (72, &120_u64.to_le_bytes()),
        (80, &CODE.to_le_bytes()),
        (96, &8_u64.to_le_bytes()),
        (104, &16_u64.to_le_bytes()),
        (120, &[0x90; 8]),
    ] {
        image[at..at + bytes.len()].copy_from_slice(bytes);
    }

    // SAFETY (all blocks): the caller's contract; the space is never entered.
    let mut space = unsafe { AddressSpace::new() }.expect("address space");
    assert_eq!(unsafe { load(&image, &mut space) }, Ok(CODE));
    assert_eq!(space.region_count(), 1);
    let byte = |at: u64| {
        let frame = space.translate(address(at)).expect("mapped");
        // SAFETY: a mapped byte of this test's program, identity-mapped.
        unsafe { (frame as *const u8).read_volatile() }
    };
    for n in 0..16 {
        let expected = if n < 8 { 0x90 } else { 0 };
        assert_eq!(byte(CODE + n), expected, "byte {n}");
    }
    assert_eq!(byte(CODE - 1), 0, "the rest of the page is cleared");
    unsafe { space.destroy() };

    image[16] = 3; // ET_DYN
    let mut space = unsafe { AddressSpace::new() }.expect("address space");
    let refused = unsafe { load(&image, &mut space) };
    assert_eq!(refused, Err(LoadError::Image(ElfError::Unsupported)));
    assert_eq!(space.region_count(), 0);
    unsafe { space.destroy() };
    log::info!("[OK] 16.1) ELF loader tests passed");
}
