//! [`DeviceTable`]: the hardware that programs can be given (ADR-0017).
//!
//! The kernel fills the table once, at boot, and every capability to hardware
//! comes from it. So the rules for what may be in it are the rules for what a
//! program can ever reach.

use crate::{DeviceRange, ObjectRef, PortRange, DEVICE_PAGE_SIZE};

/// What a device is. The numbers are ABI (`sys_device_open`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u64)]
pub enum DeviceKind {
    /// The first serial port, COM1: 8 ports.
    SerialPort = 1,
    /// The keyboard controller's data port.
    KeyboardData = 2,
    /// The keyboard controller's status and command port.
    KeyboardCommand = 3,
    /// The pixels on the screen: device memory.
    Framebuffer = 4,
}

impl DeviceKind {
    /// Every kind.
    pub const ALL: [DeviceKind; 4] = [
        DeviceKind::SerialPort,
        DeviceKind::KeyboardData,
        DeviceKind::KeyboardCommand,
        DeviceKind::Framebuffer,
    ];

    /// The kind with this number.
    pub fn from_u64(raw: u64) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| *kind as u64 == raw)
    }
}

/// The registers of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Registers {
    /// I/O ports.
    Ports(PortRange),
    /// Device memory.
    Memory(DeviceRange),
}

impl Registers {
    /// What a capability to them names.
    pub const fn object(self) -> ObjectRef {
        match self {
            Registers::Ports(ports) => ObjectRef::IoPortRange(ports),
            Registers::Memory(memory) => ObjectRef::DeviceMemory(memory),
        }
    }
}

/// Why a device cannot be in the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceError {
    /// There is one of its kind already.
    KnownKind,
    /// It shares registers with this one.
    Overlaps(DeviceKind),
    /// With these registers, a program could take the machine from the kernel.
    KernelsOwn,
    /// It is not a device but memory.
    IsMemory,
}

/// Ports that control the machine as a whole, as (first, last).
const KERNEL_PORTS: [(u16, u16); 11] = [
    (0x00, 0x1F),   // DMA controller: reads and writes any memory
    (0x20, 0x21),   // interrupt controller
    (0x40, 0x43),   // timer
    (0x61, 0x61),   // NMI sources
    (0x70, 0x71),   // clock, and the switch for NMIs
    (0x80, 0x9F),   // DMA pages; 0x92 resets the machine
    (0xA0, 0xA1),   // second interrupt controller
    (0xB2, 0xB3),   // enters system management mode
    (0xC0, 0xDF),   // second DMA controller
    (0x4D0, 0x4D1), // how interrupts are triggered
    (0xCF8, 0xCFF), // PCI configuration; 0xCF9 resets the machine
];

/// Physical addresses at which the interrupt controllers are, as (start, end):
/// the I/O APICs, and the local APICs, where a write is an interrupt.
const INTERRUPT_CONTROLLERS: [(u64, u64); 2] =
    [(0xFEC0_0000, 0xFED0_0000), (0xFEE0_0000, 0xFEF0_0000)];

/// The devices of this machine, at most one of each kind.
#[derive(Debug, Clone, Copy)]
pub struct DeviceTable {
    registers: [Option<Registers>; DeviceKind::ALL.len()],
}

impl DeviceTable {
    /// No devices.
    pub const fn new() -> Self {
        Self {
            registers: [None; DeviceKind::ALL.len()],
        }
    }

    /// Add a device. `is_memory` tells whether any of the bytes from one
    /// physical address up to another are memory.
    ///
    /// # Errors
    ///
    /// [`DeviceError`]; the table is unchanged.
    pub fn add(
        &mut self,
        kind: DeviceKind,
        registers: Registers,
        is_memory: impl FnOnce(u64, u64) -> bool,
    ) -> Result<(), DeviceError> {
        if self.find(kind).is_some() {
            return Err(DeviceError::KnownKind);
        }
        for (other, known) in self.iter() {
            if overlap(registers, known) {
                return Err(DeviceError::Overlaps(other));
            }
        }
        match registers {
            Registers::Ports(ports) => {
                let (first, last) = (ports.first(), ports.last());
                if KERNEL_PORTS.iter().any(|k| first <= k.1 && k.0 <= last) {
                    return Err(DeviceError::KernelsOwn);
                }
            }
            Registers::Memory(memory) => {
                let (start, end) = bounds(memory);
                let mut controllers = INTERRUPT_CONTROLLERS.iter();
                if controllers.any(|k| start < k.1 && k.0 < end) {
                    return Err(DeviceError::KernelsOwn);
                }
                if is_memory(start, end) {
                    return Err(DeviceError::IsMemory);
                }
            }
        }
        self.registers[kind as usize - 1] = Some(registers);
        Ok(())
    }

    /// The registers of the device of this kind, if there is one.
    pub const fn find(&self, kind: DeviceKind) -> Option<Registers> {
        self.registers[kind as usize - 1]
    }

    /// Every device.
    pub fn iter(&self) -> impl Iterator<Item = (DeviceKind, Registers)> + '_ {
        DeviceKind::ALL
            .into_iter()
            .filter_map(|kind| Some((kind, self.find(kind)?)))
    }
}

impl Default for DeviceTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Start and end address. The type keeps the end from overflowing.
const fn bounds(memory: DeviceRange) -> (u64, u64) {
    let start = memory.base();
    (start, start + memory.pages() as u64 * DEVICE_PAGE_SIZE)
}

