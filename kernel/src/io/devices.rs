//! Which hardware there is (Phase 3.1.2, ADR-0017, ADR-0018).
//!
//! [`discover`] fills the device table once, at boot, from what the firmware
//! says and from what the kernel uses itself. After that the table never
//! changes, and [`open`] is the only way to a capability to hardware.

use ferrous_acpi::{find_table, has_keyboard_controller, AcpiError, Memory, FADT};
use ferrous_boot_info::{KernelBootInfo, MemoryMap};
use ferrous_cap::{
    DeviceError, DeviceKind, DeviceRange, DeviceTable, PortRange, Resource, DEVICE_PAGE_SIZE,
};

use crate::arch::x86_64::cpu::disable_interrupts;
use crate::arch::x86_64::port;
use crate::cap::{CapError, CapHandle, CapabilitySpace};
use crate::memory::address_space::{active_pml4_phys, translate_in};
use crate::memory::paging::VirtualAddress;
use crate::sync::IrqSpinLock;

static DEVICES: IrqSpinLock<DeviceTable> = IrqSpinLock::new(DeviceTable::new());

/// Why a device could not be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// There is none of this kind.
    NotFound,
    /// That is not a [`DeviceKind`].
    UnknownKind,
    /// The capability does not allow it, or the new one has no room.
    Capability(CapError),
}

/// The devices of this machine.
pub fn devices() -> DeviceTable {
    *DEVICES.lock()
}

/// Use `table` from now on, for self-tests. Returns the one before.
pub(super) fn replace(table: DeviceTable) -> DeviceTable {
    core::mem::replace(&mut *DEVICES.lock(), table)
}

/// Put into `space` a capability to what the [`DeviceKind`] with number `kind`
/// stands for.
/// `authority` must name [`ObjectRef::Devices`](crate::cap::ObjectRef::Devices)
/// there. The new one is its child, so revoking the authority takes back every
/// device that was opened with it.
///
/// # Errors
///
/// [`OpenError`]. The authority is checked before anything else, so that nobody
/// without it learns which devices there are.
pub fn open(
    space: &CapabilitySpace,
    authority: CapHandle,
    kind: u64,
) -> Result<CapHandle, OpenError> {
    space
        .check_devices_authority(authority)
        .map_err(OpenError::Capability)?;
    let kind = DeviceKind::from_u64(kind).ok_or(OpenError::UnknownKind)?;
    let resource = devices().find(kind).ok_or(OpenError::NotFound)?;
    space
        .open_device(authority, resource.object())
        .map_err(OpenError::Capability)
}

/// Fill the device table.
///
/// # Safety
///
/// - `boot_info` and `map` must describe this machine's memory.
/// - What [`FirmwareMemory::new`] asks for.
/// - Call once, before any program runs.
pub unsafe fn discover(boot_info: &KernelBootInfo, map: &MemoryMap) {
    let mut table = DeviceTable::new();
    let mut add = |kind, resource: Option<Resource>| {
        let is_memory = |start, end| map.has_any_memory(start, end);
        let result = resource
            .ok_or(None)
            .and_then(|r| table.add(kind, r, is_memory).map(|()| r).map_err(Some));
        report(kind, result);
    };

    let not_found = |kind: DeviceKind| log::info!("device: {kind:?} not found");

    if serial_port_answers() {
        add(DeviceKind::SerialPort, ports(COM1, 8));
        add(DeviceKind::SerialInterrupt, line(COM1_LINE));
    } else {
        not_found(DeviceKind::SerialPort);
        not_found(DeviceKind::SerialInterrupt);
    }
    // SAFETY: the caller's promises.
    match unsafe { keyboard_controller(boot_info.acpi_rsdp, map) } {
        Ok(true) => {
            add(DeviceKind::KeyboardData, ports(0x60, 1));
            add(DeviceKind::KeyboardCommand, ports(0x64, 1));
            add(DeviceKind::KeyboardInterrupt, line(KEYBOARD_LINE));
        }
        Ok(false) => {
            not_found(DeviceKind::KeyboardData);
            not_found(DeviceKind::KeyboardCommand);
            not_found(DeviceKind::KeyboardInterrupt);
        }
        Err(error) => log::warn!(
            "device: KeyboardData, KeyboardCommand and KeyboardInterrupt unknown, because ACPI does not tell: {error:?}"
        ),
    }
    if boot_info.has_framebuffer {
        let screen = &boot_info.framebuffer;
        let pages = u32::try_from(screen.size.div_ceil(DEVICE_PAGE_SIZE)).ok();
        let memory = pages.and_then(|pages| DeviceRange::new(screen.base, pages));
        add(DeviceKind::Framebuffer, memory.map(Resource::Memory));
    } else {
        not_found(DeviceKind::Framebuffer);
    }

    *DEVICES.lock() = table;
}

