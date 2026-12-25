//! `ferrous-elf`: decide whether a file is a program that can be loaded, and
//! what to map where (ADR-0003 §3).
//!
//! Pure, `no_std`, `unsafe`-free and host-testable. An image may come from any
//! process that is allowed to start others, so **every field is hostile**
//! until checked. [`parse`] looks at the bytes once and returns a [`Program`]
//! whose segments lie inside the file and inside the allowed range, and never
//! share a page. The kernel maps that and does not look at the headers again.
//!
//! Accepted are static `ET_EXEC` files for x86-64. Anything that would need a
//! dynamic linker, relocation or thread-local storage is refused rather than
//! loaded wrongly.

#![no_std]
#![warn(missing_docs)]

// `#[test]` needs the std harness on the host; the crate itself stays no_std.
#[cfg(test)]
extern crate std;

use core::ops::Range;

/// Pages are the unit of mapping.
pub const PAGE_SIZE: u64 = 4096;
/// Most segments a program may load. A linker makes three or four.
pub const MAX_SEGMENTS: usize = 8;

const HEADER_SIZE: usize = 64;
const PROGRAM_HEADER_SIZE: usize = 56;
/// More than any real program has; bounds the loop over them.
const MAX_PROGRAM_HEADERS: u16 = 32;

const MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const CLASS_64: u8 = 2;
const LITTLE_ENDIAN: u8 = 1;
const VERSION: u8 = 1;
const TYPE_EXEC: u16 = 2;
const MACHINE_X86_64: u16 = 62;

const SEGMENT_LOAD: u32 = 1;
const SEGMENT_DYNAMIC: u32 = 2;
const SEGMENT_INTERPRETER: u32 = 3;
const SEGMENT_TLS: u32 = 7;

const FLAG_EXECUTE: u32 = 1;
const FLAG_WRITE: u32 = 2;

/// Why an image cannot be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    /// Not an ELF file, or cut off before the end of its headers.
    NotElf,
    /// An ELF file, but not a static 64-bit little-endian x86-64 executable.
    Unsupported,
    /// Too many program headers or segments.
    TooManySegments,
    /// A segment is not inside the file, or shorter in memory than in it.
    BadSegment,
    /// A segment lies outside the allowed addresses.
    OutOfRange,
    /// Two segments share a page, so they could not have different access.
    Overlap,
    /// The segments together need more memory than allowed.
    TooLarge,
    /// The entry point is not in an executable segment.
    BadEntry,
}

/// Where a program may be, and how much memory it may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The addresses its segments must lie in.
    pub addresses: AddressRange,
    /// Most bytes of memory, counting whole pages.
    pub memory: u64,
}

/// A half-open range of addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressRange {
    /// First address.
    pub start: u64,
    /// One past the last address.
    pub end: u64,
}

/// A part of the file to place in memory. Whatever follows the bytes from the
/// file, up to the end of its last page, must be zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Address of its first byte.
    pub address: u64,
    /// First address of its first page.
    pub first_page: u64,
    /// Number of pages it touches; at least 1.
    pub pages: u64,
    /// Its bytes in the file. Inside the file, and fits in its pages.
    pub file: Range<usize>,
    /// The program may write to it.
    pub writable: bool,
    /// The program may execute it.
    pub executable: bool,
}

/// A program that can be loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    entry: u64,
    segments: [Option<Segment>; MAX_SEGMENTS],
}

impl Program {
    /// Address of the first instruction.
    pub fn entry(&self) -> u64 {
        self.entry
    }

    /// Its segments, in the order of the file.
    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter().flatten()
    }
}

