# ADR-0016: Hardware Access for Drivers

**Status:** Accepted  
**Date:** 2027-01-01  
**Deciders:** iamvirul  
**Tags:** phase-3, drivers, capabilities, security, memory, syscalls

---

## Context

Phase 3 moves drivers out of the kernel. A driver is an ordinary program, so the CPU keeps it from all
hardware. #107 asks for the capability that opens exactly one device's registers to it, and for that to
end when the capability is revoked.

x86 devices have two kinds of registers:

- **I/O ports**, used with the instructions `in` and `out`. In ring 3, the CPU checks a bitmap in the
  task state segment (TSS) for every access. A set bit means a general protection fault (#GP).
- **Device memory (MMIO)**, physical addresses that are not RAM. Page tables decide who reaches them.

What the kernel has today:

- `ObjectRef::IoPortRange`, defined by ADR-0005 and never used. There is no type for device memory.
- Derivation, delegation, messages and revocation that work for every type (ADR-0010, 0011, 0015).
- One TSS, with no bitmap, so all ports are denied.
- Message buffers: memory mapped into a program at an address that the kernel chooses (ADR-0014).

What is unsettled:

- **#107 and #108 overlap.** #107's acceptance criteria need the enforcement that #108 describes.
- **The bitmap has one bit per port.** It cannot tell reading from writing, but #107 wants separate
  rights.
- **Revocation is lazy** (ADR-0010): a dead capability is noticed when it is used. Hardware access does
  not go through the kernel, so nobody would notice.
- **No-execute pages are not enabled.** #107 wants device memory never to be executable.

**Related GitHub Issues:**
- Implements design for: #107 (3.1.1 Driver capability model)
- Depends on: ADR-0003, ADR-0005, ADR-0008, ADR-0010, ADR-0011, ADR-0014, ADR-0015
- Feeds: #108 (3.1.2), #109 (3.1.3), #110 (3.1.4), #112 (3.2.1)

---

## Decision

**Decision:**
> A capability can name a range of **I/O ports** or of **device memory pages**. A copy can be made for a
> **part** of the range, never for more. Holding one opens nothing: a process **attaches** it, and from
> then on its program uses the hardware without the kernel. **When that capability is revoked or
> removed, it is detached before the system call returns.**

### 1. The capabilities

| Object | Names | Rights |
|--------|-------|--------|
| `IoPortRange(PortRange)` | 1 to 65536 consecutive ports | `READ`, `WRITE`, `GRANT` |
| `DeviceMemory(DeviceRange)`, type 10 | consecutive 4 KiB pages of physical address space | `READ`, `WRITE`, `GRANT` |

- They are **hardware resources** in the sense of ADR-0005: they carry their range, have no object
  table, and are never destroyed.
- Both types can only hold valid ranges: not empty, and not beyond the last port or physical address.
- `DeviceRange` is packed, so that a `Capability` stays at 24 bytes.
- **Only the kernel mints them,** and it must do so only for devices. A capability to RAM would be a
  capability to everything.

### 2. Taking a part

```text
sys_cap_derive_part(handle, rights, skip, count) -> new handle                        (21)
```

- `count` ports or pages, leaving out the first `skip` of the capability's own. Counting from its start
  means that there is no address to get wrong, and a holder does not need to know where the range is.
- None, or any that are not its own: `EINVAL`. Any other type: `EACCES`. More rights: `EACCES`.
- The copy is a child in the derivation tree, like every other.
- #107 wants a *strict* sub-range. The whole range is allowed here, as equal rights are in ADR-0010: a
  parent needs a copy that it can revoke without losing its own.

### 3. Attaching

```text
sys_io_attach(handle) -> first port, or address of the first byte                     (22)
```

- **It is explicit.** A program that only passes a capability on, such as init, never gets access, and
  the kernel has something to answer with: the address, or an error.
- Attaching the same capability again gives the same answer.

**Ports** need `READ` *and* `WRITE`. With only one of them, attaching is `EACCES`: the CPU cannot enforce
it, and a right that is not enforced must not look as if it were. If a device ever needs a port that can
only be read, the kernel can offer a system call for it.

- The TSS gets the full bitmap, 8 KiB, which denies everything at first.
- Each task carries the ports of its process, at most 8 ranges (`EMFILE` beyond that).
- On a context switch, a task **without ports** only sets the TSS's bitmap offset to "none". For a task
  **with ports**, the kernel changes the bits of the previous driver's ranges and of its own, and only
  if they differ.
- A process's ports are **always computed from all its attachments**, never adjusted. Two overlapping
  ranges, one of which is revoked, come out right without a special case.

**Device memory** needs `READ`, and is writable with `WRITE`. It is mapped

- at `0x5000_0000_0000` plus 4 MiB for each slot in the table of attachments, with at least 2 MiB
  unmapped on either side. Programs cannot be loaded there;
- at most 2 MiB (512 pages) per capability (`EINVAL` beyond that);
- **uncached**, because reading or writing a register is an action;
- **never executable.** The kernel enables no-execute pages (`EFER.NXE`) at boot for this, and refuses to
  run on a CPU without them.

There can be 64 attachments in the whole system (`ENFILE` beyond that).

### 4. Losing access

**An attachment exists only while the capability it was made with is live.**

- **`sys_cap_revoke`** ends the attachments made with the capability *and with every copy of it*, in any
  process. This is how a parent takes hardware back.
- **`sys_cap_remove`** ends only what the caller attached with that very capability. Copies that it passed
  on stay live (ADR-0010), and so do their attachments.
- Both do so in the same interrupt-disabled scope and **before they return**, by ending every attachment
  whose derivation node is dead.
- After that, an access ends the program, with #GP for a port and #PF for device memory, **unless another
  live attachment of the same process still allows it**. A port can be in two attached ranges; it is
  denied when the last of them is gone. Device memory has an address of its own for each attachment,
  which faults from then on, until the process attaches something else that gets the same address. The
  fault can be expected, for example, by whoever restarts the driver.
- A process's attachments end with it. That comes *before* its address space is freed, because the pages
  do not belong to the frame allocator.
- #107 suggests that the driver be told first, so that it can stop. That is up to whoever revokes: send a
  message, wait for the answer, then revoke. The kernel does not wait for a driver, which may be the
  reason for the revocation.

### 5. What #107 calls these operations

| #107 | Here |
|------|------|
| `cap_io_grant(cap, process)` | any way to pass a capability on: as the gift of a new program, in a message, or `sys_cap_delegate`, and then `sys_io_attach` by the receiver |
| `cap_io_derive(cap, range, ops)` | `sys_cap_derive_part` |
| `cap_io_revoke(cap)` | `sys_cap_revoke` |
| a bitmap for every process | the ranges for every process, and one bitmap for the CPU |

### 6. What is left for #108

This ADR includes the enforcement in #108, because #107 cannot be tested without it. What remains there
is **which hardware exists**: the table of device regions from ACPI and the firmware, and minting the
first capabilities from it, for init.

**Until then, no program can get any hardware.** Init's manifest is unchanged, and only the boot
self-test mints these capabilities. *([ADR-0017](ADR-0017-device-table.md) has added this since.)*

---

## Rationale

1. **Correctness:** What a program can reach follows from one table, and the table follows from the
   derivation tree. No second copy of the truth can get out of date.
2. **Safety:** Everything is denied unless something allows it: the offset, the bitmap's first contents,
   and the page tables. The check that a part is within its range cannot overflow, and is tested without
   a kernel.
3. **Simplicity:** Passing on, limiting and taking back are what capabilities already do. Only two system
   calls are new.
4. **Performance:** Registers are accessed at full speed. Tasks without ports, nearly all of them, pay for
   a comparison and a two-byte write per switch.

---

## Alternatives Considered

### Alternative 1: A system call for every register access

**Pros:** Revocation is immediate without further work. Ports could be read-only or write-only.

**Cons:** A byte on the serial port would take several system calls. Device memory would need one as well.

**Why Not Chosen:** #107 asks for hardware enforcement. It stays possible for single ports.

### Alternative 2: A TSS, or at least a bitmap, for every driver

**Description:** As #107 and #108 suggest: 8 KiB per process, and `ltr` or a copy on each switch.

**Pros:** The bitmap never has to be changed when switching.

**Cons:** Memory for each driver, which can run out and must outlive its use by the CPU. `ltr` needs the
descriptor to be rewritten each time. Copying 8 KiB costs more than changing a few bytes.

**Why Not Chosen:** A driver has a handful of ports. Their ranges fit into the task's own data.

### Alternative 3: Access comes with holding the capability

**Pros:** No `sys_io_attach`.

**Cons:** Init would have access to the hardware of every driver it starts. The address of device memory
would need another way to the program. Receiving a message could fail for lack of page tables.

**Why Not Chosen:** Least privilege, and errors belong to the call that causes them.

### Alternative 4: Notice a revoked capability on the next fault or switch

**Pros:** Revoking stays as cheap as it is.

**Cons:** An open port or a mapped page does not fault. The driver could go on until it is switched away.

**Why Not Chosen:** #107 requires that there is no such window.

### Alternative 5: Accept ports with only `READ`, and open them fully

**Why Not Chosen:** The holder could write to a device that it was only meant to look at.

---

## Consequences

### Positive

- A driver can be given exactly the registers of its device, and nothing else.
- Access can be taken back at any moment, from a driver that hangs as well as from one that cooperates.
- No-execute pages are available for other uses, such as stacks and data.

### Negative

- Revoking looks at all 64 attachments, and unmaps up to 512 pages for each that ends, with interrupts
  off. Only the holder of the capability can cause that.
- A port cannot be given for reading only.
- Devices with more than 2 MiB of registers, such as a framebuffer, need several capabilities, whose
  parts are not mapped next to each other.
- The TSS grows by 8 KiB. That space is in the kernel image, because it must not start as zeroes, which
  would allow everything.

### Risks

- **A device that can access memory gives its driver all of memory.** Such a device can be told to write
  anywhere. Without an IOMMU, a capability to its registers is as good as the kernel's own. Mitigation:
  none here. #110 (DMA) has to address it, and whoever gives out such a device must know it.
- **Some ports control the machine itself:** the interrupt controller, the timer, PCI configuration,
  reset. Mitigation: nothing mints them, and the device table refuses them
  ([ADR-0017](ADR-0017-device-table.md)). **One exception:** the command port of the keyboard
  controller, `0x64`, can reset the machine, and is a device that init can open and pass on.
- **The kernel maps RAM in whole GiB** (since v0.2.0), so its own map can also cover device memory, as
  cacheable. The CPU's memory type registers keep it uncached, as the firmware set them up. The kernel
  does not access it that way.
- **Uncached** relies on the page attribute table being as it is after a reset. Firmware that changes it
  would change what the bits mean. Mitigation: the kernel sets it at boot (ADR-0017 §5).

---

## Safety and Security Considerations

- **A capability cannot be widened.** `partial_child` is the only way to change a range, and it computes
  the new one from the old one's own start.
- **The caller is taken from the scheduler** (ADR-0011), never from an argument.
- **Ring 0 is not affected.** The CPU does not look at the bitmap there.
- **New `unsafe` code:** changing the TSS with interrupts off, and mapping device pages. Both are in one
  function each.
- **One CPU only.** Another CPU could be running the driver whose access is taken away. With more, each
  needs its own TSS, and revoking has to interrupt the others, as for TLB entries.

---

## Implementation Plan

- [x] `ferrous-cap`: `PortRange`, `DeviceRange`, `PortSet`, `PortBitmap`, the window for device memory,
  `Capability::partial_child`, `CapError::OutOfRange`. Host tests.
- [x] `kernel/src/arch/x86_64/`: the bitmap in the TSS, and no-execute pages.
- [x] `kernel/src/io/`: attach, and detach on revocation, removal and the end of a process.
- [x] Syscalls 21 and 22, and functions for them and for ports in `lib/userspace`.
- [x] Boot self-test 33, with a driver as an ordinary program.
- [x] Docs: the ADRs above, ARCHITECTURE, CAPABILITY_SYSTEM, ROADMAP, CHANGELOG.

---

## References

**Ferrous Kernel Documents:**
- [ADR-0003](ADR-0003-process-model.md) - Address space layout, and how processes end
- [ADR-0005](ADR-0005-capability-data-structures.md) - Hardware resources as objects
- [ADR-0010](ADR-0010-capability-derivation-delegation-revocation.md) - Derivation tree and revocation
- [ADR-0014](ADR-0014-message-buffers.md) - The other window in user space
- [ADR-0015](ADR-0015-ipc-capabilities.md) - Passing capabilities on, and revocation that reaches
  waiting tasks

**GitHub Issues:**
- Implementation: [#107](https://github.com/iamvirul/ferrous-kernel/issues/107)
- Related: [#108](https://github.com/iamvirul/ferrous-kernel/issues/108),
  [#109](https://github.com/iamvirul/ferrous-kernel/issues/109),
  [#110](https://github.com/iamvirul/ferrous-kernel/issues/110),
  [#112](https://github.com/iamvirul/ferrous-kernel/issues/112)

**External References:**
- Intel SDM Vol. 1, 19.5.2 "I/O Permission Bit Map"
- Intel SDM Vol. 3A, 4.6 "Access Rights" and 12.12 "Page Attribute Table (PAT)"

---

## Notes

- **Out of scope:** interrupts (#109), DMA (#110), write-combining, ports wider than the instructions
  that a program uses for them, and letting go of hardware without giving up the capability.

---

## Status History

- 2027-01-01: Created (Status: Proposed), with the implementation.
- 2027-01-01: Accepted (PR #198), which also contains the implementation.

  Validated in QEMU in debug and release builds, with 256 MiB and 4 GiB, by boot checks 33.1–33.7. In
  them, an ordinary program uses a real port, the scratch register of the serial port. For device memory,
  the kernel plays the device with three pages of its own, because no device is in every machine.

  25 of 26 mutants are caught. The one that is not leaves no-execute pages disabled: the firmware in QEMU
  has enabled them already, so nothing changes there.

  Not exercised by any test: real device memory, real hardware, and firmware that leaves no-execute pages
  off.

---

## Supersedes / Superseded By

- Supersedes nothing. It amends ADR-0003 §2 (address space layout), ADR-0005 (`IoPortRange`, and a new
  object type) and ADR-0007 (syscall numbers).

---

## Approval

- **Proposed by:** iamvirul on 2027-01-01
- **Accepted by:** iamvirul on 2027-01-01 (PR #198)
- **Reviewed by:** —
