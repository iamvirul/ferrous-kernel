# ADR-0017: The Device Table, and Who Gets Hardware First

**Status:** Accepted  
**Date:** 2027-01-01  
**Deciders:** iamvirul  
**Tags:** phase-3, drivers, capabilities, security, acpi, syscalls

---

## Context

Since ADR-0016, a capability can open exactly one device's registers to a program, and the CPU enforces
it. But nobody has such a capability: only the kernel can make one, and it does not know for what.
#108 asks for a list of approved hardware, filled from UEFI and ACPI at boot, outside of which nothing
can be reached.

What the kernel can find out at boot:

- **From UEFI:** the memory map, and where the pixels of the screen are.
- **From ACPI's static tables:** a few facts about fixed hardware, such as whether there is a keyboard
  controller.
- **From its own work:** that there is a serial port, which it writes its log to.
- **Not** most devices. They are described in AML, a program inside ACPI that needs an interpreter, or are
  found by asking the PCI bus.

What is unsettled:

- **Who gets the first capabilities.** Init gets its authorities at fixed handles (ADR-0012), but devices
  differ from machine to machine.
- **What must never be given out.** Some ports control the whole machine, and a capability to RAM would be
  a capability to everything.
- **Whether the firmware can be believed.** ACPI tables are data from outside the kernel.
- ADR-0016 left it to #108 to set the page attribute table, on which "uncached" depends.

**Related GitHub Issues:**
- Implements design for: #108 (3.1.2 MMIO/PIO access control enforcement)
- Depends on: ADR-0010, ADR-0012, ADR-0016
- Feeds: #109 (3.1.3), #112 (3.2.1)

---

## Decision

**Decision:**
> At boot, the kernel fills a **device table** from what the firmware says and from what it uses itself. It
> refuses entries that are memory, or that would take the machine from it. Init starts with one more
> capability, the **authority to open devices**. Opening one gives a capability to its registers, as a
> child of that authority. **There is no other way to a capability to hardware.**

### 1. The table

| Kind | Number | Registers | Known from |
|------|--------|-----------|------------|
| `SerialPort` | 1 | ports `0x3F8`–`0x3FF` | its scratch register keeps what is written to it |
| `KeyboardData` | 2 | port `0x60` | ACPI: the FADT's flag for a keyboard controller |
| `KeyboardCommand` | 3 | port `0x64` | the same |
| `Framebuffer` | 4 | device memory | UEFI's graphics output |

- At most one device of each kind. The numbers are ABI.
- [ADR-0018](ADR-0018-interrupts-for-drivers.md) adds the interrupts of the serial port and the keyboard, as
  kinds 5 and 6.
- It is filled once, before any program runs, and never changes.
- The keyboard controller has two kinds, because a capability names consecutive ports, and `0x61` between
  them is the kernel's.
- A device that is absent, refused or unknown is not in the table. For every kind, the log says what was
  found out.

**What is refused,** whoever reports it:

- **Memory:** anything that overlaps a region of the memory map, unless UEFI calls that region device
  memory or "reserved". Graphics memory is sometimes reserved.
- **What controls the machine:** the interrupt controllers, the timer, the clock with its switch for
  non-maskable interrupts, the DMA controllers, PCI configuration, and the ports that reset the machine
  or enter system management mode. For device memory, the addresses of the I/O and local APICs.
  **Not refused** is the keyboard controller's command port, although one of its commands resets the
  machine: a keyboard driver cannot do without it. Whoever gets it can end everything.
- **Registers of another device** in the table.

### 2. Reading ACPI

`lib/acpi` finds one table, starting from the RSDP that the bootloader passes on.

- **Nothing in the tables is believed before it is checked.** Every length is bounded, every table that
  is used must have a valid checksum, and nothing can make the search run on or panic.
- **Only memory is read.** Each address must lie in RAM that the firmware's memory map lists, and in a
  page that the kernel has mapped. A wrong pointer could otherwise make the kernel read a device's
  registers, or the guard page below its stack, which would end the boot.
- If anything is wrong, the device is left out. The machine still starts.
- It is pure code without `unsafe`, tested on the host with broken tables.

