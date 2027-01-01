//! Boot self-test for the device table and init's authority to open devices
//! (Phase 3.1.2, issue #108, ADR-0017). Needs what the hardware access
//! self-test (step 33) needs, and that the table has been filled.
//!
//! Checks:
//! - 34.1 the table has the serial port that the kernel itself uses, and no
//!   memory. Memory cannot be added.
//! - 34.2 nobody gets hardware without the authority to open devices, or finds
//!   out which there is.
//! - 34.3 init opens a device and passes a part of it on to a driver, which uses
//!   it until init takes it back. Taking back the authority takes back what was
//!   opened with it.
//! - 34.4 a driver writes to the screen's own memory, if there is a screen.
//! - 34.5 page table entries mean what the kernel takes them to mean.

use ferrous_acpi::Memory;
use ferrous_boot_info::MemoryMap;
use ferrous_cap::{
    DeviceError, DeviceKind, DeviceRange, DeviceTable, Registers, DEVICE_PAGE_SIZE,
    MAX_DEVICE_PAGES,
};
use ferrous_syscall::{pack_cap_info, SyscallError, INIT_DEVICES_HANDLE, INIT_FRAMES_HANDLE};

use super::attachment_count;
use super::devices::{devices, replace, FirmwareMemory};
use super::smoke::{
    with_cap, write_port, Driver, GENERAL_PROTECTION, PAGE_FAULT, USE, USE_AND_GRANT,
};
use crate::arch::x86_64::cpu::memory_types_are_set;
use crate::cap::{mint_into, CapError, ObjectRef, ObjectType, Rights};
use crate::ipc::Message;
use crate::memory::address_space::active_pml4_phys;
use crate::syscall::cap::{sys_cap_delegate, sys_cap_derive, sys_cap_info, sys_cap_revoke};
use crate::syscall::io::{sys_cap_derive_part, sys_device_open, sys_io_attach};
use crate::task::program_smoke::{act_as, order, orders, resources, Parent};
use crate::task::registry::INIT_PID;

const SERIAL: u64 = DeviceKind::SerialPort as u64;
/// COM1's scratch register, and its place among COM1's ports.
const SCRATCH: u16 = 0x3FF;
const SCRATCH_IN_COM1: u64 = 7;

/// Run the Phase 3.1.2 self-test. `map` is the memory map that the table was
/// made with.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test(map: &MemoryMap) {
    log::info!("Device table smoke test (Phase 3.1.2)");
    let kernel_root = active_pml4_phys();
    let before = resources();
    let parent = Parent::new();

    only_devices(map);
    authority_is_needed(&parent);
    from_init_to_a_driver(&parent);
    the_screen(&parent);

    assert!(memory_types_are_set());
    log::info!("[OK] 34.5) device memory is uncached and never code, whatever the firmware set");

    parent.leave(kernel_root);
    assert_eq!(resources(), before, "everything came back");
    log::info!("Device table smoke test complete");
}

/// 34.1
fn only_devices(map: &MemoryMap) {
    let table = devices();
    let Some(Registers::Ports(serial)) = table.find(DeviceKind::SerialPort) else {
        panic!("the kernel writes this to a serial port");
    };
    assert_eq!((serial.first(), serial.last()), (0x3F8, 0x3FF));
    for (kind, registers) in table.iter() {
        if let Registers::Memory(memory) = registers {
            let end = memory.base() + u64::from(memory.pages()) * DEVICE_PAGE_SIZE;
            assert!(!map.has_any_memory(memory.base(), end), "{kind:?}");
        }
    }

    // The kernel's own code, data, stack and page tables.
    let on_stack = 0_u64;
    for address in [
        smoke_test as *const () as u64,
        core::ptr::from_ref(&super::ATTACHED) as u64,
        core::ptr::from_ref(&on_stack) as u64,
        active_pml4_phys(),
    ] {
        let page = address - address % DEVICE_PAGE_SIZE;
        let page = Registers::Memory(DeviceRange::new(page, 1).expect("a page"));
        let added = DeviceTable::new().add(DeviceKind::Framebuffer, page, |start, end| {
            map.has_any_memory(start, end)
        });
        assert_eq!(added, Err(DeviceError::IsMemory), "{address:#x}");
    }

    // Nor does looking for the firmware's tables touch anything but memory.
    // SAFETY: the kernel's page tables map RAM to itself, and `map` is this
    // machine's.
    let memory = unsafe { FirmwareMemory::new(map) };
    let here = core::ptr::from_ref(&super::ATTACHED) as u64;
    assert!(memory.bytes(here, 64).is_some());
    // The first is the old screen memory, which the page tables map, because it is
    // in the middle of RAM.
    for address in [0xA_0000, 0, u64::MAX, u64::MAX - 63, 1 << 51, 0xFEC0_0000] {
        assert!(memory.bytes(address, 64).is_none(), "{address:#x}");
    }
    // Below the stack is a page that is memory but not mapped, to catch an
    // overflow. Reading it would end the boot.
    let mut below = core::ptr::from_ref(&on_stack) as u64;
    while memory.bytes(below, 1).is_some() {
        below -= DEVICE_PAGE_SIZE;
    }
    assert!(map.is_all_memory(below, below + 1), "not the guard page");
    let guard = below - below % DEVICE_PAGE_SIZE;
    for edge in [guard, guard + DEVICE_PAGE_SIZE] {
        assert!(memory.bytes(edge - 32, 64).is_none(), "half of it");
    }
    assert!(memory.bytes(guard - 32, 32).is_some(), "right before it");
    assert!(memory.bytes(guard + DEVICE_PAGE_SIZE, 32).is_some());

    if let Some(Registers::Memory(screen)) = table.find(DeviceKind::Framebuffer) {
        assert!(memory.bytes(screen.base(), 64).is_none());
    }

    let count = table.iter().count();
    log::info!("[OK] 34.1) {count} devices known, none of them memory");
}

