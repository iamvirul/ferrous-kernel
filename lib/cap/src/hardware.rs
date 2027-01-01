//! Hardware that a driver can be given (ADR-0016): I/O ports and device
//! memory, and the bitmap with which the CPU checks ports.
//!
//! Everything here is a range that can only be made smaller, so a capability
//! derived from another never reaches anything new.

/// Bytes in a page, the unit in which device memory is given out.
pub const DEVICE_PAGE_SIZE: u64 = 4096;

/// Physical addresses have at most 52 bits, so page numbers have 40.
const PAGE_NUMBERS: u64 = 1 << 40;

/// Consecutive I/O ports. Never empty.
///
/// Holds the last port instead of a length, because there are 65536 ports and
/// a `u16` cannot count them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortRange {
    first: u16,
    last: u16,
}

impl PortRange {
    /// Every port. What all other ranges are part of.
    pub const ALL: PortRange = PortRange {
        first: 0,
        last: u16::MAX,
    };

    /// `count` ports from `first` on. `None` if that is none, or more than
    /// there are.
    pub const fn new(first: u16, count: u32) -> Option<Self> {
        Self::ALL.part(first as u64, count as u64)
    }

    /// The first port.
    pub const fn first(self) -> u16 {
        self.first
    }

    /// The last port, which belongs to the range.
    pub const fn last(self) -> u16 {
        self.last
    }

    /// How many ports there are.
    pub const fn count(self) -> u32 {
        (self.last - self.first) as u32 + 1
    }

    /// `count` of these ports, leaving out the first `skip`. `None` if that is
    /// none, or not all of them are in this range.
    pub const fn part(self, skip: u64, count: u64) -> Option<Self> {
        if !fits(skip, count, self.count() as u64) {
            return None;
        }
        let first = self.first + skip as u16;
        Some(Self {
            first,
            last: first + (count - 1) as u16,
        })
    }
}

/// Consecutive pages of device memory. Never empty.
///
/// Stored in 16-bit pieces: that way a [`Capability`](crate::Capability) is as
/// small with one as without.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeviceRange {
    first_page: [u16; 3],
    pages: [u16; 2],
}

impl DeviceRange {
    /// `pages` pages from physical address `base` on. `None` if that is none,
    /// if `base` is not the start of a page, or if the end is beyond what a
    /// physical address can be.
    pub const fn new(base: u64, pages: u32) -> Option<Self> {
        let first = base / DEVICE_PAGE_SIZE;
        if !base.is_multiple_of(DEVICE_PAGE_SIZE) || !fits(first, pages as u64, PAGE_NUMBERS) {
            return None;
        }
        Some(Self {
            first_page: [first as u16, (first >> 16) as u16, (first >> 32) as u16],
            pages: [pages as u16, (pages >> 16) as u16],
        })
    }

    /// Physical address of the first byte.
    pub const fn base(self) -> u64 {
        let [low, middle, high] = self.first_page;
        (low as u64 | (middle as u64) << 16 | (high as u64) << 32) * DEVICE_PAGE_SIZE
    }

    /// How many pages there are.
    pub const fn pages(self) -> u32 {
        self.pages[0] as u32 | (self.pages[1] as u32) << 16
    }

    /// `pages` of these pages, leaving out the first `skip`. `None` if that is
    /// none, or not all of them are in this range.
    pub const fn part(self, skip: u64, pages: u64) -> Option<Self> {
        if !fits(skip, pages, self.pages() as u64) {
            return None;
        }
        Self::new(self.base() + skip * DEVICE_PAGE_SIZE, pages as u32)
    }
}

/// How many ranges of ports and device memory can be in use at once, by all
/// processes together.
pub const MAX_ATTACHMENTS: usize = 64;

/// How many pages of device memory can be mapped with one capability: 2 MiB.
pub const MAX_DEVICE_PAGES: u32 = 512;

/// Where device memory is mapped, in every process.
pub const DEVICE_WINDOW: u64 = 0x0000_5000_0000_0000;

