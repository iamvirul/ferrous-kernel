# ADR-0018: Device Interrupts as Messages to Drivers

**Status:** Accepted  
**Date:** 2027-01-02  
**Deciders:** iamvirul  
**Tags:** phase-3, drivers, interrupts, ipc, capabilities, syscalls

---

## Context

A driver can use the registers of its device (ADR-0016, ADR-0017), but it can only find out that
something has happened by looking again and again. #109 asks for the device's interrupt to reach the
driver, an ordinary program in ring 3.

What is there already:

- **One stub per line** of the two 8259 interrupt controllers, and a dispatcher that handles the timer and
  counts everything else as unexpected. All other lines are masked (ADR-0009).
- **`ObjectRef::Irq`,** a capability type without a use (ADR-0005). `READ` was meant for waiting, and
  `CONTROL` for acknowledging.
- **Endpoints,** where a task waits for a message from anyone, and **badges** that tell the senders apart
  (ADR-0013, ADR-0015).

What is unsettled:

- **How a driver waits for two things.** It has clients as well as a device, and a process has one task. If
  waiting for the interrupt is a call of its own, the driver is deaf to its clients meanwhile.
- **Who stops a device that goes on asking.** The dispatcher cannot, because only the driver knows the
  device. An interrupt that nobody handles would otherwise come again at once, for ever.
- **Who may have which line.** The timer's line would stop the machine.

**Related GitHub Issues:**
- Implements design for: #109 (3.1.3 Interrupt routing to user space)
- Depends on: ADR-0005, ADR-0009, ADR-0013, ADR-0015, ADR-0016, ADR-0017
- Feeds: #111 (3.1.5), #112 (3.2.1)

---

## Decision

**Decision:**
> A driver **binds** its device's interrupt to one of its own endpoints. When the interrupt comes, the
> kernel **masks the line** and sends an empty message there, with the **badge** that the driver chose. The
> line opens again when the driver **acknowledges**. The driver waits with the `sys_ipc_receive` it uses for
> its clients.

### 1. Which interrupts there are

The device table (ADR-0017) gets two more kinds:

| Kind | Number | Line | In the table if |
|------|--------|------|-----------------|
| `SerialInterrupt` | 5 | 4 | the serial port is |
| `KeyboardInterrupt` | 6 | 1 | the keyboard controller is |

- `sys_device_open` gives a capability to `ObjectRef::Irq`, with `READ`, `CONTROL`, and `GRANT` if the
  authority has it. Passing on, removing and revoking work as for registers.
- An interrupt is a kind of its own, so a driver that only polls need not be given it.
- **Refused:** line 0 (the timer), line 2 (it connects the second controller), lines that the controllers
  do not have, and a line that another device in the table has.
- `mint_into` now refuses interrupts too, as it does all hardware.

### 2. Binding

```text
sys_interrupt_bind(interrupt, endpoint) -> 0                                         (24)
```

- `interrupt` needs `READ` and `CONTROL`. With only one of them, the driver would be told once and could
  not go on.
- `endpoint` needs `WRITE`, like sending to it, and must have a **badge**. The badge is how the driver knows
  that a message is the interrupt. Clients cannot fake it: they cannot choose theirs, and only who may
  receive at an endpoint can make badges for it. The driver must not give a client the same one.
- A line is bound **once**. A second attempt gets the new error `EBUSY` (16), whoever makes it.
- Errors: `EBADF` and `EACCES` as everywhere, `EINVAL` without a badge, `EPIPE` if the endpoint is closed.

**A binding ends** when either capability is removed or revoked, when the endpoint is closed, or when the
process that made it ends. The line is masked before the call that caused this returns. Then the line can be
bound again, for example by the next instance of a driver that has crashed.

### 3. From the device to the driver and back

1. **The interrupt comes.** The dispatcher masks the line and acknowledges the interrupt at the controller,
   so that all other lines are heard.
2. **The driver is told.** If a task waits to receive at the endpoint, it gets the message and becomes
   runnable; an idle CPU turns to it at once. Otherwise the next `sys_ipc_receive` there returns the
   message, **before** those of any clients that wait.
