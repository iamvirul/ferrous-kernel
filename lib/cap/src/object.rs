//! What a capability names: [`ObjectId`], [`ObjectRef`], [`ObjectType`]
//! (ADR-0005 §1).

use crate::{DeviceRange, PortRange, Rights};

/// One incarnation of a kernel object in its kind's object table.
///
/// `index` is the slot in that table; `generation` is the slot's generation
/// when the capability was minted. The object table increments a slot's
/// generation when it destroys the object, so a capability to a destroyed
/// object no longer matches and resolves to [`CapError::ObjectGone`].
///
/// An `ObjectId` never leaves the kernel.
///
/// [`CapError::ObjectGone`]: crate::CapError::ObjectGone
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectId {
    index: u32,
    generation: u32,
}

impl ObjectId {
    /// Name slot `index` of an object table at `generation`.
    pub const fn new(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    /// The object-table slot.
    pub const fn index(self) -> u32 {
        self.index
    }

    /// The slot generation this id was minted at.
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

/// What a capability points at. The variant is the type tag, so an id can
/// never be used as an id of another kind.
///
/// Deliberately exhaustive: adding a kind forces every `match`, including
/// authorization checks, to be revisited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectRef {
    /// A process.
    Process(ObjectId),
    /// A task (thread).
    Task(ObjectId),
    /// An IPC endpoint.
    Endpoint(ObjectId),
    /// A memory region.
    MemoryRegion(ObjectId),
    /// Consecutive I/O ports. A hardware resource: no object table, never
    /// destroyed.
    IoPortRange(PortRange),
    /// An interrupt line. A hardware resource: no object table.
    Irq {
        /// The IRQ line.
        line: u8,
    },
    /// Authority to allocate physical frames and create address spaces.
    /// Like the next two, a singleton authority (ADR-0012 §1): it always
    /// exists, so access ends by revocation, never by destroying an object.
    FrameAllocator,
    /// Authority to create IPC endpoints.
    EndpointFactory,
    /// Authority to write to the kernel log (`sys_log`).
    DebugLog,
    /// Consecutive pages of device memory (MMIO). Like I/O ports, a hardware
    /// resource (ADR-0016 §1).
    DeviceMemory(DeviceRange),
    /// Authority to open the devices in the device table (ADR-0017 §3). A
    /// singleton like `FrameAllocator`.
    Devices,
}

impl ObjectRef {
    /// The fieldless type of this reference.
    pub const fn object_type(&self) -> ObjectType {
        match self {
            ObjectRef::Process(_) => ObjectType::Process,
            ObjectRef::Task(_) => ObjectType::Task,
            ObjectRef::Endpoint(_) => ObjectType::Endpoint,
            ObjectRef::MemoryRegion(_) => ObjectType::MemoryRegion,
            ObjectRef::IoPortRange(_) => ObjectType::IoPortRange,
            ObjectRef::Irq { .. } => ObjectType::Irq,
            ObjectRef::FrameAllocator => ObjectType::FrameAllocator,
            ObjectRef::EndpointFactory => ObjectType::EndpointFactory,
            ObjectRef::DebugLog => ObjectType::DebugLog,
            ObjectRef::DeviceMemory(_) => ObjectType::DeviceMemory,
            ObjectRef::Devices => ObjectType::Devices,
        }
    }

    /// `true` for I/O ports and device memory: what can be attached.
    pub const fn is_hardware(&self) -> bool {
        matches!(
            self,
            ObjectRef::IoPortRange(_) | ObjectRef::DeviceMemory(_) | ObjectRef::Irq { .. }
        )
    }
}

/// Fieldless mirror of [`ObjectRef`], used for type checks and (from 2.3.3)
/// `cap_info`. `Null` describes the null handle; no [`Capability`] has it.
///
/// [`Capability`]: crate::Capability
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ObjectType {
    /// The null handle / slot 0.
    Null = 0,
    /// [`ObjectRef::Process`].
    Process = 1,
    /// [`ObjectRef::Task`].
    Task = 2,
    /// [`ObjectRef::Endpoint`].
    Endpoint = 3,
    /// [`ObjectRef::MemoryRegion`].
    MemoryRegion = 4,
    /// [`ObjectRef::IoPortRange`].
    IoPortRange = 5,
    /// [`ObjectRef::Irq`].
    Irq = 6,
    /// [`ObjectRef::FrameAllocator`].
    FrameAllocator = 7,
    /// [`ObjectRef::EndpointFactory`].
    EndpointFactory = 8,
    /// [`ObjectRef::DebugLog`].
    DebugLog = 9,
    /// [`ObjectRef::DeviceMemory`].
    DeviceMemory = 10,
    /// [`ObjectRef::Devices`].
    Devices = 11,
}

impl ObjectType {
    /// The rights that mean something for this type (ADR-0005 §2 table,
    /// ADR-0012 §1).
    /// A capability never carries bits outside this mask.
    pub const fn valid_rights(self) -> Rights {
        match self {
            ObjectType::Null => Rights::NONE,
            ObjectType::Process | ObjectType::Task | ObjectType::Irq => {
                Rights::READ.union(Rights::GRANT).union(Rights::CONTROL)
            }
            // `CONTROL` closes the endpoint (ADR-0006 §6).
            ObjectType::Endpoint => Rights::READ
                .union(Rights::WRITE)
                .union(Rights::GRANT)
                .union(Rights::CONTROL),
            ObjectType::IoPortRange | ObjectType::DeviceMemory => {
                Rights::READ.union(Rights::WRITE).union(Rights::GRANT)
            }
            ObjectType::MemoryRegion => Rights::READ
                .union(Rights::WRITE)
                .union(Rights::EXECUTE)
                .union(Rights::GRANT),
            // `WRITE` is "use the authority": allocate, create, log, or open.
            ObjectType::FrameAllocator
            | ObjectType::EndpointFactory
            | ObjectType::DebugLog
            | ObjectType::Devices => Rights::WRITE.union(Rights::GRANT),
        }
    }