const DEVICE_SIZE: u64 = MAX_DEVICE_PAGES as u64 * DEVICE_PAGE_SIZE;
/// Distance between two attachments. Only the first half is ever mapped, so
/// the other half guards both neighbours.
const DEVICE_STRIDE: u64 = 2 * DEVICE_SIZE;

/// What one page table maps.
const PAGE_TABLE_SIZE: u64 = 512 * DEVICE_PAGE_SIZE;
// So that one attachment needs one page table, never two.
const _: () = assert!(DEVICE_SIZE <= PAGE_TABLE_SIZE);
const _: () = assert!(DEVICE_STRIDE.is_multiple_of(PAGE_TABLE_SIZE));

/// Where the device memory in attachment `slot` is mapped.
pub const fn device_address(slot: usize) -> u64 {
    DEVICE_WINDOW + slot as u64 * DEVICE_STRIDE
}

/// `true` if `[start, end)` touches the window for device memory or the guard
/// below it. Nothing else may be mapped there.
pub const fn is_device_window(start: u64, end: u64) -> bool {
    start < device_address(MAX_ATTACHMENTS) && end > DEVICE_WINDOW - DEVICE_SIZE
}

/// `true` if `count` things, not none, can follow `skip` others among `total`.
const fn fits(skip: u64, count: u64, total: u64) -> bool {
    // Written so that nothing can overflow.
    count != 0 && count <= total && skip <= total - count
}

/// How many separate port ranges one process can use at once.
pub const MAX_PORT_RANGES: usize = 8;

/// The ports that a process may access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PortSet {
    /// Filled from the front.
    ranges: [Option<PortRange>; MAX_PORT_RANGES],
}

/// A [`PortSet`] has no room for another range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortSetFull;

impl PortSet {
    /// No ports.
    pub const EMPTY: PortSet = PortSet {
        ranges: [None; MAX_PORT_RANGES],
    };

    /// Add `range`. It may overlap others.
    ///
    /// # Errors
    ///
    /// [`PortSetFull`]; the set is unchanged.
    pub fn add(&mut self, range: PortRange) -> Result<(), PortSetFull> {
        let free = self.ranges.iter_mut().find(|slot| slot.is_none());
        *free.ok_or(PortSetFull)? = Some(range);
        Ok(())
    }

    /// `true` if there are no ports in it.
    pub const fn is_empty(&self) -> bool {
        self.ranges[0].is_none()
    }

    fn iter(&self) -> impl Iterator<Item = PortRange> + '_ {
        self.ranges.iter().flatten().copied()
    }
}

/// Bytes of bitmap that the CPU may look at: a bit for every port, and one
/// byte more, because it always reads two.
const BITMAP_BYTES: usize = 65536 / 8 + 1;

/// The I/O permission bitmap of the task state segment, in the form that the
/// CPU reads. A set bit denies the port.
#[repr(transparent)]
pub struct PortBitmap([u8; BITMAP_BYTES]);

impl PortBitmap {
    /// Every port is denied.
    pub const fn new() -> Self {
        Self([0xFF; BITMAP_BYTES])
    }

    /// Deny what `old` allowed and allow what `new` allows. If exactly `old`
    /// was allowed before, exactly `new` is afterwards.
    ///
    /// The time depends on the sizes of the ranges, not on that of the bitmap.
    pub fn replace(&mut self, old: &PortSet, new: &PortSet) {
        for range in old.iter() {
            self.for_bits(range, |byte, bits| *byte |= bits);
        }
        for range in new.iter() {
            self.for_bits(range, |byte, bits| *byte &= !bits);
        }
    }

    /// `true` if the CPU would let a program access `port`.
    pub const fn allows(&self, port: u16) -> bool {
        self.0[port as usize / 8] & 1 << (port % 8) == 0
    }

