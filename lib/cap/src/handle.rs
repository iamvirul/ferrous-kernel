//! [`CapHandle`]: how user space names a capability (ADR-0005 §5).

use crate::CapError;

/// Opaque user-space name for a capability-table slot.
///
/// ```text
///  63          48 47                          16 15            0
/// +--------------+------------------------------+---------------+
/// |  reserved=0  |   slot generation (u32)      |  index (u16)  |
/// +--------------+------------------------------+---------------+
/// ```
///
/// The null handle is `0`. Live slots start at generation 1, so a zeroed
/// user variable can only ever decode as null.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct CapHandle(u64);

const INDEX_BITS: u32 = 16;
const GENERATION_SHIFT: u32 = INDEX_BITS;
const RESERVED_MASK: u64 = !((1u64 << (INDEX_BITS + u32::BITS)) - 1);

impl CapHandle {
    /// The null handle: names nothing, authorizes nothing.
    pub const NULL: CapHandle = CapHandle(0);

    /// Build a handle. Only the table hands these out.
    pub(crate) const fn new(index: u16, generation: u32) -> Self {
        Self(((generation as u64) << GENERATION_SHIFT) | index as u64)
    }

    /// Validate a raw value from user space.
    ///
    /// Only the encoding is checked here; the table checks the index and
    /// generation on use.
    ///
    /// # Errors
    ///
    /// [`CapError::InvalidHandle`] if any reserved bit (48..=63) is set.
    pub const fn from_raw(raw: u64) -> Result<Self, CapError> {
        if raw & RESERVED_MASK != 0 {
            Err(CapError::InvalidHandle)
        } else {
            Ok(Self(raw))
        }
    }

    /// The raw value passed to and from user space.
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// The slot index.
    pub const fn index(self) -> u16 {
        self.0 as u16
    }

    /// The slot generation.
    pub const fn generation(self) -> u32 {
        (self.0 >> GENERATION_SHIFT) as u32
    }

    /// `true` for the null handle.
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }
}

#[cfg(test)]
mod tests {
    use super::CapHandle;
    use crate::CapError;

    #[test]
    fn layout_matches_the_adr() {
        let h = CapHandle::new(0x00ab, 0xdead_beef);
        assert_eq!(h.raw(), 0x0000_dead_beef_00ab);
        assert_eq!(h.index(), 0x00ab);
        assert_eq!(h.generation(), 0xdead_beef);
        let max = CapHandle::new(u16::MAX, u32::MAX);
        assert_eq!(max.raw(), 0x0000_ffff_ffff_ffff);
    }

    #[test]
    fn from_raw_round_trips_valid_handles() {
        let h = CapHandle::new(5, 9);
        assert_eq!(CapHandle::from_raw(h.raw()), Ok(h));
        assert_eq!(CapHandle::from_raw(0), Ok(CapHandle::NULL));
    }

    #[test]
    fn from_raw_rejects_every_reserved_bit() {
        for bit in 48..64 {
            assert_eq!(
                CapHandle::from_raw(1 << bit),
                Err(CapError::InvalidHandle),
                "bit {bit}"
            );
        }
        assert_eq!(CapHandle::from_raw(u64::MAX), Err(CapError::InvalidHandle));
    }

    #[test]
    fn only_zero_is_null() {
        assert!(CapHandle::NULL.is_null());
        assert_eq!(CapHandle::NULL.raw(), 0);
        assert!(!CapHandle::new(0, 1).is_null());
        assert!(!CapHandle::new(1, 0).is_null());
    }
}
