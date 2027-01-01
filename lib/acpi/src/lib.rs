//! `ferrous-acpi`: finds tables that the firmware left in memory (ADR-0017
//! §2).
//!
//! Firmware is not trusted to be correct. Every length is checked before it is
//! used, every table that is returned has a valid checksum, and the caller
//! decides which memory may be read at all ([`Memory`]). Nothing here panics or
//! reads without end, whatever the tables contain.
//!
//! Only static tables are read. Most of a machine's devices are described in
//! AML, a program in the DSDT that would need an interpreter.

#![no_std]
#![warn(missing_docs)]

// `#[test]` needs the std harness on the host; the crate itself stays no_std.
#[cfg(test)]
extern crate std;

/// Physical memory with ACPI tables in it.
pub trait Memory {
    /// The `len` bytes at physical address `address`, or `None` if they are
    /// not all memory that may be read.
    fn bytes(&self, address: u64, len: usize) -> Option<&[u8]>;
}

/// Why a table could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiError {
    /// There is no table with that signature.
    NotFound,
    /// A table is not in memory that may be read.
    Unreadable,
    /// A signature, length or checksum is wrong.
    Malformed,
}

/// Length of the header that every table but the RSDP starts with.
const HEADER_LEN: usize = 36;
/// Longer tables are refused. The longest are DSDTs, of some 100 KiB.
const MAX_TABLE_LEN: usize = 1024 * 1024;

/// Length of the first version of the RSDP, which has a checksum of its own.
const RSDP_V1_LEN: usize = 20;
/// Length of the RSDP since version 2. It says itself how long it is, in case a
/// later version adds something.
const RSDP_V2_LEN: usize = 36;
/// Longer ones are refused.
const MAX_RSDP_LEN: usize = 4096;

/// Signature of the FADT, the table with fixed hardware and its flags.
pub const FADT: [u8; 4] = *b"FACP";

/// Find the table with `signature`, starting from the RSDP at physical address
/// `rsdp`.
///
/// # Errors
///
/// [`AcpiError`]. A broken table is an error only if it is on the way, or the
/// one that is looked for.
pub fn find_table(memory: &impl Memory, rsdp: u64, signature: [u8; 4]) -> Result<&[u8], AcpiError> {
    let (root, entry_len) = root_table(memory, rsdp)?;
    for entry in root[HEADER_LEN..].chunks_exact(entry_len) {
        let address = entry.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b));
        // One that cannot be read is not the one: its signature is unknown.
        let Some(header) = memory.bytes(address, HEADER_LEN) else {
            continue;
        };
        if header[..4] == signature {
            return table(memory, address, signature);
        }
    }
    Err(AcpiError::NotFound)
}

/// Whether the machine has a keyboard controller (i8042), if the FADT says so.
///
/// `None` if it is too old to say.
pub fn has_keyboard_controller(fadt: &[u8]) -> Option<bool> {
    /// The FADT has the flags below since this revision.
    const WITH_BOOT_FLAGS: u8 = 2;
    const REVISION: usize = 8;
    const BOOT_FLAGS: usize = 109;
    const KEYBOARD_CONTROLLER: u8 = 1 << 1;
    if *fadt.get(REVISION)? < WITH_BOOT_FLAGS {
        return None;
    }
    Some(fadt.get(BOOT_FLAGS)? & KEYBOARD_CONTROLLER != 0)
}

/// The table that lists all others, and how long an address in it is.
fn root_table(memory: &impl Memory, rsdp: u64) -> Result<(&[u8], usize), AcpiError> {
    let first = memory
        .bytes(rsdp, RSDP_V1_LEN)
        .ok_or(AcpiError::Unreadable)?;
    if first[..8] != *b"RSD PTR " || !sums_to_zero(first) {
        return Err(AcpiError::Malformed);
    }
    let revision = first[15];
    if revision >= 2 {
        let known = memory
            .bytes(rsdp, RSDP_V2_LEN)
            .ok_or(AcpiError::Unreadable)?;
        let len = u32::from_le_bytes(array(known, 20)) as usize;
        if !(RSDP_V2_LEN..=MAX_RSDP_LEN).contains(&len) {
            return Err(AcpiError::Malformed);
        }
        let whole = memory.bytes(rsdp, len).ok_or(AcpiError::Unreadable)?;
        if !sums_to_zero(whole) {
            return Err(AcpiError::Malformed);
        }
        let xsdt = u64::from_le_bytes(array(whole, 24));
        // Some firmware says version 2 and leaves it empty.
        if xsdt != 0 {
            return Ok((table(memory, xsdt, *b"XSDT")?, 8));
        }
    }
    let rsdt = u32::from_le_bytes(array(first, 16));
    Ok((table(memory, rsdt.into(), *b"RSDT")?, 4))
}