    /// The stable ABI discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

#[cfg(test)]
mod tests {
    use super::{ObjectId, ObjectRef, ObjectType};
    use crate::{DeviceRange, PortRange, Rights};

    const ID: ObjectId = ObjectId::new(7, 3);

    #[test]
    fn object_id_round_trips() {
        assert_eq!(ID.index(), 7);
        assert_eq!(ID.generation(), 3);
        assert_ne!(ID, ObjectId::new(7, 4), "generation is part of identity");
    }

    #[test]
    fn variant_determines_type() {
        assert_eq!(ObjectRef::Process(ID).object_type(), ObjectType::Process);
        assert_eq!(ObjectRef::Task(ID).object_type(), ObjectType::Task);
        assert_eq!(ObjectRef::Endpoint(ID).object_type(), ObjectType::Endpoint);
        assert_eq!(
            ObjectRef::MemoryRegion(ID).object_type(),
            ObjectType::MemoryRegion
        );
        assert_eq!(
            ObjectRef::IoPortRange(PortRange::ALL).object_type(),
            ObjectType::IoPortRange
        );
        let device = DeviceRange::new(0xFED0_0000, 1).unwrap();
        assert_eq!(
            ObjectRef::DeviceMemory(device).object_type(),
            ObjectType::DeviceMemory
        );
        assert_eq!(ObjectRef::Irq { line: 4 }.object_type(), ObjectType::Irq);
        assert_eq!(
            ObjectRef::FrameAllocator.object_type(),
            ObjectType::FrameAllocator
        );
        assert_eq!(
            ObjectRef::EndpointFactory.object_type(),
            ObjectType::EndpointFactory
        );
        assert_eq!(ObjectRef::DebugLog.object_type(), ObjectType::DebugLog);
        assert_ne!(ObjectRef::Task(ID), ObjectRef::Endpoint(ID));
    }

    #[test]
    fn valid_rights_match_the_adr_table() {
        use Rights as R;
        assert_eq!(ObjectType::Null.valid_rights(), R::NONE);
        assert_eq!(
            ObjectType::Endpoint.valid_rights(),
            R::READ | R::WRITE | R::GRANT | R::CONTROL
        );
        assert_eq!(
            ObjectType::MemoryRegion.valid_rights(),
            R::READ | R::WRITE | R::EXECUTE | R::GRANT
        );
        for t in [ObjectType::Process, ObjectType::Task, ObjectType::Irq] {
            assert_eq!(t.valid_rights(), R::READ | R::GRANT | R::CONTROL, "{t:?}");
        }
        assert_eq!(
            ObjectType::IoPortRange.valid_rights(),
            R::READ | R::WRITE | R::GRANT
        );
        for t in [
            ObjectType::FrameAllocator,
            ObjectType::EndpointFactory,
            ObjectType::DebugLog,
        ] {
            assert_eq!(t.valid_rights(), R::WRITE | R::GRANT, "{t:?}");
        }
    }

    #[test]
    fn grant_is_valid_for_every_real_type() {
        for t in [
            ObjectType::Process,
            ObjectType::Task,
            ObjectType::Endpoint,
            ObjectType::MemoryRegion,
            ObjectType::IoPortRange,
            ObjectType::Irq,
            ObjectType::FrameAllocator,
            ObjectType::EndpointFactory,
            ObjectType::DebugLog,
        ] {
            assert!(t.valid_rights().contains(Rights::GRANT), "{t:?}");
        }
    }

    #[test]
    fn abi_discriminants_are_stable() {
        assert_eq!(ObjectType::Null.as_u8(), 0);
        assert_eq!(ObjectType::Process.as_u8(), 1);
        assert_eq!(ObjectType::Irq.as_u8(), 6);
        assert_eq!(ObjectType::FrameAllocator.as_u8(), 7);
        assert_eq!(ObjectType::EndpointFactory.as_u8(), 8);
        assert_eq!(ObjectType::DebugLog.as_u8(), 9);
    }
}
