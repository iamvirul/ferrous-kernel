# ADR-0012: Initial Capability Space for Processes

**Status:** Accepted  
**Date:** 2026-12-22  
**Deciders:** iamvirul  
**Tags:** phase-2, capabilities, security, process, bootstrap

---

## Context

Phase 2.3.4 (#78) decides what a new process may do before anyone grants it anything. The
mechanism is in place:

- capabilities, tables and handles (ADR-0005);
- derivation, delegation and revocation (ADR-0010);
- the capability syscalls and the process registry (ADR-0011).

What is missing is the starting state. #78 asks for:

- **an init process** holding a self capability, root memory, root endpoint creation and
  debug log access;
- **child processes** that start with a self capability and nothing else;
- **a documented manifest**, with no implicit or hidden grants.

Four gaps in the current code stand in the way:

1. **`sys_log` checks nothing.** Any process can write to the kernel log, so a "debug log
   capability" would be decoration. It also prints user text as is: text containing a
   newline can imitate a kernel log line.
2. **Three of the four authorities cannot be expressed.** `ObjectRef` names *objects* (a
   process, an endpoint, a memory region). "May allocate frames", "may create endpoints"
   and "may write the log" are not objects of any existing kind.
3. **Processes have no `ObjectId`.** ADR-0005 left open, for this task, whether a process
   needs an object generation.
4. **`registry::create()` returns a process with an empty table**, and the boot harness
   mints a test capability into it by hand.

There is no process-spawn syscall and no separate init binary yet. Those are 2.5 (#84,
#85). Endpoint objects are 2.4.1 (#80).

**Related GitHub Issues:**
- Implements design for: #78 (2.3.4 Initial Capability Space for Processes)
- Depends on: ADR-0005 (#76), ADR-0010 (#77), ADR-0011 (#79)
- Changes: ADR-0007 (#70), the `sys_log` signature
- Feeds: #84 (2.5.1 Minimal Init Process), #80 (2.4.1 Endpoints)

---

## Decision

**Decision:**
> Every registered process is created with exactly one capability: **itself**, in slot 1.
> The init process, pid 1, additionally receives three **root authorities** listed in one
> constant manifest: frame allocation, endpoint creation and the debug log. All other
> authority flows from init by explicit delegation. `sys_log` takes a capability handle and
> requires the debug-log authority.

### 1. Three new object types

```rust
pub enum ObjectRef {
    // ... Process, Task, Endpoint, MemoryRegion, IoPortRange, Irq (ADR-0005)
    FrameAllocator,      // authority to allocate physical frames and address spaces
    EndpointFactory,     // authority to create IPC endpoints
    DebugLog,            // authority to write to the kernel log
}
```

| Type | Discriminant | `WRITE` means | `GRANT` means | Enforced |
|------|--------------|---------------|---------------|----------|
| `FrameAllocator` | 7 | allocate frames, create address spaces | may delegate | no syscall allocates yet |
| `EndpointFactory` | 8 | create an endpoint | may delegate | from 2.4.1 (#80) |
| `DebugLog` | 9 | write to the kernel log | may delegate | by this task |

- They are **singleton authorities**: unit variants with no `ObjectId`, like the hardware
  resources `Irq` and `IoPortRange`. They name something that always exists and is never
  destroyed. Access is ended by revocation, not by destroying an object.
- `valid_rights()` for all three is `WRITE | GRANT`. No other bit has a meaning yet, so
  none can be set.
- One variant each, not `System(kind)`. `cap.require(ObjectType::DebugLog, WRITE)` then
  checks the whole question. With a shared variant, a handler that forgot to compare the
  kind would accept a memory capability for logging.
- Discriminants 0–6 do not change. `sys_cap_info` reports the new ones.

**The last column matters.** Only `DebugLog` is checked by a syscall in this phase. The
other two are granted now because #78 defines init's authority, and because every syscall
that later allocates memory or creates endpoints must check them from its first version.
Holding one today permits nothing.

### 2. Naming a process: `ObjectId` from the pid

`ProcessId::object_id()` puts the pid's low 32 bits in `index` and its high 32 bits in
`generation`.

- Pids are monotonic and never reused (ADR-0011 §3), so the full 64-bit value already names
  one incarnation. That is the property an object generation exists to provide.
- The mapping is lossless and needs no new state. Resolving one is
  `registry::lookup(pid)`, and an unregistered pid is `ObjectGone`.
- This **closes ADR-0005's open question**: processes need no separate generation.

### 3. The self capability

| Property | Value |
|----------|-------|
| Object | `Process(own pid)` |
| Rights | `READ \| CONTROL` |
| Slot | 1, generation 1, in every registered process |
| Derivation | a root: no other process holds an ancestor |

- **No `GRANT`.** A process cannot hand control of itself to another process. Least
  privilege says to leave the right out until something needs it. Supervision and debugging
  need a considered design, not a default.
- **It is a root node,** so no other process can revoke it. A parent does not get authority
  over a child by creating it. If the spawn syscall (2.5) decides a parent should hold a
  capability to its child, that will be an explicit second grant. *It does:
  [ADR-0003](ADR-0003-process-model.md) §3.*
- **It is not needed to exit.** #78 warns that a process without its self capability might
  be unable to exit. `sys_exit` and `sys_yield` therefore stay ungated: they affect only
  their caller, so they are not authority over anything else. A process that removes its
  self capability loses the future self-management calls and can still exit.

### 4. The init manifest

The init process is **pid 1**. The registry reserves that pid, so it is init's whatever
order boot creates processes in. Other pids start at 2.

| Slot | Handle constant | Object | Rights | Why init holds it |
|------|-----------------|--------|--------|-------------------|
| 1 | `SELF_HANDLE` | `Process(1)` | `READ \| CONTROL` | as every process (§3) |
| 2 | `INIT_FRAMES_HANDLE` | `FrameAllocator` | `WRITE \| GRANT` | source of all user memory |
| 3 | `INIT_ENDPOINTS_HANDLE` | `EndpointFactory` | `WRITE \| GRANT` | source of all endpoints |
| 4 | `INIT_LOG_HANDLE` | `DebugLog` | `WRITE \| GRANT` | console output for init and its services |
| 5 | `INIT_DEVICES_HANDLE` | `Devices` | `WRITE \| GRANT` | source of all hardware ([ADR-0017](ADR-0017-device-table.md)) |

- **One table in code.** `ferrous_cap::INIT_MANIFEST` is a `const` array, and
  `create_init` loops over it. There is no other place where the kernel grants an
  authority, so adding one means editing the reviewed table.
- **The handles are ABI.** User space has to know where its first capabilities are. The
  constants live in `ferrous-syscall`, and creation fails if a grant lands on a different
  handle. Slots are append-only: a new entry takes the next slot.
- **It is logged.** Each grant prints one `cap.manifest` line at info level: pid, handle,
  type and rights. `scripts/verify-boot.sh` expects exactly these lines, so the code, the
  boot log and the documentation cannot drift apart unnoticed.
- `CAPABILITY_SYSTEM.md` carries the same table as the user-facing manifest.

#78 and older documents also mention spawn, resource-group and scheduler authorities.
They are **not** granted. Each will join the manifest together with the first syscall that
checks it.

### 5. Creating processes

```rust
pub fn create() -> Result<Arc<Process>, ProcessCreateError>;       // self capability only
pub fn create_init() -> Result<Arc<Process>, ProcessCreateError>;  // pid 1, self + manifest
```

- **Grant first, then publish.** The process is built and its capabilities are minted
  *before* it is registered. No other process can observe or delegate to a half-initialized
  table. If a grant fails, the process is dropped, its derivation nodes are released, and
  nothing was registered.
- **`create_init` succeeds once per boot.** Later calls fail with
  `ProcessCreateError::InitExists`, even if init has been unregistered. Otherwise pid 1
  would be reused, and a second set of roots would exist.
- **`create` takes no capability arguments.** A child receives authority only through
  `sys_cap_delegate`, from a process that holds it with `GRANT`. There is no parameter
  through which the kernel could grant something quietly.
- New error `ProcessCreateError::Capability(CapError)` reports a failed grant, for example
  a full derivation pool.

### 6. `sys_log` requires a capability

| Number | Syscall | Arguments | Result |
|--------|---------|-----------|--------|
| 3 | `sys_log` | `handle, ptr: *const u8, len: u64` | `0` |

- `handle` must name a `DebugLog` capability with `WRITE`. The errors are the ones ADR-0011
  defines: `EBADF` if it is not a live capability of the caller, `EACCES` for the wrong
  type or a missing right.
- **Authority is checked before the pointer.** A caller with no right to log learns nothing
  about its memory arguments, and the kernel does no page walk for it.
- The number stays 3 and the handle comes first, as in syscalls 4–8. This changes ADR-0007's
  signature. The only user program is the in-tree ring-3 test, which changes with it.
- The caller names the capability. The kernel does not search the table for one that would
  do: that would make authority implicit again, and a process could not choose which of its
  capabilities to exercise.
- **One call writes one line.** Control characters in the text, newlines included, are
  written escaped (`\n`, `\u{1b}`). Otherwise a process holding only `DebugLog` could send
  `"\n[INFO ] ferrous_kernel: ..."` and forge a kernel line, or move the cursor of the
  terminal showing the log. Every line a process writes therefore starts with the `user:`
  target. Escaping can lengthen the text, by at most six times (a one-byte control character
  becomes `\u{1b}`), so one call prints at most 6 × `LOG_MAX_LEN` = 3072 bytes. Nothing is
  truncated, and valid text is never rejected for its content. The escaping is a pure function in `ferrous-syscall`.

### 7. What reaches untrusted processes

#78 requires that root capabilities never reach untrusted processes without explicit intent.

- **Nothing propagates by itself.** Creation grants self only. Delegation names one handle,
  one target and one rights mask.
- **Onward delegation can be cut off.** Delegating with `WRITE` but not `GRANT` gives the
  child the use of an authority and no way to pass it on.
- **It can be taken back.** Everything init delegates is a descendant of init's root, so
  `sys_cap_revoke` ends it in every process.

---

## Rationale

**Key Factors:**
- **A capability only means something if a syscall checks it.** Gating `sys_log` makes the
  manifest testable now, end to end, instead of documenting intentions.
- **One place to audit.** Outside the self-tests, `mint_into` ends up with two callers: the
  self grant and the manifest loop.
- **Fixed slots over a discovery protocol.** Four constants need no memory layout, parsing or
  startup message. ADR-0005 already guarantees that a fresh table fills from slot 1 at
  generation 1.

**Alignment with Charter Principles:**
- *No ambient authority*: `sys_log` stops being usable by everyone. What remains is that
  delegation can reach any registered pid (ADR-0011 §4).
- *Simplicity*: unit variants, one constant table, no new global state beyond a flag.
- *Fail fast, fail visibly*: a manifest mismatch or a failed grant stops creation.

---

## Alternatives Considered

### Alternative 1: Leave `sys_log` ungated and only hold the capability

**Pros:**
- No ABI change.

**Cons:**
- The capability would grant nothing, and any process could still write the log.

**Why Not Chosen:** #78 defines the capability as "sys_log access". Changing the signature
costs least now, while one in-tree program uses it.

---

### Alternative 2: One `System(kind)` object type

**Pros:**
- One discriminant for all system authorities, close to `CAPABILITY_SYSTEM.md`'s sketch.

**Cons:**
- `require()` would check the type but not the kind, leaving that to each handler.
- `sys_cap_info` would report the same type for unrelated authorities.

**Why Not Chosen:** It moves a check out of the type system and into convention.

---

### Alternative 3: Pass the initial capabilities in a user-memory structure

**Description:** The kernel writes a table of handles to a page in init's address space, as
seL4 does with BootInfo.

**Pros:**
- Self-describing, and it scales to many capabilities.

**Cons:**
- It is a second ABI, with its own layout, versioning and mapping, to carry four values.

**Why Not Chosen:** Constants are enough at this size. Handles are opaque `u64`s either way,
so 2.5 can add such a page later without changing the capabilities themselves.

---

### Alternative 4: Derive a child's self capability from its parent

**Pros:**
- A parent could revoke it.

**Cons:**
- The parent would need a capability to the child first, which is the question this avoids.
- Creating a process would silently confer authority over it.

**Why Not Chosen:** Control over a child should be an explicit grant, designed with the spawn
syscall.

---

### Alternative 5: Give init the self capability with `GRANT`

**Pros:**
- Init could let a supervisor control it.

**Cons:**
- No supervisor exists, and the right would sit unused in the most trusted process.

**Why Not Chosen:** Least privilege. Adding a right later is easy; removing one that programs
rely on is not.

---

## Consequences

### Positive

- Every process has a defined, minimal starting state, and init's authority fits in a
  four-row table.
- Every syscall now either names a capability or affects only its caller. The one remaining
  ambient element is the *target* of `sys_cap_delegate`, which is still a pid (ADR-0011 §4).
- 2.4.1 and 2.5 have the authorities to check from their first version.

### Negative

- `sys_log`'s signature changes, and multi-line text now needs one call per line.
- A process without a delegated log capability cannot print, not even to report why it
  failed. Its parent has to grant it one.
- Two of the four init capabilities protect nothing until later phases (§1).
- The well-known handles are ABI, so the manifest can only be appended to.

### Risks

- **Init can destroy authority for good.** If init revokes or removes a root, no one can
  create another until the next boot. *Mitigation:* init should delegate derived copies and
  keep the root. #84 already requires the kernel to halt if init exits.
- **Removing a root after delegating it leaves the copies unreachable.** ADR-0010 splices the
  node out, so each copy becomes a root of its own that only its holder can revoke.
  *Mitigation:* the same rule; recorded in the manifest documentation.
- **`FrameAllocator` has no limit.** Whoever holds it with `WRITE` may allocate without bound
  once a syscall exists. *Mitigation:* that syscall must decide on quotas. Nothing consumes
  the capability before then.

### Implementation Notes

- `ferrous-cap`: the three variants, their rights masks and `INIT_MANIFEST`.
- `ferrous-syscall`: the well-known handles, the log-text escaping, and `sys_log`'s
  documentation.
- `kernel/src/task/registry.rs`: the reserved pid, `create`, `create_init`.
- `kernel/src/syscall/mod.rs`: the authority check in `sys_log`.
- `boot/src/main.rs`: the ring-3 program runs as init, and the harness no longer mints a
  capability for it.

---

## Safety and Security Considerations

**Unsafe Code:**
- None added.

**Security Implications:**
- The threat model is a malicious child that controls all its syscall arguments. It starts
  able to name one object, itself, and can neither delegate that nor reach another process's
  table.
- A forged handle is `EBADF` (ADR-0005). Knowing init's well-known handle values helps no
  one else, because a handle is an index into the caller's own table.
- The log is shared. A process with `DebugLog` can write misleading text, but not a line
  that looks like the kernel's (§6). `user:` does not say *which* process wrote it.

---

## Performance Considerations

- Creating a process adds one mint. Creating init adds four.
- `sys_log` adds one registry lookup and one capability check, before a serial write that
  costs far more.

---

## Dependencies

**Depends on:** ADR-0005, ADR-0010, ADR-0011.

**Changes:** ADR-0007 (`sys_log` takes a handle).

**Blocks:**
- #84 (2.5.1) starts init from `create_init`.
- #80 (2.4.1) requires `EndpointFactory` to create an endpoint.

---

## Implementation Plan

- [x] `ferrous-cap`: object types and manifest. Host tests: rights masks, stable
  discriminants, every manifest entry valid and unique.
- [x] `ferrous-syscall`: the well-known handles, host-tested against ADR-0005's layout.
- [x] Registry: `create` with a self capability, `create_init`, the reserved pid, and
  rollback when a grant fails.
- [x] `sys_log` authority check, and escaping of control characters (host-tested).
- [x] Boot self-test (next free step):
  - a creation whose grants do not all fit registers nothing and releases the rest;
  - init holds exactly the manifest;
  - a child holds exactly its self capability, and cannot delegate it;
  - a second init is refused;
  - a child cannot log until init delegates `DebugLog` to it, and cannot pass it on.
- [x] Ring-3 test program, running as init: it logs through its handle, is refused with a
  null, wrong-type or `WRITE`-less handle, fails to forge a kernel line with an embedded
  newline, and delegates a subset to a child.
- [x] Docs: the manifest in `CAPABILITY_SYSTEM.md`, ADR-0007's number table,
  `BOOT_ARCHITECTURE.md`, ARCHITECTURE, ROADMAP and the CHANGELOG.

---

## References

**Project Documents:**
- [ADR-0005](ADR-0005-capability-data-structures.md) - Capability data structures
- [ADR-0007](ADR-0007-system-call-abi-and-dispatch.md) - Syscall ABI and dispatch
- [ADR-0010](ADR-0010-capability-derivation-delegation-revocation.md) - Derivation and revocation
- [ADR-0011](ADR-0011-capability-syscalls-and-process-registry.md) - Capability syscalls and registry
- [CAPABILITY_SYSTEM.md](../CAPABILITY_SYSTEM.md) - Capability system design

**GitHub Issues:**
- Implementation: [#78](https://github.com/iamvirul/ferrous-kernel/issues/78)
- Follow-ups: [#80](https://github.com/iamvirul/ferrous-kernel/issues/80),
  [#84](https://github.com/iamvirul/ferrous-kernel/issues/84),
  [#85](https://github.com/iamvirul/ferrous-kernel/issues/85)

**External References:**
- seL4 Reference Manual, "System Bootstrapping" (the initial thread's capabilities)

---

## Notes

- **Out of scope:**
  - a spawn syscall, and whether a parent holds a capability to its child (2.5);
  - requiring a `Process` capability to delegate to a process (ADR-0011 §4);
  - per-process memory quotas.

---

## Status History

- 2026-12-22: Created (Status: Proposed)
- 2026-12-22: Accepted (PR #183). Implemented in:
  - `ferrous-cap`: the three authority types, `SELF_RIGHTS` and `INIT_MANIFEST`;
  - `ferrous-syscall`: the well-known handles and `SingleLine`;
  - `kernel/src/task/registry.rs`: `create`, `create_init` and the reserved pid;
  - `kernel/src/syscall/`: the authority check in `sys_log`.

  Validated in QEMU in debug and release builds by boot checks 27.1–27.5 and by the ring-3
  program, which runs as init (checks 38–45). All 20 mutants tried are caught. One, a self
  capability that named init in every process, survived until the check stopped comparing
  the capability with the function that built it.

---

## Supersedes / Superseded By

- **Amends:** ADR-0007 (`sys_log` signature). It also closes the open question in
  ADR-0005's Notes about process object generations.

---

## Approval

- **Proposed by:** iamvirul on 2026-12-22
- **Accepted by:** iamvirul on 2026-12-22 (PR #183)
- **Reviewed by:** —