3. **The driver deals with the device,** so that it no longer asks.
4. **It acknowledges,** and the line opens:

```text
sys_interrupt_acknowledge(interrupt) -> 0                                            (25)
```

- It must be the very capability that was bound. Another copy of it, in this process or another, gets
  `ESRCH`, as does acknowledging when nothing was received since the last time.
- Receiving the message is like receiving any other: a caller that is still owed an answer is let go
  (ADR-0013 §3).
- Everything in the dispatcher takes bounded time. It neither logs nor allocates.

**What a driver must be ready for:**

- **One interrupt can stand for several events.** There is at most one message per line until it is
  acknowledged. The driver must look for everything there is to do, until the device no longer asks. If it
  acknowledges before that, it may not be told again: these controllers notice when a device *starts* to ask.
- **An interrupt can come without a cause.** The controller remembers one that came while the line was
  masked. The driver may have dealt with it already.

### 4. The interrupt controller stays the 8259

#109 asks for the I/O APIC. **This uses the 8259 pair, which the timer already does.**

- Every device in the table is on one of its lines.
- On the I/O APIC, an interrupt that comes while its line is masked is lost, unless the device holds the
  line (level-triggered). Ours do not. §3 would not work there as it is.
- It needs the ACPI table of interrupt controllers, a mapping for its registers, and the timer moved over.
  None of that brings a driver anything today.