    /// Call `f` for every byte with a bit for one of these ports, and a mask
    /// of those bits.
    fn for_bits(&mut self, range: PortRange, mut f: impl FnMut(&mut u8, u8)) {
        let (first, last) = (usize::from(range.first), usize::from(range.last));
        for (index, byte) in self.0[..=last / 8].iter_mut().enumerate().skip(first / 8) {
            let from = if index == first / 8 { first % 8 } else { 0 };
            let to = if index == last / 8 { last % 8 } else { 7 };
            f(byte, 0xFF << from & 0xFF >> (7 - to));
        }
    }
}

impl Default for PortBitmap {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn ports(first: u16, count: u32) -> PortRange {
        PortRange::new(first, count).unwrap()
    }

    fn set(ranges: &[PortRange]) -> PortSet {
        let mut set = PortSet::EMPTY;
        ranges.iter().for_each(|r| set.add(*r).unwrap());
        set
    }

    fn allowed(bitmap: &PortBitmap) -> Vec<u16> {
        (0..=u16::MAX).filter(|p| bitmap.allows(*p)).collect()
    }

    #[test]
    fn port_ranges_know_their_ends() {
        let com1 = ports(0x3F8, 8);
        assert_eq!((com1.first(), com1.last(), com1.count()), (0x3F8, 0x3FF, 8));
        assert_eq!(PortRange::ALL.count(), 65536);
        assert_eq!(PortRange::new(0, 65536), Some(PortRange::ALL));
        assert_eq!(ports(u16::MAX, 1).last(), u16::MAX);
    }

    #[test]
    fn port_ranges_are_never_empty_or_beyond_the_last_port() {
        assert_eq!(PortRange::new(0x3F8, 0), None);
        assert_eq!(PortRange::new(u16::MAX, 2), None);
        assert_eq!(PortRange::new(1, 65536), None);
        assert_eq!(PortRange::new(0, 65537), None);
        assert_eq!(PortRange::new(0, u32::MAX), None);
    }

    #[test]
    fn a_part_of_ports_stays_inside() {
        let com1 = ports(0x3F8, 8);
        assert_eq!(com1.part(0, 8), Some(com1));
        assert_eq!(com1.part(7, 1), Some(ports(0x3FF, 1)));
        assert_eq!(com1.part(2, 3), Some(ports(0x3FA, 3)));
        for (skip, count) in [
            (0, 9),
            (1, 8),
            (8, 1),
            (8, 0),
            (0, 0),
            (u64::MAX, 1),
            (u64::MAX, 2),
            (1, u64::MAX),
            (1 << 16, 1), // would be 0 as a u16
            (0, (1 << 32) + 1),
        ] {
            assert_eq!(com1.part(skip, count), None, "{skip} {count}");
        }
    }

    #[test]
    fn device_ranges_keep_every_bit() {
        for (base, pages) in [
            (0, 1),
            (0xFED0_0000, 1),
            (0x0000_5678_9ABC_D000, 0x1234_5678),
            (0x000F_FFFF_FFFF_F000, 1), // the last page there can be
            (0, u32::MAX),
        ] {
            let range = DeviceRange::new(base, pages).unwrap();
            assert_eq!((range.base(), range.pages()), (base, pages));
        }
    }

    #[test]
    fn device_ranges_are_whole_pages_that_exist() {
        assert_eq!(DeviceRange::new(0xFED0_0000, 0), None);
        assert_eq!(DeviceRange::new(0xFED0_0001, 1), None);
        assert_eq!(DeviceRange::new(0xFED0_0800, 1), None);
        assert_eq!(DeviceRange::new(0x000F_FFFF_FFFF_F000, 2), None);
        assert_eq!(DeviceRange::new(1 << 52, 1), None);
        assert_eq!(DeviceRange::new(u64::MAX - 4095, 1), None);
    }