/// 34.2
fn authority_is_needed(parent: &Parent) {
    let space = parent.party.process.capabilities();
    for (_, registers) in devices().iter() {
        let minted = mint_into(space, registers.object(), USE);
        assert_eq!(minted, Err(CapError::WrongType), "only from the table");
    }

    // In this process, init's handles name nothing, or something else.
    let open = |authority: u64, kind: u64| sys_device_open(authority, kind);
    assert_eq!(
        open(INIT_DEVICES_HANDLE, SERIAL),
        Err(SyscallError::BadHandle)
    );
    let all = Rights::WRITE | Rights::GRANT;
    let frames = mint_into(space, ObjectRef::FrameAllocator, all).expect("mint");
    assert_eq!(open(frames.raw(), SERIAL), Err(SyscallError::Access));

    act_as(INIT_PID);
    let may_not = sys_cap_derive(INIT_DEVICES_HANDLE, Rights::GRANT.bits().into());
    let may_not = may_not.expect("derive");
    assert_eq!(open(may_not, SERIAL), Err(SyscallError::Access));
    assert_eq!(open(INIT_FRAMES_HANDLE, SERIAL), Err(SyscallError::Access));
    for kind in [0, 5, u64::MAX] {
        let opened = open(INIT_DEVICES_HANDLE, kind);
        assert_eq!(opened, Err(SyscallError::Invalid), "{kind}");
        for not_it in [may_not, INIT_FRAMES_HANDLE] {
            assert_eq!(open(not_it, kind), Err(SyscallError::Access), "{kind}");
        }
    }

    // On a machine without any devices, only init can tell.
    let known = replace(DeviceTable::new());
    for kind in DeviceKind::ALL {
        let opened = open(INIT_DEVICES_HANDLE, kind as u64);
        assert_eq!(opened, Err(SyscallError::NoDevice));
        assert_eq!(open(may_not, kind as u64), Err(SyscallError::Access));
    }
    replace(known);

    sys_cap_revoke(may_not).expect("revoke");
    act_as(parent.party.process.id);
    space.remove(frames).expect("remove");
    log::info!("[OK] 34.2) no hardware without the authority to open devices, nor word of it");
}

