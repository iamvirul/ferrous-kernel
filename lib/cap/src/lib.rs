//! `ferrous-cap`: capability data structures for Ferrous (Phase 2.3.1,
//! ADR-0005).
//!
//! Pure, `no_std`, `unsafe`-free, and host-testable. The kernel wraps the
//! table in an interrupt-safe lock, builds it in place on the heap, and adds
//! tracing (`kernel::cap`). The types themselves have no notion of
//! concurrency or allocation.
//!
//! # Items
//!
//! | Item | Purpose |
//! |------|---------|
//! | [`Capability`] | Kernel-only value: typed object reference + rights, and a badge for endpoints |
//! | [`ObjectRef`] / [`ObjectId`] / [`ObjectType`] | What a capability names |
//! | [`ObjectTable`] | Generation-checked storage for one kind of object (ADR-0006) |
//! | [`PortRange`] / [`DeviceRange`] | Hardware a driver can be given (ADR-0016) |
//! | [`DeviceTable`] / [`DeviceKind`] | All hardware that there are capabilities to (ADR-0017) |
//! | [`PortSet`] / [`PortBitmap`] | The ports of a process, and the form in which the CPU checks them |
//! | [`Rights`] | Fixed rights bits with per-type validity masks |
//! | [`CapHandle`] | User-space name for a slot: index + slot generation |
//! | [`CapabilityTable`] | Fixed 256-slot per-process table; slot 0 is null |
//! | [`DerivationTree`] / [`NodeId`] | Who was derived from whom; bounded revocation (ADR-0010) |
//! | [`INIT_MANIFEST`] / [`SELF_RIGHTS`] | What a new process starts with (ADR-0012) |
//! | [`CapError`] | Every way a capability operation can fail |
//!
//! # Unforgeability
//!
//! There is no conversion from raw bits to a [`Capability`]. User space only
//! ever holds [`CapHandle`]s, which name slots in its own kernel-held table.

#![no_std]
#![warn(missing_docs)]

// `#[test]` needs the std harness on the host; the crate itself stays no_std.
#[cfg(test)]
extern crate std;

mod capability;
mod derivation;
mod devices;
mod handle;
mod hardware;
mod manifest;
mod object;
mod object_table;
mod rights;
mod table;

pub use capability::Capability;
pub use derivation::{DerivationTree, NodeId};
pub use devices::{DeviceError, DeviceKind, DeviceTable, Resource, INTERRUPT_LINES};
pub use handle::CapHandle;
pub use hardware::{
    device_address, is_device_window, DeviceRange, PortBitmap, PortRange, PortSet, PortSetFull,
    DEVICE_PAGE_SIZE, DEVICE_WINDOW, MAX_ATTACHMENTS, MAX_DEVICE_PAGES, MAX_PORT_RANGES,
};
pub use manifest::{Grant, INIT_MANIFEST, SELF_RIGHTS};
pub use object::{ObjectId, ObjectRef, ObjectType};
pub use object_table::{ObjectTable, ObjectTableFull};
pub use rights::Rights;
pub use table::{CapEntry, CapabilityTable, Slot, CAP_TABLE_SLOTS, RECEIVED_LIMIT};

/// Errors returned by capability operations (ADR-0005 §6).
///
/// The variants stay distinct for tracing and tests. The syscall layer
/// (2.3.3) maps them to errnos. No variant carries an object identity, so an
/// error never reveals which object a stale capability used to name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CapError {
    /// Reserved handle bits are set, or the index is outside the table.
    InvalidHandle = 0,
    /// The null handle was used where a capability is required.
    Null = 1,
    /// An attempt to modify slot 0, the permanent null slot.
    NullSlot = 2,
    /// The slot is not occupied.
    EmptySlot = 3,
    /// The handle's generation does not match the slot: it refers to a
    /// capability that has since been removed.
    StaleHandle = 4,
    /// No free slot is left.
    TableFull = 5,
    /// Reserved rights bits are set, or bits that mean nothing for the
    /// object type.
    InvalidRights = 6,
    /// The capability names a different object type than the operation needs.
    WrongType = 7,
    /// The capability lacks some of the rights the operation needs.
    InsufficientRights = 8,
    /// The object's generation no longer matches: the object was destroyed.
    ObjectGone = 9,
    /// The capability's derivation node is dead: it, or an ancestor, was
    /// revoked (ADR-0010).
    Revoked = 10,
    /// No free derivation-tree node is left (ADR-0010).
    TreeFull = 11,
    /// The target table already holds its quota of capabilities delegated
    /// in by other processes (ADR-0011 §4).
    ReceiveQuotaFull = 12,
    /// The endpoint capability has a badge, which cannot be changed
    /// (ADR-0015 §1).
    AlreadyBadged = 13,
    /// The ports or pages asked for are not all part of the capability's own
    /// (ADR-0016 §2).
    OutOfRange = 14,
}

impl CapError {
    /// Number of variants; sizes per-error counters.
    pub const COUNT: usize = 15;

    /// Every variant, in discriminant order (`ALL[e.index()] == e`).
    pub const ALL: [CapError; Self::COUNT] = [
        CapError::InvalidHandle,
        CapError::Null,
        CapError::NullSlot,
        CapError::EmptySlot,
        CapError::StaleHandle,
        CapError::TableFull,
        CapError::InvalidRights,
        CapError::WrongType,
        CapError::InsufficientRights,
        CapError::ObjectGone,
        CapError::Revoked,
        CapError::TreeFull,
        CapError::ReceiveQuotaFull,
        CapError::AlreadyBadged,
        CapError::OutOfRange,
    ];

    /// Dense index in `0..COUNT`, for per-error counters.
    pub const fn index(self) -> usize {
        self as usize
    }
}

#[cfg(test)]
mod tests {
    use super::CapError;

    #[test]
    fn error_indices_are_dense_and_match_all() {
        for (i, e) in CapError::ALL.iter().enumerate() {
            assert_eq!(e.index(), i);
        }
    }
}