### 3. Opening a device

```text
sys_device_open(devices, kind) -> handle                                             (23)
```

- **`devices` is a new authority,** `ObjectRef::Devices` (type 11), with `WRITE` to use it and `GRANT` to
  pass it on, like the three that init has already. It is appended to init's manifest, at
  `INIT_DEVICES_HANDLE` (slot 5).
- The new capability has `READ` and `WRITE`, and `GRANT` if the authority has it. So somebody who was lent
  the authority without `GRANT` can use devices, but not hand them out.
- **It is a child of the authority** in the derivation tree. Revoking the authority takes back every
  device that was opened with it, wherever it went, and detaches it (ADR-0016 §4).
- Opening a device twice gives two capabilities. Who uses it is up to the holder of the authority.
- Errors: `EBADF` or `EACCES` without the authority, `EINVAL` for a number that is no kind, and the new
  `ENODEV` (19) if the machine has none. The authority is checked first, so that nobody else learns which
  devices there are, nor which numbers are kinds.

Passing on a part, attaching, and revoking work as in ADR-0016.

### 4. No other way

`mint_into`, which makes every capability that does not come from another, **refuses hardware**. The
boot self-test of ADR-0016 uses hardware that no machine has, and has a function of its own for that,
which nothing else may call.

### 5. What page table entries mean

At boot, right after loading its page tables, the kernel now sets the **page attribute table** to what it
holds after a reset, if the firmware has changed it. Entry 3, which the kernel selects for device memory,
is then "uncacheable". Allowing no-execute pages moved to the same place. The kernel also discards every
translation that the firmware left in the CPU, including global ones, which loading page tables does not
discard.

### 6. What #108 asks for, and where it is

| #108 | Where |
|------|-------|
| permission bitmap, grant and revoke of ports | ADR-0016 §3: one bitmap for the CPU, changed when switching |
| `ltr` on every switch to a driver | not needed with one bitmap |
| mapping and unmapping device memory | ADR-0016 §3 and §4 |
| table of hardware regions, from UEFI and ACPI | §1 and §2 |
| nothing outside of it | §1, §4, and parts that can only get smaller (ADR-0016 §2) |
| a driver uses COM1 until it is revoked | boot check 34.3, from init to the driver and back |

---

## Rationale

1. **Correctness:** The rules for what may be in the table are the rules for what any program can ever
   reach. They are in one pure function, tested without a kernel.
2. **Safety:** Everything is refused unless it is known to be a device. Firmware data is treated like input
   from a user.
3. **Simplicity:** One more authority in init's manifest and one system call. No list of capabilities
   whose length depends on the machine.

---

## Alternatives Considered

### Alternative 1: Give init a capability to each device at boot

**Pros:** No system call.

**Cons:** Init's handles are ABI (ADR-0012), and devices differ. Init would need another way to learn which
handle is which. Init's table would hold devices that nobody uses.

**Why Not Chosen:** A fixed authority and a question by kind are simpler, and revoking all devices at once
comes for free.

### Alternative 2: Let whoever holds the authority name any port or address

**Description:** `sys_io_open(devices, base, length)`, checked against the list.

**Cons:** Programs would contain addresses of hardware, and guess. The list would have to be right about
everything that is *not* a device.

**Why Not Chosen:** Asking for "the serial port" says what is meant, and cannot be wrong by a digit.

### Alternative 3: An AML interpreter, or reading the PCI bus

**Pros:** Would find nearly every device.

**Cons:** An interpreter runs a program from the firmware in the kernel. Devices on the PCI bus can mostly
access memory by themselves, which a capability to their registers would hand out (ADR-0016, Risks).

