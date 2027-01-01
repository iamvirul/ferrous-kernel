//! [`Capability`]: the kernel-only capability value (ADR-0005 §3, badges
//! ADR-0015 §1).

use core::num::NonZeroU64;

use crate::{CapError, ObjectRef, ObjectType, Rights};

/// A typed object reference plus rights, and for endpoints a badge. `Copy`,
/// pointer-free, no `Drop`, at most 24 bytes.
///
/// Fields are private and there is no conversion from raw bits, so the only
/// way to obtain one is [`Capability::new`] (minting, on object-creation
/// paths), deriving one with [`child`](Self::child) or
/// [`badged_child`](Self::badged_child), or copying one out of a
/// [`CapabilityTable`]. Derivation metadata lives in the table slot, never in
/// the value.
///
/// There is no null capability: "no capability" is the empty slot 0.
///
/// [`CapabilityTable`]: crate::CapabilityTable
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Capability {
    object: ObjectRef,
    rights: Rights,
    badge: Option<NonZeroU64>,
}

// ADR-0005 §3: a capability is a small value, and `Option<Capability>` (a
// table slot's contents) costs nothing extra thanks to the enum tag's niche.
const _: () = assert!(core::mem::size_of::<Capability>() <= 24);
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
        Ok(Self {
            object,
            rights,
            badge: None,
        })
    }

    /// The capability a holder of this one may derive with `rights`. It
    /// keeps the badge, so whoever it is passed to stays recognisable.
    ///
    /// # Errors
    ///
    /// [`CapError::InsufficientRights`] if `rights ⊄` its own.
    pub const fn child(&self, rights: Rights) -> Result<Self, CapError> {
        if !self.rights.contains(rights) {
            return Err(CapError::InsufficientRights);
        }
        Ok(Self { rights, ..*self })
    }

    /// [`child`](Self::child) with `badge`, which the kernel will put on
    /// every message sent through it.
    ///
    /// Only who may receive from an endpoint may name its senders: a client
    /// that could badge its own capability could pose as another. A badge is
    /// set once.
    ///
    /// # Errors
    ///
    /// - [`CapError::WrongType`] if this is not an endpoint capability.
    /// - [`CapError::InsufficientRights`] without [`Rights::READ`], or if
    ///   `rights ⊄` its own.
    /// - [`CapError::AlreadyBadged`].
    pub const fn badged_child(&self, rights: Rights, badge: NonZeroU64) -> Result<Self, CapError> {
        if let Err(error) = self.require(ObjectType::Endpoint, Rights::READ) {
            return Err(error);
        }
        if self.badge.is_some() {
            return Err(CapError::AlreadyBadged);
        }
        match self.child(rights) {
            Ok(child) => Ok(Self {
                badge: Some(badge),
                ..child
            }),
            Err(error) => Err(error),
        }
    }

    /// [`child`](Self::child) for only `count` of its ports or pages, leaving
    /// out the first `skip` (ADR-0016 §2).
    ///
    /// # Errors
    ///
    /// - [`CapError::WrongType`] if it names neither ports nor device memory.
    /// - [`CapError::OutOfRange`] if they are none, or not all its own.
    /// - [`CapError::InsufficientRights`] if `rights ⊄` its own.
    pub const fn partial_child(
        &self,
        rights: Rights,
        skip: u64,
        count: u64,
    ) -> Result<Self, CapError> {
        let part = match self.object {
            ObjectRef::IoPortRange(ports) => match ports.part(skip, count) {
                Some(part) => ObjectRef::IoPortRange(part),
                None => return Err(CapError::OutOfRange),
            },
            ObjectRef::DeviceMemory(pages) => match pages.part(skip, count) {
                Some(part) => ObjectRef::DeviceMemory(part),
                None => return Err(CapError::OutOfRange),
            },
            _ => return Err(CapError::WrongType),
        };
        match self.child(rights) {
            Ok(child) => Ok(Self {
                object: part,
                ..child
            }),
            Err(error) => Err(error),
        }
    }

    /// The capability to `device` that a holder of this one, the authority to
    /// open devices, gets (ADR-0017 §3).
    ///
    /// It can be used for everything, and passed on if this one can be.
    ///
    /// # Errors
    ///
    /// - [`CapError::WrongType`] if this is not [`ObjectRef::Devices`], or
    ///   `device` is not hardware.
    /// - [`CapError::InsufficientRights`] without [`Rights::WRITE`].
    pub const fn opened_device(&self, device: ObjectRef) -> Result<Self, CapError> {
        if let Err(error) = self.require(ObjectType::Devices, Rights::WRITE) {
            return Err(error);
        }
        if !device.is_hardware() {
            return Err(CapError::WrongType);
        }
        let to_use = match device {
            ObjectRef::Irq { .. } => Rights::READ.union(Rights::CONTROL),
            _ => Rights::READ.union(Rights::WRITE),
        };
        let rights = if self.rights.contains(Rights::GRANT) {
            to_use.union(Rights::GRANT)
        } else {
            to_use
        };
        Self::new(device, rights)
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

    /// The badge, or 0 if it has none.
    pub const fn badge(&self) -> u64 {
        match self.badge {
            Some(badge) => badge.get(),
            None => 0,
        }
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
    use core::num::NonZeroU64;

    use super::Capability;
    use crate::{CapError, DeviceRange, ObjectId, ObjectRef, ObjectType, PortRange, Rights};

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

    const IO: Rights = Rights::READ.union(Rights::WRITE);

    #[test]
    fn a_partial_child_has_fewer_ports_or_pages_and_no_more_rights() {
        let ports = |first, count| ObjectRef::IoPortRange(PortRange::new(first, count).unwrap());
        let pages = |base, count| ObjectRef::DeviceMemory(DeviceRange::new(base, count).unwrap());
        for (whole, part) in [
            (ports(0x3F8, 8), ports(0x3FA, 3)),
            (pages(0xFE00_0000, 8), pages(0xFE00_2000, 3)),
        ] {
            let cap = Capability::new(whole, IO).unwrap();
            let child = cap.partial_child(Rights::READ, 2, 3).unwrap();
            assert_eq!((child.object(), child.rights()), (part, Rights::READ));
            assert_eq!(cap.partial_child(IO, 0, 8), Ok(cap), "all of it");

            let refused = |skip, count| cap.partial_child(IO, skip, count);
            assert_eq!(refused(2, 7), Err(CapError::OutOfRange));
            assert_eq!(refused(0, 0), Err(CapError::OutOfRange));
            let more = child.partial_child(IO, 0, 1);
            assert_eq!(more, Err(CapError::InsufficientRights));
            let wider = child.partial_child(Rights::READ, 0, 4);
            assert_eq!(wider, Err(CapError::OutOfRange), "not from a parent's");
        }
    }

    #[test]
    fn only_hardware_has_parts() {
        let objects = [
            EP,
            ObjectRef::DebugLog,
            ObjectRef::FrameAllocator,
            ObjectRef::Irq { line: 4 },
            ObjectRef::MemoryRegion(ObjectId::new(1, 1)),
        ];
        for object in objects {
            let cap = Capability::new(object, Rights::NONE).unwrap();
            let part = cap.partial_child(Rights::NONE, 0, 1);
            assert_eq!(part, Err(CapError::WrongType), "{object:?}");
        }
    }

    #[test]
    fn opening_a_device_needs_the_authority_and_passes_grant_on() {
        let port = ObjectRef::IoPortRange(PortRange::new(0x60, 1).unwrap());
        let open = |object, rights| Capability::new(object, rights).unwrap().opened_device(port);
        let devices = ObjectRef::Devices;

        let opened = open(devices, Rights::WRITE | Rights::GRANT).unwrap();
        assert_eq!(
            (opened.object(), opened.rights()),
            (port, IO | Rights::GRANT)
        );
        let opened = open(devices, Rights::WRITE).unwrap();
        assert_eq!((opened.object(), opened.rights()), (port, IO));
        let refused = open(devices, Rights::GRANT);
        assert_eq!(refused, Err(CapError::InsufficientRights));
        let refused = open(ObjectRef::FrameAllocator, Rights::WRITE);
        assert_eq!(refused, Err(CapError::WrongType));

        let all = Capability::new(devices, Rights::WRITE).unwrap();
        let line = ObjectRef::Irq { line: 4 };
        let opened = all.opened_device(line).unwrap();
        let wait_and_acknowledge = Rights::READ | Rights::CONTROL;
        assert_eq!(
            (opened.object(), opened.rights()),
            (line, wait_and_acknowledge)
        );
        for object in [EP, ObjectRef::DebugLog, devices] {
            assert_eq!(all.opened_device(object), Err(CapError::WrongType));
        }
    }

    const SEVEN: NonZeroU64 = NonZeroU64::new(7).unwrap();
    const SEND: Rights = Rights::WRITE;

    #[test]
    fn a_child_never_has_more_rights() {
        let cap = Capability::new(EP, Rights::READ | SEND).unwrap();
        for rights in [Rights::NONE, SEND, Rights::READ | SEND] {
            let child = cap.child(rights).unwrap();
            assert_eq!((child.object(), child.rights()), (EP, rights));
            assert_eq!(child.badge(), 0);
        }
        for rights in [Rights::GRANT, SEND | Rights::GRANT, Rights::ALL] {
            assert_eq!(cap.child(rights), Err(CapError::InsufficientRights));
        }
    }

    #[test]
    fn every_copy_keeps_the_badge() {
        let cap = Capability::new(EP, Rights::READ | SEND | Rights::GRANT).unwrap();
        let client = cap.badged_child(SEND | Rights::GRANT, SEVEN).unwrap();
        assert_eq!((client.badge(), client.object()), (7, EP));
        assert_eq!(client.rights(), SEND | Rights::GRANT);
        let friend = client.child(SEND).unwrap();
        assert_eq!((friend.badge(), friend.rights()), (7, SEND));
        assert_eq!(cap.badge(), 0, "the source is unchanged");
    }

    #[test]
    fn a_badge_is_set_once() {
        let cap = Capability::new(EP, Rights::READ | SEND).unwrap();
        let badged = cap.badged_child(Rights::READ | SEND, SEVEN).unwrap();
        for badge in [SEVEN, NonZeroU64::MAX] {
            let again = badged.badged_child(SEND, badge);
            assert_eq!(again, Err(CapError::AlreadyBadged));
        }
    }

    #[test]
    fn only_a_receiver_can_set_a_badge() {
        let sender = Capability::new(EP, SEND | Rights::GRANT | Rights::CONTROL).unwrap();
        let refused = Err(CapError::InsufficientRights);
        assert_eq!(sender.badged_child(SEND, SEVEN), refused);
        let receiver = Capability::new(EP, Rights::READ).unwrap();
        assert_eq!(receiver.badged_child(SEND, SEVEN), refused, "escalation");
        assert_eq!(
            receiver.badged_child(Rights::READ, SEVEN).unwrap().badge(),
            7
        );
        let process = ObjectRef::Process(ObjectId::new(1, 1));
        let process = Capability::new(process, Rights::READ).unwrap();
        assert_eq!(
            process.badged_child(Rights::READ, SEVEN),
            Err(CapError::WrongType)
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