Programs do not see the difference: they name a device, not a line. The I/O APIC comes when something needs
it: PCI devices (#110), or a second CPU (ADR-0009).

### 5. What #109 asks for, and where it is

| #109 | Here |
|------|------|
| `IrqCapability` with line, trigger mode and owner | `ObjectRef::Irq`. The mode is a fact about the device, which the kernel knows. The owner is in the binding |
| `sys_irq_register(line, flags)` | `sys_device_open` and `sys_interrupt_bind`: nobody names a line number |
| `sys_irq_wait(timeout)` | `sys_ipc_receive`, together with clients. No timeout, which receiving does not have either |
| `sys_irq_ack` | `sys_interrupt_acknowledge`. The controller has been told before, and the mask takes its place |
| a message to the driver | an empty one, known by its badge |
| a line without a driver is masked | always, and an interrupt that comes anyway is counted and masked. The dispatcher cannot log it |
| only the owner may acknowledge | only with the capability that was bound |
| test with a software interrupt | with a real one, from the serial port |

---

## Rationale

1. **Correctness:** A driver waits in one place, so it cannot miss one thing while it waits for another.
   How far an interrupt is, is a small state machine, tested without a kernel.
2. **Safety:** A device or a driver that misbehaves can silence its own line, and nothing else.
3. **Simplicity:** Two system calls. No new message format, no new way to wait, and no queue: one bit per
   line is enough, because a masked line is silent.

---

## Alternatives Considered

### Alternative 1: A system call that waits for an interrupt

**Description:** What #109 sketches.

**Pros:** Simpler to explain. Does not touch IPC.

**Cons:** With one task per process, a driver with clients needs a second process that turns interrupts into
messages.

**Why Not Chosen:** That second process is exactly what the kernel does here, without two more switches for
every interrupt.

### Alternative 2: Mark the message with a label or a flag of its own

**Cons:** Any client can choose its label. A flag would be a new field in a fixed format.

**Why Not Chosen:** The badge was made to say who sent something, and cannot be faked.

### Alternative 3: Leave the line open, and count

**Description:** Count interrupts until the driver looks. Needs no acknowledgement.

**Cons:** A device that keeps asking keeps the CPU from everything else, until the driver runs, which it may
never do.

**Why Not Chosen:** One broken driver would stop the machine.

### Alternative 4: The I/O APIC now

See §4.

---

## Consequences

### Positive

- Drivers can sleep until their device needs them.
- A driver that crashes in the middle leaves its line masked, and the next one can bind it.

### Negative

- Each interrupt costs two system calls and up to two switches. Fast devices will need to handle many events
  per interrupt.
- When the CPU is busy, the driver waits for its turn like everyone else. There are no priorities yet.
- A driver cannot wait for an interrupt "but no longer than" some time.
- Lines are not shared. Two devices on the same line cannot both have a driver.

### Risks

- **A device that always has something to say can keep a driver from its clients,** because its messages come
  first. *Mitigation:* only that driver is affected, and it decides when to acknowledge.
- **The line numbers are what every PC has, not what the firmware says.** That is in AML, which the kernel
  does not read (ADR-0017). If they are wrong, the driver hears nothing.
- **More than one CPU** needs the I/O APIC, and care when a line is masked while its interrupt is on its way
  to another CPU.

---

## Safety and Security Considerations

- **New `unsafe` code:** writing the masks of the interrupt controllers, in one function.
- The dispatcher now takes the IPC lock. That is safe because whoever holds it has interrupts off.
- Interrupt handlers still touch no capability table (ADR-0005). Whether a binding may go on is decided when
  something is revoked, not when an interrupt comes.

---

## Implementation Plan

- [x] `ferrous-ipc`: `InterruptLines`, and messages from the kernel in `Endpoint` and `Exchange`. Host tests.
- [x] `ferrous-cap`: interrupts in the device table, and their rights. Host tests.
- [x] `kernel/src/ipc/interrupts.rs`: bind, tell, acknowledge, unbind.
- [x] `pic` opens and closes lines; the dispatcher.
- [x] Syscalls 24 and 25, `EBUSY`, and both in `lib/userspace`.
- [x] Boot self-test 35.
- [x] Docs: the ADRs above, ARCHITECTURE, ROADMAP, CHANGELOG.

---

## References

**Ferrous Kernel Documents:**
- [ADR-0009](ADR-0009-timer-interrupts.md) - The interrupt controllers and the dispatcher
- [ADR-0013](ADR-0013-synchronous-send-receive-call.md) - Waiting and waking
- [ADR-0015](ADR-0015-ipc-capabilities.md) - Badges
- [ADR-0017](ADR-0017-device-table.md) - The device table

**GitHub Issues:**
- Implementation: [#109](https://github.com/iamvirul/ferrous-kernel/issues/109)
- Related: [#110](https://github.com/iamvirul/ferrous-kernel/issues/110),
  [#111](https://github.com/iamvirul/ferrous-kernel/issues/111),
  [#112](https://github.com/iamvirul/ferrous-kernel/issues/112)

**External References:**
- Intel 8259A datasheet, "Interrupt Mask Register" and "Edge and Level Triggered Modes"
- Intel 82093AA (I/O APIC) datasheet, 3.2.4, "Interrupt Mask"
- seL4 Reference Manual, "Interrupts", for binding an interrupt to what a driver waits on

---

## Notes

- **Out of scope:** the I/O APIC, interrupts as messages on the bus (MSI), shared lines, priorities, and
  receiving with a timeout.

---

## Status History

- 2027-01-02: Created (Status: Proposed), with the implementation.
- 2027-01-02: Accepted (PR #200), which also contains the implementation.

  Validated in QEMU in debug and release builds, with 256 MiB and 4 GiB, by boot checks 35.1–35.6. In them,
  an ordinary program is the driver, and the real serial port interrupts. On a machine without keyboard
  controller and screen, tried by hand, the keyboard's interrupt is not in the table, and the checks pass.

  All 36 mutants are caught.

  Not exercised by any test: real hardware, an interrupt from the keyboard or through the second controller
  (only its masks are checked), and an interrupt at the very moment at which a kernel task closes the
  endpoint, which was found and fixed in review.

---

## Supersedes / Superseded By

- Supersedes nothing. It amends ADR-0005 (what the rights on `Irq` are for), ADR-0007 (two syscalls and an
  error), ADR-0009 (other lines than the timer's are opened) and ADR-0017 (two kinds of device).

---

## Approval

- **Proposed by:** iamvirul on 2027-01-02
- **Accepted by:** iamvirul on 2027-01-02 (PR #200)
- **Reviewed by:** —