/// 34.3
fn from_init_to_a_driver(parent: &Parent) {
    let its = parent.party.process.id;
    let use_and_grant = u64::from(USE_AND_GRANT.bits());

    act_as(INIT_PID);
    let serial = sys_device_open(INIT_DEVICES_HANDLE, SERIAL).expect("open");
    let ports = ObjectType::IoPortRange.as_u8();
    let expected = pack_cap_info(ports, USE_AND_GRANT.bits());
    assert_eq!(sys_cap_info(serial), Ok(expected));
    let scratch = sys_cap_derive_part(serial, use_and_grant, SCRATCH_IN_COM1, 1);
    let part = scratch.expect("the last of its ports");
    let scratch = sys_cap_delegate(part, its.as_u64(), use_and_grant).expect("delegate");

    act_as(its);
    let read = order(orders::READ_PORT, SCRATCH.into());
    let driver = Driver::start(parent);
    let attached = driver.ask(&with_cap(orders::ATTACH, scratch, USE));
    assert_eq!(attached, Ok(SCRATCH.into()));
    assert_eq!(driver.ask(&write_port(SCRATCH, 0x5A)), Ok(0));
    assert_eq!(driver.ask(&read), Ok(0x5A));

    act_as(INIT_PID);
    assert_eq!(
        sys_cap_revoke(serial),
        Ok(4),
        "with all three copies of a part"
    );
    assert_eq!(attachment_count(), 0);
    assert_eq!(sys_cap_info(part), Err(SyscallError::BadHandle));
    act_as(its);
    assert_eq!(driver.last(&read), GENERAL_PROTECTION);
    assert_eq!(sys_cap_info(scratch), Err(SyscallError::BadHandle));

    // Somebody else may open devices, but not pass them on.
    act_as(INIT_PID);
    let authority = sys_cap_derive(
        INIT_DEVICES_HANDLE,
        (Rights::WRITE | Rights::GRANT).bits().into(),
    );
    let authority = authority.expect("derive");
    let lent = sys_cap_delegate(authority, its.as_u64(), Rights::WRITE.bits().into());
    let lent = lent.expect("delegate");
    act_as(its);
    let serial = sys_device_open(lent, SERIAL).expect("open");
    assert_eq!(sys_cap_info(serial), Ok(pack_cap_info(ports, USE.bits())));
    let passed_on = sys_cap_delegate(serial, INIT_PID.as_u64(), 0);
    assert_eq!(passed_on, Err(SyscallError::Access));
    assert_eq!(sys_io_attach(serial), Ok(0x3F8));

    act_as(INIT_PID);
    assert_eq!(sys_cap_revoke(authority), Ok(3));
    assert_eq!(attachment_count(), 0, "what was opened with it is gone too");
    act_as(its);
    assert_eq!(sys_cap_info(serial), Err(SyscallError::BadHandle));
    assert_eq!(sys_cap_info(lent), Err(SyscallError::BadHandle));
    log::info!("[OK] 34.3) from init to a driver and back: devices, parts and the authority");
}

/// 34.4
fn the_screen(parent: &Parent) {
    let Some(Registers::Memory(screen)) = devices().find(DeviceKind::Framebuffer) else {
        log::info!("[SKIP] 34.4) no screen");
        return;
    };
    let its = parent.party.process.id;
    let use_and_grant = u64::from(USE_AND_GRANT.bits());

    act_as(INIT_PID);
    let whole = sys_device_open(INIT_DEVICES_HANDLE, DeviceKind::Framebuffer as u64);
    let whole = whole.expect("open");
    if screen.pages() > MAX_DEVICE_PAGES {
        assert_eq!(sys_io_attach(whole), Err(SyscallError::Invalid));
    }
    let last = u64::from(screen.pages()) - 1;
    let part = sys_cap_derive_part(whole, use_and_grant, last, 1).expect("its last page");
    let page = sys_cap_delegate(part, its.as_u64(), use_and_grant).expect("delegate");

    act_as(its);
    let driver = Driver::start(parent);
    let at = driver
        .ask(&with_cap(orders::ATTACH, page, USE))
        .expect("attach");
    let read = order(orders::READ_MEMORY, at);
    let write = |value: u64| Message {
        word_count: 2,
        words: [at, value, 0, 0, 0, 0],
        ..order(orders::WRITE_MEMORY, 0)
    };
    let pixel = driver.ask(&read).expect("read");
    for color in [0x0012_3456, 0x00ED_CBA9] {
        assert_eq!(driver.ask(&write(color)), Ok(0));
        // Not all screens keep the byte that is no color.
        let seen = driver.ask(&read).expect("read") & 0x00FF_FFFF;
        assert_eq!(seen, color, "the pixel");
    }
    driver.ask(&write(pixel)).expect("put it back");

    act_as(INIT_PID);
    assert_eq!(sys_cap_revoke(whole), Ok(4));
    assert_eq!(sys_cap_info(part), Err(SyscallError::BadHandle));
    act_as(its);
    assert_eq!(driver.last(&read), PAGE_FAULT);
    assert_eq!(sys_cap_info(page), Err(SyscallError::BadHandle));
    log::info!("[OK] 34.4) a driver draws on the real screen, until init takes it back");
}