fn report(kind: DeviceKind, result: Result<Resource, Option<DeviceError>>) {
    match result {
        Ok(Resource::Ports(ports)) => log::info!(
            "device: {kind:?} ports={:#x}..={:#x}",
            ports.first(),
            ports.last()
        ),
        Ok(Resource::Memory(memory)) => log::info!(
            "device: {kind:?} memory={:#x} pages={}",
            memory.base(),
            memory.pages()
        ),
        Ok(Resource::Interrupt(line)) => log::info!("device: {kind:?} line={line}"),
        Err(Some(error)) => log::warn!("device: {kind:?} refused: {error:?}"),
        Err(None) => log::warn!("device: {kind:?} refused: no whole pages or ports"),
    }
}

fn ports(first: u16, count: u32) -> Option<Resource> {
    PortRange::new(first, count).map(Resource::Ports)
}

fn line(line: u8) -> Option<Resource> {
    Some(Resource::Interrupt(line))
}

/// The lines on which every PC has the first serial port and the keyboard. ACPI
/// could say otherwise, but only in a language that needs an interpreter.
const COM1_LINE: u8 = 4;
const KEYBOARD_LINE: u8 = 1;

/// First port of the first serial port, which the kernel writes its log to.
const COM1: u16 = 0x3F8;

/// `true` if there is a serial port at [`COM1`]: if its scratch register keeps
/// what is written to it. Where nothing is, reading gives 0xFF.
fn serial_port_answers() -> bool {
    const SCRATCH: u16 = COM1 + 7;
    let _interrupts_off = disable_interrupts();
    [0x5A, 0xA5].into_iter().all(|value| {
        // SAFETY: ring 0. The scratch register has no effect, and nobody else
        // uses it while the kernel boots.
        unsafe {
            port::outb(SCRATCH, value);
            port::inb(SCRATCH) == value
        }
    })
}

/// Whether ACPI says that there is a keyboard controller.
///
/// # Safety
///
/// As [`FirmwareMemory::new`].
unsafe fn keyboard_controller(rsdp: u64, map: &MemoryMap) -> Result<bool, AcpiError> {
    // SAFETY: the caller's promise.
    let memory = unsafe { FirmwareMemory::new(map) };
    let fadt = find_table(&memory, rsdp, FADT)?;
    has_keyboard_controller(fadt).ok_or(AcpiError::NotFound)
}

/// Memory with the firmware's tables in it: what the memory map calls memory and
/// the page tables map. They leave out the guard page of the kernel's stack.
pub(super) struct FirmwareMemory<'a>(&'a MemoryMap);

impl<'a> FirmwareMemory<'a> {
    /// # Safety
    ///
    /// The active page tables must map every address of RAM that they map to
    /// itself, and themselves. `map` must describe this machine's memory.
    pub(super) unsafe fn new(map: &'a MemoryMap) -> Self {
        Self(map)
    }
}

impl Memory for FirmwareMemory<'_> {
    fn bytes(&self, address: u64, len: usize) -> Option<&[u8]> {
        let end = address.checked_add(len as u64)?;
        if address == 0 || !self.0.is_all_memory(address, end) {
            return None;
        }
        let first_page = address - address % DEVICE_PAGE_SIZE;
        let mut pages = (first_page..end).step_by(DEVICE_PAGE_SIZE as usize);
        if !pages.all(is_identity_mapped) {
            return None;
        }
        // SAFETY: memory, not a device, and mapped, as was just checked. The
        // firmware has written its tables before the kernel was started, and
        // the kernel does not allocate the memory they are in.
        Some(unsafe { core::slice::from_raw_parts(address as *const u8, len) })
    }
}

/// `true` if the active page tables map `address` to itself.
fn is_identity_mapped(address: u64) -> bool {
    let Some(at) = VirtualAddress::try_new(address) else {
        return false;
    };
    // SAFETY: the active page tables can be read where they are, which whoever
    // made a `FirmwareMemory` has promised.
    unsafe { translate_in(active_pml4_phys(), at) == Some(address) }
}