/// The whole table at `address`, if it is valid and has this signature.
fn table(memory: &impl Memory, address: u64, signature: [u8; 4]) -> Result<&[u8], AcpiError> {
    let header = memory
        .bytes(address, HEADER_LEN)
        .ok_or(AcpiError::Unreadable)?;
    let len = u32::from_le_bytes(array(header, 4)) as usize;
    if header[..4] != signature || !(HEADER_LEN..=MAX_TABLE_LEN).contains(&len) {
        return Err(AcpiError::Malformed);
    }
    let table = memory.bytes(address, len).ok_or(AcpiError::Unreadable)?;
    if sums_to_zero(table) {
        Ok(table)
    } else {
        Err(AcpiError::Malformed)
    }
}

/// The `N` bytes of `bytes` from `at` on, which the caller knows to exist.
fn array<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    core::array::from_fn(|n| bytes[at + n])
}

/// The checksum of ACPI tables: all bytes together are 0.
fn sums_to_zero(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    /// Memory that starts at `BASE`.
    struct Image(Vec<u8>);
    const BASE: u64 = 0x1000;

    impl Memory for Image {
        fn bytes(&self, address: u64, len: usize) -> Option<&[u8]> {
            let start = usize::try_from(address.checked_sub(BASE)?).ok()?;
            self.0.get(start..start.checked_add(len)?)
        }
    }

    impl Image {
        fn put(&mut self, address: u64, bytes: &[u8]) {
            let at = (address - BASE) as usize;
            self.0[at..at + bytes.len()].copy_from_slice(bytes);
        }

        fn at(&mut self, address: u64) -> &mut u8 {
            &mut self.0[(address - BASE) as usize]
        }
    }

    fn fix_sum(bytes: &mut [u8], at: usize) {
        bytes[at] = 0;
        bytes[at] = bytes.iter().fold(0u8, |s, b| s.wrapping_sub(*b));
    }

    fn make_table(signature: &[u8; 4], revision: u8, content: &[u8]) -> Vec<u8> {
        let mut t = vec![0; HEADER_LEN];
        t[..4].copy_from_slice(signature);
        t[8] = revision;
        t.extend_from_slice(content);
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        fix_sum(&mut t, 9);
        t
    }

    fn make_rsdp(revision: u8, rsdt: u32, xsdt: u64) -> Vec<u8> {
        let mut r = vec![0; RSDP_V2_LEN];
        r[..8].copy_from_slice(b"RSD PTR ");
        r[15] = revision;
        r[16..20].copy_from_slice(&rsdt.to_le_bytes());
        r[20..24].copy_from_slice(&(RSDP_V2_LEN as u32).to_le_bytes());
        r[24..32].copy_from_slice(&xsdt.to_le_bytes());
        fix_sum(&mut r[..RSDP_V1_LEN], 8);
        fix_sum(&mut r, 32);
        r
    }

    const RSDP_AT: u64 = 0x1000;
    const ROOT_AT: u64 = 0x1100;
    const OTHER_AT: u64 = 0x1204; // tables need not be aligned
    const FADT_AT: u64 = 0x1301;

    fn fadt(revision: u8, flags: u8) -> Vec<u8> {
        let mut content = vec![0; 80];
        content[109 - HEADER_LEN] = flags;
        make_table(&FADT, revision, &content)
    }

    fn machine(version: u8) -> Image {
        let mut image = Image(vec![0; 0x1000]);
        let addresses = [OTHER_AT, FADT_AT];
        let root = if version >= 2 {
            image.put(RSDP_AT, &make_rsdp(version, 0xFFFF_FFFF, ROOT_AT));
            let entries: Vec<u8> = addresses.iter().flat_map(|a| a.to_le_bytes()).collect();
            make_table(b"XSDT", 1, &entries)
        } else {
            image.put(RSDP_AT, &make_rsdp(version, ROOT_AT as u32, u64::MAX));
            let entries: Vec<u8> = addresses
                .iter()
                .flat_map(|a| (*a as u32).to_le_bytes())
                .collect();
            make_table(b"RSDT", 1, &entries)
        };
        image.put(ROOT_AT, &root);
        image.put(OTHER_AT, &make_table(b"HPET", 1, &[1, 2, 3]));
        image.put(FADT_AT, &fadt(3, 0b10));
        image
    }

    #[test]
    fn finds_a_table_through_both_kinds_of_root() {
        for version in [0, 2, 6] {
            let image = machine(version);
            let found = find_table(&image, RSDP_AT, FADT).unwrap();
            assert_eq!(found, fadt(3, 0b10));
            assert_eq!(find_table(&image, RSDP_AT, *b"HPET").unwrap().len(), 39);
            let missing = find_table(&image, RSDP_AT, *b"MCFG");
            assert_eq!(missing, Err(AcpiError::NotFound));
        }
    }

    #[test]
    fn the_rsdp_is_as_long_as_it_says() {
        let with_len = |len: u32, extra: &[u8]| {
            let mut rsdp = make_rsdp(2, 0, ROOT_AT);
            rsdp[20..24].copy_from_slice(&len.to_le_bytes());
            rsdp.extend_from_slice(extra);
            fix_sum(&mut rsdp, 32);
            let mut image = machine(2);
            image.put(RSDP_AT, &rsdp);
            find_table(&image, RSDP_AT, FADT).map(<[u8]>::len)
        };
        assert_eq!(with_len(36, &[]), Ok(116));
        assert_eq!(with_len(40, &[1, 2, 3, 4]), Ok(116));
        // The checksum is over more than is there to be checked, or less.
        assert_eq!(with_len(36, &[1]), Err(AcpiError::Malformed));
        for len in [0, 20, 35, 4097, u32::MAX] {
            assert_eq!(with_len(len, &[]), Err(AcpiError::Malformed), "{len}");
        }
    }

    #[test]
    fn an_empty_xsdt_address_falls_back_to_the_rsdt() {
        let mut image = machine(0);
        image.put(RSDP_AT, &make_rsdp(2, ROOT_AT as u32, 0));
        assert!(find_table(&image, RSDP_AT, FADT).is_ok());
    }

    #[test]
    fn a_wrong_byte_anywhere_on_the_way_is_noticed() {
        let places = [
            (RSDP_AT, RSDP_V2_LEN),
            (ROOT_AT, HEADER_LEN + 16),
            (FADT_AT, HEADER_LEN + 80),
        ];
        for (start, len) in places {
            for n in 0..len as u64 {
                let mut image = machine(2);
                *image.at(start + n) ^= 0x40;
                let found = find_table(&image, RSDP_AT, FADT);
                assert!(found.is_err(), "byte {n} of {start:#x}: {found:?}");
            }
        }
    }

    #[test]
    fn a_broken_table_that_nobody_asked_for_does_not_matter() {
        let mut image = machine(2);
        *image.at(OTHER_AT + 20) ^= 1;
        assert!(find_table(&image, RSDP_AT, FADT).is_ok());
        let broken = find_table(&image, RSDP_AT, *b"HPET");
        assert_eq!(broken, Err(AcpiError::Malformed));
    }

    #[test]
    fn addresses_that_may_not_be_read_are_not() {
        let image = machine(2);
        for rsdp in [0, BASE - 1, BASE + 0xFF0, u64::MAX, u64::MAX - 10] {
            let found = find_table(&image, rsdp, FADT);
            assert_eq!(found, Err(AcpiError::Unreadable), "{rsdp:#x}");
        }
        // The root elsewhere, and an entry elsewhere.
        let mut image = machine(2);
        image.put(RSDP_AT, &make_rsdp(2, 0, 0xFFFF_FFFF_FFFF_FFF0));
        let found = find_table(&image, RSDP_AT, FADT);
        assert_eq!(found, Err(AcpiError::Unreadable));
        let mut image = machine(2);
        let entries: Vec<u8> = [u64::MAX, FADT_AT]
            .iter()
            .flat_map(|a| a.to_le_bytes())
            .collect();
        image.put(ROOT_AT, &make_table(b"XSDT", 1, &entries));
        assert!(find_table(&image, RSDP_AT, FADT).is_ok(), "it is skipped");
    }

    #[test]
    fn another_table_is_not_taken_for_the_root() {
        // Valid, and it would even contain a fitting address.
        let mut image = machine(2);
        let other = make_table(b"HPET", 1, &FADT_AT.to_le_bytes());
        image.put(ROOT_AT, &other);
        let found = find_table(&image, RSDP_AT, FADT);
        assert_eq!(found, Err(AcpiError::Malformed));
    }

    #[test]
    fn lengths_are_not_believed() {
        for len in [0u32, 35, 1024 * 1024 + 1, u32::MAX] {
            let mut image = machine(2);
            image.put(FADT_AT + 4, &len.to_le_bytes());
            let found = find_table(&image, RSDP_AT, FADT);
            assert_eq!(found, Err(AcpiError::Malformed), "{len}");
        }
        // Allowed, but beyond the memory.
        let mut image = machine(2);
        image.put(FADT_AT + 4, &0x8000u32.to_le_bytes());
        let found = find_table(&image, RSDP_AT, FADT);
        assert_eq!(found, Err(AcpiError::Unreadable));
    }

    #[test]
    fn a_root_with_half_an_entry_or_none_is_fine() {
        for entries in [&[][..], &[1, 2, 3]] {
            let mut image = machine(2);
            image.put(ROOT_AT, &make_table(b"XSDT", 1, entries));
            let found = find_table(&image, RSDP_AT, FADT);
            assert_eq!(found, Err(AcpiError::NotFound));
        }
    }

    #[test]
    fn the_keyboard_controller_is_one_flag_of_newer_tables() {
        assert_eq!(has_keyboard_controller(&fadt(3, 0b10)), Some(true));
        assert_eq!(has_keyboard_controller(&fadt(2, 0xFF)), Some(true));
        assert_eq!(has_keyboard_controller(&fadt(3, 0b1111_1101)), Some(false));
        assert_eq!(has_keyboard_controller(&fadt(1, 0b10)), None, "reserved");
        let short = make_table(&FADT, 3, &[0xFF; 73]);
        assert_eq!(short.len(), 109);
        assert_eq!(has_keyboard_controller(&short), None);
        assert_eq!(has_keyboard_controller(&[]), None);
    }
}