fn overlap(a: Registers, b: Registers) -> bool {
    match (a, b) {
        (Registers::Ports(a), Registers::Ports(b)) => {
            a.first() <= b.last() && b.first() <= a.last()
        }
        (Registers::Memory(a), Registers::Memory(b)) => {
            let (a, b) = (bounds(a), bounds(b));
            a.0 < b.1 && b.0 < a.1
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn ports(first: u16, count: u32) -> Registers {
        Registers::Ports(PortRange::new(first, count).unwrap())
    }

    fn memory(base: u64, pages: u32) -> Registers {
        Registers::Memory(DeviceRange::new(base, pages).unwrap())
    }

    const COM1: (u16, u32) = (0x3F8, 8);
    fn no_memory(_: u64, _: u64) -> bool {
        false
    }

    #[test]
    fn kinds_have_fixed_numbers() {
        let numbers: Vec<u64> = DeviceKind::ALL.iter().map(|k| *k as u64).collect();
        assert_eq!(numbers, [1, 2, 3, 4], "they are ABI");
        for kind in DeviceKind::ALL {
            assert_eq!(DeviceKind::from_u64(kind as u64), Some(kind));
        }
        for raw in [0, 5, u64::MAX, 1 << 32 | 1] {
            assert_eq!(DeviceKind::from_u64(raw), None);
        }
    }

    #[test]
    fn devices_can_be_found_again() {
        let mut table = DeviceTable::new();
        assert_eq!(table.iter().count(), 0);
        let serial = ports(COM1.0, COM1.1);
        let screen = memory(0x8000_0000, 1000);
        table
            .add(DeviceKind::Framebuffer, screen, no_memory)
            .unwrap();
        table
            .add(DeviceKind::SerialPort, serial, no_memory)
            .unwrap();
        assert_eq!(table.find(DeviceKind::SerialPort), Some(serial));
        assert_eq!(table.find(DeviceKind::Framebuffer), Some(screen));
        assert_eq!(table.find(DeviceKind::KeyboardData), None);
        assert_eq!(table.iter().count(), 2);
    }

    #[test]
    fn registers_belong_to_one_device() {
        let mut table = DeviceTable::new();
        let serial = DeviceKind::SerialPort;
        table.add(serial, ports(COM1.0, COM1.1), no_memory).unwrap();
        let again = table.add(serial, ports(0x2F8, 8), no_memory);
        assert_eq!(again, Err(DeviceError::KnownKind));
        for (first, count, fits) in [
            (0x3F7, 1, true),
            (0x3F7, 2, false),
            (0x3FF, 1, false),
            (0x400, 1, true),
            (0x3F0, 32, false), // all around it
        ] {
            let mut table = table;
            let added = table.add(DeviceKind::KeyboardData, ports(first, count), no_memory);
            let expected = if fits {
                Ok(())
            } else {
                Err(DeviceError::Overlaps(serial))
            };
            assert_eq!(added, expected, "{first:#x} {count}");
            assert_eq!(table.iter().count(), 1 + usize::from(fits));
        }
    }

    #[test]
    fn memory_ranges_are_compared_by_address() {
        let mut table = DeviceTable::new();
        let screen = DeviceKind::Framebuffer;
        table
            .add(screen, memory(0x8000_2000, 2), no_memory)
            .unwrap();
        for (base, pages, fits) in [
            (0x8000_1000, 1, true),
            (0x8000_1000, 2, false),
            (0x8000_3000, 1, false),
            (0x8000_4000, 1, true),
        ] {
            let mut table = table;
            // Any other kind does.
            let added = table.add(DeviceKind::SerialPort, memory(base, pages), no_memory);
            assert_eq!(added.is_ok(), fits, "{base:#x} {pages}");
        }
    }

    #[test]
    fn what_controls_the_machine_stays_with_the_kernel() {
        for port in [
            0x00, 0x20, 0x21, 0x40, 0x43, 0x61, 0x70, 0x71, 0x80, 0x92, 0xA0, 0xA1, 0xB2, 0xC0,
            0xDF, 0x4D0, 0x4D1, 0xCF8, 0xCF9, 0xCFC, 0xCFF,
        ] {
            let mut table = DeviceTable::new();
            let added = table.add(DeviceKind::SerialPort, ports(port, 1), no_memory);
            assert_eq!(added, Err(DeviceError::KernelsOwn), "{port:#x}");
            assert_eq!(table.iter().count(), 0);
        }
        // A range that only reaches into one, and the ports around one.
        for (first, count, fits) in [(0x1E0, 0x300, false), (0x3E, 2, true), (0x44, 1, true)] {
            let mut table = DeviceTable::new();
            let added = table.add(DeviceKind::SerialPort, ports(first, count), no_memory);
            assert_eq!(added.is_ok(), fits, "{first:#x}");
        }
        for (base, pages, fits) in [
            (0xFEC0_0000, 1, false),
            (0xFEBF_F000, 1, true),
            (0xFEBF_F000, 2, false),
            (0xFED0_0000, 1, true),
            (0xFEE0_0000, 1, false),
            (0xFEEF_F000, 1, false),
            (0xFEF0_0000, 1, true),
            (0xF000_0000, 0x1_0000, false), // all around them
        ] {
            let mut table = DeviceTable::new();
            let added = table.add(DeviceKind::Framebuffer, memory(base, pages), no_memory);
            assert_eq!(added.is_ok(), fits, "{base:#x} {pages}");
        }
    }

    #[test]
    fn memory_is_not_a_device() {
        let mut table = DeviceTable::new();
        let added = table.add(
            DeviceKind::Framebuffer,
            memory(0x8000_0000, 16),
            |start, end| {
                assert_eq!((start, end), (0x8000_0000, 0x8001_0000));
                true
            },
        );
        assert_eq!(added, Err(DeviceError::IsMemory));
        assert_eq!(table.iter().count(), 0);
    }
}