    #[test]
    fn a_part_of_device_memory_stays_inside() {
        let whole = DeviceRange::new(0xFE00_0000, 16).unwrap();
        assert_eq!(whole.part(0, 16), Some(whole));
        assert_eq!(whole.part(15, 1), DeviceRange::new(0xFE00_F000, 1));
        for (skip, pages) in [
            (0, 17),
            (1, 16),
            (16, 1),
            (0, 0),
            (u64::MAX, 1),
            (1 << 52, 1),       // times 4096 that is 0
            (0, (1 << 32) + 1), // would be 1 as a u32
        ] {
            assert_eq!(whole.part(skip, pages), None, "{skip} {pages}");
        }
    }

    #[test]
    fn the_device_window_covers_every_attachment_and_its_guards() {
        let page = DEVICE_PAGE_SIZE;
        let first = DEVICE_WINDOW - DEVICE_SIZE;
        let last = device_address(MAX_ATTACHMENTS);
        assert!(is_device_window(first, first + page), "guard below");
        assert!(is_device_window(last - page, last), "guard above");
        assert!(is_device_window(0, u64::MAX), "a region around it all");
        assert!(!is_device_window(first - page, first), "just below");
        assert!(!is_device_window(last, last + page), "just above");
        for slot in 0..MAX_ATTACHMENTS {
            let end = device_address(slot) + DEVICE_SIZE;
            assert_eq!(device_address(slot + 1) - end, DEVICE_SIZE, "a guard");
        }
    }

    #[test]
    fn a_new_bitmap_denies_everything() {
        let bitmap = PortBitmap::new();
        assert!(allowed(&bitmap).is_empty());
        assert_eq!(core::mem::size_of::<PortBitmap>(), 8193);
        assert_eq!(bitmap.0[8192], 0xFF, "the CPU reads one byte more");
    }

    #[test]
    fn the_bitmap_allows_exactly_the_ports_in_the_set() {
        // Within a byte, across bytes, whole bytes, single ports, both ends.
        for (first, count) in [
            (0x3F8, 8),
            (0x3F9, 3),
            (0x3FC, 8),
            (0x3F5, 20),
            (0, 1),
            (7, 2),
            (u16::MAX, 1),
            (0, 65536),
        ] {
            let range = ports(first, count);
            let mut bitmap = PortBitmap::new();
            bitmap.replace(&PortSet::EMPTY, &set(&[range]));
            let expected: Vec<u16> = (range.first()..=range.last()).collect();
            assert_eq!(allowed(&bitmap), expected, "{first:#x} {count}");
            assert_eq!(bitmap.0[8192], 0xFF);
        }
    }

    #[test]
    fn replacing_leaves_nothing_of_the_old_set() {
        let a = set(&[ports(0x60, 1), ports(0x3F8, 8)]);
        let b = set(&[ports(0x3FC, 8)]);
        let mut bitmap = PortBitmap::new();
        bitmap.replace(&PortSet::EMPTY, &a);
        bitmap.replace(&a, &b);
        assert_eq!(
            allowed(&bitmap),
            (0x3FC..0x404).collect::<Vec<u16>>(),
            "ports in both sets stay, the others go"
        );
        bitmap.replace(&b, &PortSet::EMPTY);
        assert!(allowed(&bitmap).is_empty());
    }

    #[test]
    fn overlapping_ranges_in_one_set_are_fine() {
        let both = set(&[ports(0x10, 8), ports(0x14, 8)]);
        let one = set(&[ports(0x10, 8)]);
        let mut bitmap = PortBitmap::new();
        bitmap.replace(&PortSet::EMPTY, &both);
        assert_eq!(allowed(&bitmap), (0x10..0x1C).collect::<Vec<u16>>());
        bitmap.replace(&both, &one);
        assert_eq!(allowed(&bitmap), (0x10..0x18).collect::<Vec<u16>>());
    }

    #[test]
    fn a_port_set_fills_up() {
        let mut set = PortSet::EMPTY;
        assert!(set.is_empty());
        for n in 0..MAX_PORT_RANGES as u16 {
            assert_eq!(set.add(ports(n, 1)), Ok(()));
            assert!(!set.is_empty());
        }
        let full = set;
        assert_eq!(set.add(ports(100, 1)), Err(PortSetFull));
        assert_eq!(set, full);
    }
}
