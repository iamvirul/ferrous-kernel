//! [`Rights`]: the capability rights bitmask (ADR-0005 §2).

use crate::CapError;

/// A set of rights. Bit positions are fixed by ADR-0005; what each bit
/// allows depends on the object type (see [`ObjectType::valid_rights`]).
///
/// Bits 5..=31 are reserved and can never be set: [`Rights::from_bits`]
/// rejects them, and the constants only combine defined bits.
///
/// [`ObjectType::valid_rights`]: crate::ObjectType::valid_rights
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct Rights(u32);

impl Rights {
    /// No rights.
    pub const NONE: Rights = Rights(0);
    /// Bit 0: receive (endpoint), map readable (memory), query state
    /// (process/task), `in` (I/O ports), wait (IRQ).
    pub const READ: Rights = Rights(1 << 0);
    /// Bit 1: send (endpoint), map writable (memory), `out` (I/O ports).
    pub const WRITE: Rights = Rights(1 << 1);
    /// Bit 2: map executable (memory).
    pub const EXECUTE: Rights = Rights(1 << 2);
    /// Bit 3: may delegate this capability to another table (all types).
    pub const GRANT: Rights = Rights(1 << 3);
    /// Bit 4: kill / suspend / set priority (process/task), close
    /// (endpoint), ack / mask (IRQ).
    pub const CONTROL: Rights = Rights(1 << 4);
    /// Every defined bit.
    pub const ALL: Rights =
        Rights(Self::READ.0 | Self::WRITE.0 | Self::EXECUTE.0 | Self::GRANT.0 | Self::CONTROL.0);

    /// Validate raw bits (e.g. a syscall argument).
    ///
    /// # Errors
    ///
    /// [`CapError::InvalidRights`] if any reserved bit is set.
    pub const fn from_bits(bits: u32) -> Result<Rights, CapError> {
        if bits & !Self::ALL.0 != 0 {
            Err(CapError::InvalidRights)
        } else {
            Ok(Rights(bits))
        }
    }

    /// The raw bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// `self ∪ other`.
    #[must_use]
    pub const fn union(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }

    /// `true` if every right in `other` is also in `self` (`other ⊆ self`).
    pub const fn contains(self, other: Rights) -> bool {
        self.0 & other.0 == other.0
    }

    /// `true` if no right is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl core::ops::BitOr for Rights {
    type Output = Rights;

    fn bitor(self, rhs: Rights) -> Rights {
        self.union(rhs)
    }
}

#[cfg(test)]
mod tests {
    use super::Rights;
    use crate::CapError;

    #[test]
    fn bit_positions_are_fixed_by_the_adr() {
        assert_eq!(Rights::READ.bits(), 1);
        assert_eq!(Rights::WRITE.bits(), 2);
        assert_eq!(Rights::EXECUTE.bits(), 4);
        assert_eq!(Rights::GRANT.bits(), 8);
        assert_eq!(Rights::CONTROL.bits(), 16);
        assert_eq!(Rights::ALL.bits(), 0x1f);
    }

    #[test]
    fn from_bits_accepts_defined_bits() {
        assert_eq!(Rights::from_bits(0), Ok(Rights::NONE));
        assert_eq!(Rights::from_bits(0x1f), Ok(Rights::ALL));
        assert_eq!(Rights::from_bits(0b1001), Ok(Rights::READ | Rights::GRANT));
    }

    #[test]
    fn from_bits_rejects_every_reserved_bit() {
        for bit in 5..32 {
            assert_eq!(
                Rights::from_bits(1 << bit),
                Err(CapError::InvalidRights),
                "bit {bit}"
            );
        }
        assert_eq!(Rights::from_bits(u32::MAX), Err(CapError::InvalidRights));
    }

    #[test]
    fn contains_is_the_subset_relation() {
        let rw = Rights::READ | Rights::WRITE;
        assert!(rw.contains(Rights::READ));
        assert!(rw.contains(rw));
        assert!(rw.contains(Rights::NONE));
        assert!(!rw.contains(Rights::GRANT));
        assert!(!Rights::READ.contains(rw));
        assert!(Rights::NONE.is_empty());
        assert!(!rw.is_empty());
    }
}
