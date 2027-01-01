//! What a new process may do before anyone delegates to it (ADR-0012).
//!
//! These constants are the whole of the kernel's initial grants. Adding an
//! authority means editing [`INIT_MANIFEST`]; nothing else grants one.

use crate::{ObjectRef, Rights};

/// One capability the kernel mints when it creates a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    /// What the capability names.
    pub object: ObjectRef,
    /// The rights it carries.
    pub rights: Rights,
}

/// Rights of the capability every process holds to itself.
///
/// There is no [`Rights::GRANT`]: a process cannot hand control of itself to
/// another (ADR-0012 §3).
pub const SELF_RIGHTS: Rights = Rights::READ.union(Rights::CONTROL);

/// The root authorities init receives after its self capability, in slot
/// order from slot 2. The resulting handles are ABI, so entries may only be
/// appended (ADR-0012 §4).
pub const INIT_MANIFEST: [Grant; 4] = [
    Grant {
        object: ObjectRef::FrameAllocator,
        rights: Rights::WRITE.union(Rights::GRANT),
    },
    Grant {
        object: ObjectRef::EndpointFactory,
        rights: Rights::WRITE.union(Rights::GRANT),
    },
    Grant {
        object: ObjectRef::DebugLog,
        rights: Rights::WRITE.union(Rights::GRANT),
    },
    Grant {
        object: ObjectRef::Devices,
        rights: Rights::WRITE.union(Rights::GRANT),
    },
];

#[cfg(test)]
mod tests {
    use super::{INIT_MANIFEST, SELF_RIGHTS};
    use crate::{Capability, ObjectId, ObjectRef, ObjectType, Rights};

    #[test]
    fn manifest_order_is_abi() {
        let types: std::vec::Vec<_> = INIT_MANIFEST
            .iter()
            .map(|g| g.object.object_type())
            .collect();
        assert_eq!(
            types,
            [
                ObjectType::FrameAllocator,
                ObjectType::EndpointFactory,
                ObjectType::DebugLog,
                ObjectType::Devices
            ]
        );
    }

    #[test]
    fn every_grant_is_mintable_usable_and_delegable() {
        for g in INIT_MANIFEST {
            assert!(Capability::new(g.object, g.rights).is_ok(), "{g:?}");
            assert_eq!(g.rights, Rights::WRITE | Rights::GRANT, "{g:?}");
        }
    }

    #[test]
    fn self_capability_is_mintable_and_cannot_be_delegated() {
        let object = ObjectRef::Process(ObjectId::new(1, 0));
        assert!(Capability::new(object, SELF_RIGHTS).is_ok());
        assert_eq!(SELF_RIGHTS, Rights::READ | Rights::CONTROL);
        assert!(!SELF_RIGHTS.contains(Rights::GRANT));
    }
}