/// Check that `image` is a program within `limits`.
///
/// # Errors
///
/// The first [`ElfError`] found.
pub fn parse(image: &[u8], limits: Limits) -> Result<Program, ElfError> {
    let header = image.get(..HEADER_SIZE).ok_or(ElfError::NotElf)?;
    if header[..4] != MAGIC {
        return Err(ElfError::NotElf);
    }
    let supported = header[4] == CLASS_64
        && header[5] == LITTLE_ENDIAN
        && header[6] == VERSION
        && u16_at(header, 16) == TYPE_EXEC
        && u16_at(header, 18) == MACHINE_X86_64
        && usize::from(u16_at(header, 54)) == PROGRAM_HEADER_SIZE;
    if !supported {
        return Err(ElfError::Unsupported);
    }
    let count = u16_at(header, 56);
    if count > MAX_PROGRAM_HEADERS {
        return Err(ElfError::TooManySegments);
    }

    let table = usize::try_from(u64_at(header, 32)).map_err(|_| ElfError::NotElf)?;
    let table_size = usize::from(count) * PROGRAM_HEADER_SIZE; // <= 1792
    let table = table
        .checked_add(table_size)
        .and_then(|end| image.get(table..end))
        .ok_or(ElfError::NotElf)?;

    let mut program = Program {
        entry: u64_at(header, 24),
        segments: [const { None }; MAX_SEGMENTS],
    };
    let mut loaded = 0;
    let mut memory = 0_u64;
    for header in table.chunks_exact(PROGRAM_HEADER_SIZE) {
        match u32_at(header, 0) {
            SEGMENT_LOAD => {}
            SEGMENT_DYNAMIC | SEGMENT_INTERPRETER | SEGMENT_TLS => {
                return Err(ElfError::Unsupported);
            }
            _ => continue, // notes and hints
        }
        let Some(segment) = segment(header, image.len(), limits.addresses)? else {
            continue;
        };
        if program
            .segments()
            .any(|other| shares_a_page(other, &segment))
        {
            return Err(ElfError::Overlap);
        }
        // Neither can overflow: at most 8 segments, each inside `addresses`.
        memory = memory.saturating_add(segment.pages.saturating_mul(PAGE_SIZE));
        if memory > limits.memory {
            return Err(ElfError::TooLarge);
        }
        *program
            .segments
            .get_mut(loaded)
            .ok_or(ElfError::TooManySegments)? = Some(segment);
        loaded += 1;
    }

    let entry = program.entry;
    let in_code = |s: &Segment| {
        // The part from the file: running into zeroes is no program.
        s.executable && (s.address..s.address + s.file.len() as u64).contains(&entry)
    };
    if !program.segments().any(in_code) {
        return Err(ElfError::BadEntry);
    }
    Ok(program)
}

/// The loadable segment a program header describes. `None` if it is empty.
fn segment(
    header: &[u8],
    image_len: usize,
    allowed: AddressRange,
) -> Result<Option<Segment>, ElfError> {
    let flags = u32_at(header, 4);
    let offset = u64_at(header, 8);
    let address = u64_at(header, 16);
    let file_size = u64_at(header, 32);
    let memory_size = u64_at(header, 40);
    if file_size > memory_size {
        return Err(ElfError::BadSegment);
    }
    if memory_size == 0 {
        return Ok(None);
    }

    let file_end = offset.checked_add(file_size).ok_or(ElfError::BadSegment)?;
    if file_end > image_len as u64 {
        return Err(ElfError::BadSegment);
    }
    let end = address
        .checked_add(memory_size)
        .ok_or(ElfError::OutOfRange)?;
    let first_page = address - address % PAGE_SIZE;
    if first_page < allowed.start || end > allowed.end {
        return Err(ElfError::OutOfRange);
    }
    Ok(Some(Segment {
        address,
        first_page,
        pages: (end - first_page).div_ceil(PAGE_SIZE),
        // Both are at most `image_len`, a `usize`.
        file: offset as usize..file_end as usize,
        writable: flags & FLAG_WRITE != 0,
        executable: flags & FLAG_EXECUTE != 0,
    }))
}

fn shares_a_page(a: &Segment, b: &Segment) -> bool {
    // Neither end can overflow: both segments are inside the allowed range.
    let end = |s: &Segment| s.first_page + s.pages * PAGE_SIZE;
    a.first_page < end(b) && b.first_page < end(a)
}

/// Little-endian fields. The callers pass headers of a fixed size and
/// constant offsets inside them.
fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(core::array::from_fn(|i| bytes[at + i]))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(core::array::from_fn(|i| bytes[at + i]))
}

#[cfg(test)]
mod tests;
