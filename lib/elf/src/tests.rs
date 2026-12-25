//! Images are built field by field, so each test can break exactly one thing.

use std::vec;
use std::vec::Vec;

use super::*;

const START: u64 = 0x1000_0000_0000;
const LIMITS: Limits = Limits {
    addresses: AddressRange {
        start: START,
        end: START + (1 << 30),
    },
    memory: 64 * PAGE_SIZE,
};
const CODE: u32 = 5; // read, execute
const DATA: u32 = 6; // read, write

#[derive(Clone, Copy)]
struct Load {
    kind: u32,
    flags: u32,
    offset: u64,
    address: u64,
    file_size: u64,
    memory_size: u64,
}

fn load(flags: u32, address: u64, file_size: u64, memory_size: u64) -> Load {
    Load {
        kind: SEGMENT_LOAD,
        flags,
        offset: 0,
        address,
        file_size,
        memory_size,
    }
}

/// An image of 8 KiB with `segments` and the entry point `entry`.
fn image(entry: u64, segments: &[Load]) -> Vec<u8> {
    let mut image = vec![0; 8192];
    image[..4].copy_from_slice(&MAGIC);
    image[4..7].copy_from_slice(&[CLASS_64, LITTLE_ENDIAN, VERSION]);
    let mut put = |at: usize, bytes: &[u8]| image[at..at + bytes.len()].copy_from_slice(bytes);
    put(16, &TYPE_EXEC.to_le_bytes());
    put(18, &MACHINE_X86_64.to_le_bytes());
    put(24, &entry.to_le_bytes());
    put(32, &(HEADER_SIZE as u64).to_le_bytes());
    put(54, &(PROGRAM_HEADER_SIZE as u16).to_le_bytes());
    put(56, &(segments.len() as u16).to_le_bytes());
    for (i, s) in segments.iter().enumerate() {
        let at = HEADER_SIZE + i * PROGRAM_HEADER_SIZE;
        put(at, &s.kind.to_le_bytes());
        put(at + 4, &s.flags.to_le_bytes());
        put(at + 8, &s.offset.to_le_bytes());
        put(at + 16, &s.address.to_le_bytes());
        put(at + 32, &s.file_size.to_le_bytes());
        put(at + 40, &s.memory_size.to_le_bytes());
    }
    image
}

fn code() -> Load {
    load(CODE, START, 0x200, 0x200)
}

fn result(segments: &[Load]) -> Result<Program, ElfError> {
    parse(&image(START, segments), LIMITS)
}

#[test]
fn a_program_with_code_and_data() {
    // As a linker lays them out: not on a page boundary, but on pages of
    // their own, and with zeroed memory after the data.
    let data = Load {
        offset: 0x1200,
        ..load(DATA, START + 0x2200, 0x100, 0x1f00)
    };
    let program = parse(&image(START + 0x10, &[code(), data]), LIMITS).unwrap();
    assert_eq!(program.entry(), START + 0x10);
    let segments: Vec<_> = program.segments().cloned().collect();
    assert_eq!(
        segments[0],
        Segment {
            address: START,
            first_page: START,
            pages: 1,
            file: 0..0x200,
            writable: false,
            executable: true
        }
    );
    assert_eq!(
        segments[1],
        Segment {
            address: START + 0x2200,
            first_page: START + 0x2000,
            pages: 3, // 0x2200..0x4100
            file: 0x1200..0x1300,
            writable: true,
            executable: false
        }
    );
}

#[test]
fn only_static_x86_64_executables() {
    let good = image(START, &[code()]);
    assert!(parse(&good, LIMITS).is_ok());
    let broken = |at: usize, value: u8| {
        let mut image = good.clone();
        image[at] = value;
        parse(&image, LIMITS)
    };
    for at in 0..4 {
        assert_eq!(broken(at, 0), Err(ElfError::NotElf));
    }
    // 32-bit, big-endian, version, ET_DYN, machine, size of a table entry
    for (at, value) in [(4, 1), (5, 2), (6, 0), (16, 3), (18, 3), (54, 55)] {
        assert_eq!(broken(at, value), Err(ElfError::Unsupported), "byte {at}");
    }
    for kind in [SEGMENT_DYNAMIC, SEGMENT_INTERPRETER, SEGMENT_TLS] {
        let extra = Load { kind, ..code() };
        assert_eq!(result(&[code(), extra]), Err(ElfError::Unsupported));
    }
    let note = Load { kind: 4, ..code() };
    assert_eq!(result(&[note, code()]).unwrap().segments().count(), 1);
}

#[test]
fn every_truncation_is_an_error() {
    let mut whole = image(START, &[code(), load(DATA, START + 0x1000, 0x10, 0x10)]);
    whole.truncate(0x200);
    assert!(parse(&whole, LIMITS).is_ok());
    for len in 0..whole.len() {
        assert!(parse(&whole[..len], LIMITS).is_err(), "{len} bytes");
    }
}

#[test]
fn the_header_table_must_be_in_the_file() {
    for offset in [8192_u64, 8192 - 55, u64::MAX, u64::MAX - 55, 1 << 63] {
        let mut image = image(START, &[code()]);
        image[32..40].copy_from_slice(&offset.to_le_bytes());
        assert_eq!(parse(&image, LIMITS), Err(ElfError::NotElf), "{offset:#x}");
    }
    let mut many = image(START, &[code()]);
    many[56..58].copy_from_slice(&33_u16.to_le_bytes());
    assert_eq!(parse(&many, LIMITS), Err(ElfError::TooManySegments));
}