**Why Not Chosen:** Neither is needed for the serial driver (#112). The PCI bus can come with DMA (#110),
possibly as a driver itself.

### Alternative 4: List the HPET, which ACPI describes too

**Cons:** Nothing needs it. On some machines it can be told to signal by writing to an address.

**Why Not Chosen:** What is in the table can be given away. Without a use, it should not be.

---

## Consequences

### Positive

- A program can get real hardware for the first time, through init, and lose it again.
- Everything that can ever be given out is in the boot log.

### Negative

- Four kinds of device. Anything else needs a change to the kernel.
- The kernel and a driver can use the serial port at the same time until #113 settles who may.
- A machine without UEFI graphics has no screen device, and a very old one without the FADT's flags has no
  keyboard, even if it is there.

### Risks

- **The keyboard controller can reset the machine** with one command. A keyboard driver must be able to
  send commands, so this comes with the device. *Mitigation:* the command port is a kind of its own, and
  init can keep it.
- **The list of ports that control the machine may not be complete** for every chipset. *Mitigation:* it is
  a second line of defense. Ports get into the table only from the kernel's own code.
- **"Reserved" can be memory that the firmware uses.** *Mitigation:* only the screen's address comes from
  outside, and UEFI's graphics driver reports it.

---

## Safety and Security Considerations

- **New `unsafe` code:** reading firmware tables as bytes, after checking that they are memory; the
  page attribute table; and probing the serial port's scratch register.
- **Init is the root of trust for devices,** as it is for memory and endpoints.

---

## Implementation Plan

- [x] `lib/acpi`: finding a table, and the keyboard controller's flag. Host tests.
- [x] `ferrous-cap`: `DeviceKind`, `DeviceTable`, `ObjectRef::Devices`, `Capability::opened_device`, the
  manifest. Host tests.
- [x] `ferrous-boot-info`: telling memory from everything else. Host tests.
- [x] `kernel/src/io/devices.rs`: discovery and opening; `mint_into` refuses hardware.
- [x] Syscall 23 and `ENODEV`, and `device_open` in `lib/userspace`.
- [x] Page attribute table.
- [x] Boot self-test 34.
- [x] Docs: the ADRs above, ARCHITECTURE, ROADMAP, CHANGELOG.

---

## References

**Ferrous Kernel Documents:**
- [ADR-0010](ADR-0010-capability-derivation-delegation-revocation.md) - Derivation tree and revocation
- [ADR-0012](ADR-0012-initial-capability-space.md) - Init's manifest and its handles
- [ADR-0016](ADR-0016-driver-hardware-access.md) - Hardware access, and what it left open

**GitHub Issues:**
- Implementation: [#108](https://github.com/iamvirul/ferrous-kernel/issues/108)
- Related: [#109](https://github.com/iamvirul/ferrous-kernel/issues/109),
  [#110](https://github.com/iamvirul/ferrous-kernel/issues/110),
  [#112](https://github.com/iamvirul/ferrous-kernel/issues/112),
  [#113](https://github.com/iamvirul/ferrous-kernel/issues/113)

**External References:**
- ACPI Specification 6.5, 5.2.5 "RSDP", 5.2.8 "XSDT" and 5.2.9.3 "IA-PC Boot Architecture Flags"
- Intel SDM Vol. 3A, 12.12 "Page Attribute Table (PAT)"

---

## Notes

- **Out of scope:** interrupts (#109), DMA (#110), the PCI bus, AML, write-combining for the screen, and
  telling a program how large or in which format the screen is.

---

## Status History

- 2027-01-01: Created (Status: Proposed), with the implementation.
- 2027-01-01: Accepted (PR #199), which also contains the implementation.

  Validated in QEMU in debug and release builds, with 256 MiB, 512 MiB and 4 GiB, by boot checks
  34.1–34.5. In them, a driver uses the real serial port and the real screen, which init opened. All four
  devices are found. On a machine without keyboard controller and screen, tried by hand, only the serial
  port is.

  All 27 mutants are caught.

  Not exercised by any automatic test: a machine without these devices, firmware that has changed the page
  attribute table or whose tables are broken (the reader is tested with such tables on the host), and real
  hardware.

---

## Supersedes / Superseded By

- Supersedes nothing. It amends ADR-0005 (a new object type), ADR-0007 (a syscall and an error), ADR-0012
  (init's manifest) and ADR-0016 (the page attribute table, and who mints).

---

## Approval

- **Proposed by:** iamvirul on 2027-01-01
- **Accepted by:** iamvirul on 2027-01-01 (PR #199)
- **Reviewed by:** —
