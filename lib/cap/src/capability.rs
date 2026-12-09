//! [`Capability`]: the kernel-only capability value (ADR-0005 §3).

use crate::{CapError, ObjectRef, ObjectType, Rights};

/// A typed object reference plus rights. `Copy`, pointer-free, no `Drop`,
/// at most 16 bytes.
///
/// Fields are private and there is no conversion from raw bits, so the only
/// way to obtain one is [`Capability::new`] (minting, on object-creation
/// paths) or copying one out of a [`CapabilityTable`]. Derivation metadata
/// lives in the table slot, never in the value.
///
/// There is no null capability: "no capability" is the empty slot 0.
///
/// [`CapabilityTable`]: crate::CapabilityTable
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Capability {
    object: ObjectRef,
    rights: Rights,
}

// ADR-0005 §3: a capability is a small value, and `Option<Capability>` (a
// table slot's contents) costs nothing extra thanks to the enum tag's niche.
const _: () = assert!(core::mem::size_of::<Capability>() <= 16);
const _: () =
    assert!(core::mem::size_of::<Option<Capability>>() == core::mem::size_of::<Capability>());

impl Capability {
    /// Mint a capability.
    ///
    /// Call only on object-creation paths and when building the initial
    /// capability space; every call site is part of the minting audit list.
    ///
    /// # Errors
    ///
    /// [`CapError::InvalidRights`] if `rights` contains bits that mean
    /// nothing for the object's type. That is a kernel bug; the kernel's
    /// minting wrapper asserts on it in debug builds.
    pub const fn new(object: ObjectRef, rights: Rights) -> Result<Self, CapError> {
        if !object.object_type().valid_rights().contains(rights) {
            return Err(CapError::InvalidRights);
        }
        Ok(Self { object, rights })
    }

    /// The object this capability names.
    pub const fn object(&self) -> ObjectRef {
        self.object
    }

    /// The object's type.
    pub const fn object_type(&self) -> ObjectType {
        self.object.object_type()
    }

    /// The rights this capability carries.
    pub const fn rights(&self) -> Rights {
        self.rights
    }

    /// Authorize an operation that needs an object of type `expected` and
    /// the rights in `needed`. Returns the object to resolve on success.
    ///
    /// # Errors
    ///
    /// - [`CapError::WrongType`] if the capability names another type.
    /// - [`CapError::InsufficientRights`] if `needed ⊄ rights`.
    pub const fn require(
        &self,
        expected: ObjectType,
        needed: Rights,
    ) -> Result<ObjectRef, CapError> {
        if self.object_type().as_u8() != expected.as_u8() {
            return Err(CapError::WrongType);
        }
        if !self.rights.contains(needed) {
            return Err(CapError::InsufficientRights);
        }
        Ok(self.object)
    }
}

#[cfg(test)]
mod tests {
    use super::Capability;
    use crate::{CapError, ObjectId, ObjectRef, ObjectType, Rights};

    const EP: ObjectRef = ObjectRef::Endpoint(ObjectId::new(1, 1));

    #[test]
    fn new_accepts_rights_within_the_type_mask() {
        let cap = Capability::new(EP, Rights::READ | Rights::WRITE).unwrap();
        assert_eq!(cap.object(), EP);
        assert_eq!(cap.object_type(), ObjectType::Endpoint);
        assert_eq!(cap.rights(), Rights::READ | Rights::WRITE);
        assert!(Capability::new(EP, Rights::NONE).is_ok());
    }

    #[test]
    fn new_rejects_rights_meaningless_for_the_type() {
        assert_eq!(
            Capability::new(EP, Rights::EXECUTE),
            Err(CapError::InvalidRights)
        );
        assert_eq!(
            Capability::new(ObjectRef::Irq { line: 1 }, Rights::WRITE),
            Err(CapError::InvalidRights)
        );
        assert_eq!(
            Capability::new(ObjectRef::Task(ObjectId::new(0, 1)), Rights::ALL),
            Err(CapError::InvalidRights)
        );
    }

    #[test]
    fn require_checks_type_before_rights() {
        let cap = Capability::new(EP, Rights::WRITE).unwrap();
        assert_eq!(cap.require(ObjectType::Endpoint, Rights::WRITE), Ok(EP));
        assert_eq!(cap.require(ObjectType::Endpoint, Rights::NONE), Ok(EP));
        assert_eq!(
            cap.require(ObjectType::Endpoint, Rights::READ),
            Err(CapError::InsufficientRights)
        );
        assert_eq!(
            cap.require(ObjectType::Endpoint, Rights::READ | Rights::WRITE),
            Err(CapError::InsufficientRights),
            "every needed right must be held"
        );
        assert_eq!(
            cap.require(ObjectType::Task, Rights::READ),
            Err(CapError::WrongType),
            "a type mismatch is reported even when rights also fail"
        );
        assert_eq!(
            cap.require(ObjectType::Null, Rights::NONE),
            Err(CapError::WrongType)
        );
    }
}