#[test]
fn a_segment_must_be_in_the_file() {
    let bad = Err(ElfError::BadSegment);
    for offset in [8192 - 0x1ff, u64::MAX, u64::MAX - 0x1ff] {
        assert_eq!(result(&[Load { offset, ..code() }]), bad, "{offset:#x}");
    }
    assert!(result(&[Load {
        offset: 8192 - 0x200,
        ..code()
    }])
    .is_ok());
    let longer_in_file = load(CODE, START, 0x201, 0x200);
    assert_eq!(result(&[longer_in_file]), bad);
}

#[test]
fn a_segment_must_be_in_the_allowed_range() {
    let end = LIMITS.addresses.end;
    let at = |address, size| result(&[code(), load(DATA, address, 0, size)]);
    let out = Err(ElfError::OutOfRange);
    assert_eq!(at(START - 1, 1), out);
    assert_eq!(at(START - 1, 0x1001), out);
    assert_eq!(at(0, 1), out);
    assert_eq!(at(0x40_0000, 0x1000), out, "the shared identity map");
    assert_eq!(at(0xFFFF_8000_0000_0000, 0x1000), out);
    assert_eq!(at(end, 1), out);
    assert_eq!(at(end - 1, 2), out);
    assert_eq!(at(u64::MAX, 2), out, "wraps");
    assert_eq!(at(START + 0x1000, u64::MAX), out, "wraps");
    assert!(at(end - 1, 1).is_ok());
}

#[test]
fn segments_never_share_a_page() {
    let second = |address, size| result(&[code(), load(DATA, address, 0, size)]);
    for (address, size) in [(START, 1), (START + 0x200, 1), (START + 0xfff, 0x1000)] {
        assert_eq!(second(address, size), Err(ElfError::Overlap));
    }
    assert!(second(START + 0x1000, 1).is_ok());
    // One that surrounds the other, in either order.
    let around = load(DATA, START, 0, 0x4000);
    let inside = load(CODE, START + 0x1000, 0x10, 0x10);
    for pair in [[around, inside], [inside, around]] {
        let image = image(START + 0x1000, &pair);
        assert_eq!(parse(&image, LIMITS), Err(ElfError::Overlap));
    }
}

#[test]
fn memory_is_limited_in_whole_pages() {
    let data = |pages: u64, extra: u64| {
        result(&[
            code(),
            load(DATA, START + 0x1000, 0, pages * PAGE_SIZE + extra),
        ])
    };
    assert!(data(63, 0).is_ok());
    assert_eq!(data(63, 1), Err(ElfError::TooLarge));
    assert_eq!(data(1000, 0), Err(ElfError::TooLarge));
}

#[test]
fn the_number_of_segments_is_limited() {
    let segments = |count: u64| -> Vec<Load> {
        (0..count)
            .map(|n| load(CODE, START + n * PAGE_SIZE, 1, 1))
            .collect()
    };
    assert!(result(&segments(8)).is_ok());
    assert_eq!(result(&segments(9)), Err(ElfError::TooManySegments));
}

#[test]
fn the_entry_point_must_be_code_from_the_file() {
    let segments = [
        load(CODE, START, 0x200, 0x300),
        load(DATA, START + 0x1000, 0x200, 0x200),
    ];
    let entry = |at| parse(&image(at, &segments), LIMITS).map(|p| p.entry());
    assert_eq!(entry(START), Ok(START));
    assert_eq!(entry(START + 0x1ff), Ok(START + 0x1ff));
    for at in [START + 0x200, START + 0x1000, START - 1, 0, u64::MAX] {
        assert_eq!(entry(at), Err(ElfError::BadEntry), "{at:#x}");
    }
    let empty = load(CODE, START, 0, 0);
    assert_eq!(result(&[empty]), Err(ElfError::BadEntry));
}

/// Whatever the bytes are, the answer is an error or a program that keeps
/// every promise. Changes one field at a time to values that tend to break
/// arithmetic, then many at random.
#[test]
fn no_image_breaks_a_promise() {
    let base = image(START, &[code(), load(DATA, START + 0x1000, 0x10, 0x2000)]);
    let check = |bytes: &[u8]| {
        let Ok(program) = parse(bytes, LIMITS) else {
            return false;
        };
        let mut used = std::collections::HashSet::new();
        for s in program.segments() {
            assert!(s.file.end <= bytes.len() && s.file.start <= s.file.end);
            assert!(s.pages >= 1 && s.first_page % PAGE_SIZE == 0);
            let end = s.first_page + s.pages * PAGE_SIZE;
            assert!(s.first_page >= START && end <= LIMITS.addresses.end);
            assert!(s.address >= s.first_page && s.address + s.file.len() as u64 <= end);
            for page in 0..s.pages {
                assert!(used.insert(s.first_page + page * PAGE_SIZE), "shared page");
            }
        }
        assert!(used.len() as u64 * PAGE_SIZE <= LIMITS.memory);
        true
    };
    assert!(check(&base));

    let nasty = [
        0,
        1,
        0xfff,
        0x1000,
        START,
        START - 1,
        1 << 63,
        u64::MAX,
        u64::MAX - 0xfff,
    ];
    for at in (0..HEADER_SIZE + 2 * PROGRAM_HEADER_SIZE).step_by(4) {
        for value in nasty {
            for width in [2, 4, 8] {
                let mut bytes = base.clone();
                bytes[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
                check(&bytes);
            }
        }
    }

    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut accepted = 0;
    for _ in 0..20_000 {
        let mut bytes = base.clone();
        for _ in 0..=random() % 3 {
            let at = random() as usize % (HEADER_SIZE + 2 * PROGRAM_HEADER_SIZE);
            bytes[at] = random() as u8;
        }
        accepted += usize::from(check(&bytes));
    }
    assert!(accepted > 100, "the loop must also see good images");
}
