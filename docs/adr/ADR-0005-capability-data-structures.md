# ADR-0005: Capability Data Structures

**Status:** Accepted  
**Date:** 2026-12-09  
**Deciders:** iamvirul  
**Tags:** phase-2, capabilities, security, cap-table

---

## Context

Phase 2.3 starts the capability system. Under the charter, all authority must flow through
it: no ambient authority, unforgeable tokens, and revocation always possible. Task 2.3.1
(#76) defines the in-memory representation. That covers the capability value, the
per-process capability table, and the handle user space uses to name a slot. Everything in
2.3.2–2.3.4 and in IPC (2.4) is built on these types, so their shape is fixed here.

The current state of the system:

- `docs/CAPABILITY_SYSTEM.md` (Phase 0) sketches capabilities as **random 128-bit
  identifiers** in a **global kernel capability table**, with a growable
  `Vec<Option<Capability>>` per process. Its "Phase 2 decision" chose the cryptographic-ID
  option.
- No kernel RNG exists. Kernel objects live in fixed-size tables addressed by slot index.
  For example, `TaskId` is a slot in the 64-entry task table, and that slot is reused after
  a task exits.
- `Process` (2.1.1) has a placeholder comment for `capability_space`. Its fields are
  atomics, so it has no lock of its own yet.
- 2.2.5 overflowed the boot stack with multi-KiB by-value temporaries in debug builds.
  Kernel task stacks are 16 KiB.

Constraints from #76 include:

- a fixed-size table (e.g. 256 slots) with O(1) or O(table size) operations;
- slot 0 is always null;
- a generation counter rejects stale references after slot reuse;
- a `u32` rights newtype;
- no raw pointers visible to user space;
- only the kernel creates capabilities.

**Related GitHub Issues:**
- Proposed in: #105 (PLANNING: ADR for Capability Data Structures)
- Implements design for: #76 (2.3.1 Capability Data Structures)
- Blocks: #77 (2.3.2 Derivation and Delegation), #78 (2.3.3 Capability Syscalls),
  #79 (2.3.4 Initial Capability Space), #80/#83 (IPC endpoint and capability integration)

**Numbering note:** #105's title says "ADR-0003". The ROADMAP's Phase 2 ADR table already
reserves ADR-0003 for the process model and ADR-0005 for capability data structures. This
record follows the ROADMAP.

---

## Decision

**Decision:**
> A capability is a small, `Copy`, pointer-free value: a **typed object reference** plus
> a **rights mask**. It lives only in kernel memory, in a fixed 256-slot
> **per-process capability table**. User space names a capability by a **generation-tagged
> slot handle**, never by its contents. Unforgeability comes from user space being unable
> to write the table, not from secret or random identifiers. Kernel objects are named by
> generation-tagged **object IDs**, so a capability to a destroyed object is detected and
> never dereferenced.

The pure types live in a new host-testable crate, `lib/cap` (`ferrous-cap`), following the
`ferrous-sched` pattern. The kernel adds locking, process integration and tracing in
`kernel/src/cap/`.

### 1. Object references: `ObjectId` and `ObjectRef`

```rust
/// Names one incarnation of a kernel object in its kind's object table.
pub struct ObjectId { index: u32, generation: u32 }    // Copy, Eq

/// What a capability points at. The variant *is* the type tag.
pub enum ObjectRef {
    Process(ObjectId),
    Task(ObjectId),
    Endpoint(ObjectId),
    MemoryRegion(ObjectId),
    IoPortRange { base: u16, count: u16 },              // hardware resource, no table
    Irq { line: u8 },                                   // hardware resource, no table
}

/// Fieldless mirror of `ObjectRef`, used for type checks and `cap_info`.
#[repr(u8)]
pub enum ObjectType { Null = 0, Process = 1, Task = 2, Endpoint = 3,
                      MemoryRegion = 4, IoPortRange = 5, Irq = 6 }
```

- **Typed indices, never pointers.** Each table-backed kind lives in its own kernel object
  table, so an `ObjectId` is meaningful only together with its variant. A `Task` id can
  never be used as an `Endpoint` id, because Rust's enum makes the tag and the payload
  inseparable.
- **Object generations.** Each object-table slot has a `u32` generation, incremented when
  the object is destroyed. Resolving a capability compares `ObjectId.generation` with the
  slot's current value. On a mismatch the operation fails with `ObjectGone`, and the slot
  is never touched. This prevents object ABA: a capability to an exited task cannot reach
  whatever task later reuses that slot.
- If an object slot's generation would wrap, the slot is **retired** (never reused), so
  a generation value is never repeated. At `2^32` incarnations per slot, retirement is a
  fail-safe that should never trigger in practice.
- **Adoption is incremental.** The `ObjectId` format is fixed now. Each object table
  adopts slot generations when its kind becomes capability-addressable: tasks and
  processes in 2.3.4, endpoints in 2.4.1, memory regions when they become objects.
- **Hardware resources** (`IoPortRange`, `Irq`) carry their range directly. They are
  never destroyed, and revoking access to them is a derivation-tree operation (2.3.2).
  [ADR-0016](ADR-0016-driver-hardware-access.md) defines how they are used, stores the last port
  instead of `count`, and adds `DeviceMemory` (type 10).
  [ADR-0017](ADR-0017-device-table.md) adds `Devices` (type 11), the authority they come from.
  [ADR-0018](ADR-0018-interrupts-for-drivers.md) defines how `Irq` is used: binding one needs `READ` and
  `CONTROL`, and acknowledging it `CONTROL`.
- The enum is **exhaustive** (no `#[non_exhaustive]`). Adding a kind therefore forces a
  compile-time review of every `match`, including the authorization checks.

### 2. Rights: `Rights(u32)`

A single bitmask newtype. Bit positions are fixed by this ADR; what each bit allows depends
on the object type:

| Bit | Name | Endpoint | MemoryRegion | Process / Task | IoPortRange | Irq |
|-----|------|----------|--------------|----------------|-------------|-----|
| 0 | `READ` | receive | map readable | query state | `in` | wait |
| 1 | `WRITE` | send | map writable | — | `out` | — |
| 2 | `EXECUTE` | — | map executable | — | — | — |
| 3 | `GRANT` | *may delegate this capability to another table* (all types) |||||
| 4 | `CONTROL` | close | — | kill / suspend / set priority | — | ack / mask |
| 5–31 | reserved | must be zero |||||

- **Per-type validity.** `ObjectType::valid_rights()` returns the bits that mean something
  for that type. Creating a capability with bits outside that mask is a kernel bug: debug
  builds assert, and the constructor returns `Err(CapError::InvalidRights)`. A capability
  therefore never carries bits that a future meaning could silently activate.
- **Boundary validation.** `Rights::from_bits(u32)` rejects reserved bits. User-supplied
  rights are only accepted through it.
- **No `REVOKE` right.** Authority to revoke comes from holding an ancestor in the
  derivation tree (2.3.2), not from a bit. With a bit, any holder could revoke siblings it
  never derived.
- Meanings for kinds that are not implemented yet (endpoints, memory regions, IRQs) are
  provisional, and the ADR that implements each kind finalizes them
  ([ADR-0006](ADR-0006-ipc-mechanism.md) did so for endpoints, and
  [ADR-0014](ADR-0014-message-buffers.md) for `READ` and `WRITE` on memory regions, where `WRITE`
  also allows sending). The bit positions do
  not move.
- Why one mask rather than per-type rights types: derivation (`new ⊆ old`) and
  `cap_info` stay uniform, and the syscall ABI needs one `u32` anyway. Typed helpers such
  as `rights.allows_send()` keep call sites readable.

### 3. The capability value

```rust
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Capability { object: ObjectRef, rights: Rights }   // fields private
```

- **16 bytes, `Copy`, no `Drop`, no pointers**, checked by a compile-time
  `size_of::<Capability>() <= 16` assertion. `Option<Capability>` uses the enum tag's
  niche and stays 16 bytes, which is also checked.
  *Since [ADR-0015](ADR-0015-ipc-capabilities.md), an endpoint capability can have a 64-bit badge, so
  the size is 24 bytes.*
- **The null capability is the empty slot 0**, not an `ObjectRef` variant. No value of
  this type can mean "nothing", so every `Capability` names a real object.
- **Minting.** `Capability::new(object, rights)` is called only on object-creation paths
  and when building the initial capability space (2.3.4). Code review enforces this, and a
  `grep` for `Capability::new` is the audit list. Kernel code is trusted. The forgery
  boundary that matters is user→kernel, and no user-reachable path turns bytes into a
  `Capability`: there is no `From<u64>`, no `transmute`, and no deserialization.
- **No derivation metadata in the value.** Parent links (2.3.2) live in the *slot*. If
  links were in the value, copying it would copy revocation structure.

### 4. The capability table: `CapabilityTable`

```rust
pub const CAP_TABLE_SLOTS: usize = 256;

struct Slot { generation: u32, cap: Option<Capability> /* + derivation link: a NodeId, ADR-0010 */ }
pub struct CapabilityTable { slots: [Slot; CAP_TABLE_SLOTS] }
```

**Operations** (pure, host-tested; `n` = 256):

| Operation | Behaviour | Cost |
|-----------|-----------|------|
| in-place construction | The table is `repr(transparent)` over `[Slot; 256]`. Writing `Slot::initial(i)` to every element gives a fresh table: slot 0 null at generation 0, all others empty at generation 1. `is_pristine()` verifies this. | O(n) |
| `insert(cap) -> Result<CapHandle, CapError>` | Uses the **lowest** free slot ≥ 1 and returns its handle. Returns `TableFull` if none is free. | O(n) |
| `lookup(handle) -> Result<&Capability, CapError>` | Checks the index, the generation and occupancy. | O(1) |
| `remove(handle) -> Result<Capability, CapError>` | Clears the slot and increments its generation. | O(1) |

- **Null slot invariant.** Slot 0 is never occupied, never written and never returned by
  `insert`. Removing it gives `NullSlot`, and looking it up gives `Null`. The null
  handle names nothing and authorizes nothing.
- **Slot generations.** `remove` increments the slot's generation, so every handle still
  pointing at the old occupant becomes stale. A later `insert` into the same slot produces
  a handle that does not equal any earlier one. If a slot's generation would wrap past
  `u32::MAX`, the slot is retired and stays empty for the table's lifetime.
- **Lowest-free allocation.** It is deterministic and easy to test, like POSIX
  descriptors. The cost is O(256), well inside #76's bound, and avoids a free list that
  must be kept consistent.
- **No duplicate or copy in 2.3.1.** Every additional copy of a capability, whether in the
  same table or another, is created by 2.3.2's `derive`/`delegate`, which record a
  derivation link. *There are no untracked copies*, so revocation can always find every
  descendant. Moving a capability is `remove` followed by `insert` under the kernel
  wrapper.
- **Size.** About 20 bytes per slot, so 5 KiB per table, or about 7 KiB once 2.3.2 adds
  its link. The table is too large to pass by value on a 16 KiB kernel stack, and debug
  builds materialize temporaries. It is therefore built **in place on the heap**, and
  building it never creates a stack temporary at any optimization level. It is allocated
  once at process creation and never grows.
- **Allocation failure.** A failed allocation is a process-creation error, not a panic.
  `Box::new_uninit` aborts on OOM, and `Box::try_new_uninit` is unstable on our stable
  toolchain. The kernel therefore calls `alloc::alloc::alloc(Layout::new::<CapabilityTable>())`
  itself. A null result returns `Err(OutOfMemory)`. Otherwise it writes
  `Slot::initial(i)` to each element (20 bytes at a time) and takes ownership with
  `Box::from_raw`. This lives in a single audited
  constructor, `kernel/src/cap/`'s `new_table()`.

### 5. Handles: `CapHandle(u64)`

```text
 63          48 47                          16 15            0
+--------------+------------------------------+---------------+
|  reserved=0  |   slot generation (u32)      |  index (u16)  |
+--------------+------------------------------+---------------+
```

- **This is the only way user space names a capability.** It is opaque to user space and
  passed in a syscall register.
- **Decoding.** `CapHandle::from_raw(u64)` rejects non-zero reserved bits and returns
  `InvalidHandle`. An index of 256 or more fails at `lookup`. The index field is 16 bits,
  so the table can grow to 65 536 slots without an ABI change.
- **Null handle.** It is `0`. Because live slots start at generation 1, a zero-initialized
  user variable can only ever decode as null, never as a live capability.
- **What a handle reveals.** Only facts about the caller's own table. It contains no
  kernel address or `ObjectId`.
- **Why the generation goes in the handle.** #77/#78 sketch `u16` indices. A bare index
  is ABA-prone at the ABI. For example, a process removes slot 5 and later receives a
  different capability there; a stale handle held by a confused library would silently
  act on the new capability. The 32-bit generation turns that into a `StaleHandle` error.
  2.3.3's syscall signatures take and return `CapHandle` instead of `u16`.

### 6. Errors

```rust
pub enum CapError {
    InvalidHandle,      // reserved bits set or index out of range
    Null,               // the null handle was used where a capability is required
    NullSlot,           // attempt to modify slot 0
    EmptySlot,          // slot not occupied
    StaleHandle,        // slot generation mismatch
    TableFull,          // no free slot
    InvalidRights,      // reserved bits, or bits invalid for the object type
    WrongType,          // capability names a different object type than required
    InsufficientRights, // required rights not a subset of the capability's
    ObjectGone,         // object generation mismatch: the object was destroyed
}
```

- Internally, the variants stay distinct for tracing and tests. 2.3.3 maps them to errnos
  and may merge variants at the ABI.
- **No variant carries an object identity**, so an error cannot leak which object a stale
  capability used to name.

### 7. Authorization path and kernel integration

`Process` gains a `CapabilitySpace` (`kernel/src/cap/`). It wraps an
`IrqSpinLock<Box<CapabilityTable>>` together with the owner's pid and per-error denial
counters. Its lock is "the owning process locked" from #76. A capability-checked syscall does the following:

1. Decode the `CapHandle` (boundary validation).
2. Lock the caller's table, `lookup`, **copy the `Capability` out** (16 bytes), and
   release the lock.
3. `cap.require(ObjectType, Rights)`, which may fail with `WrongType` or
   `InsufficientRights`.
4. Resolve the `ObjectId` in its object table under that table's own lock. If the
   generation does not match, fail with `ObjectGone`.
5. Act, then emit a trace event.

- **Linearization.** The lookup in step 2 is the linearization point. A revoke that runs
  after it does not abort the operation already in flight. This is the standard
  check-then-use contract (seL4 behaves the same way on one core). It is safe because
  step 4 still rejects a destroyed object.
- **Lock order.** A capability table lock is never held while taking an object table
  lock. Operations that touch two capability tables (delegation, 2.3.2) lock them in
  ascending `ProcessId` order. *(Amended by [ADR-0010](ADR-0010-capability-derivation-delegation-revocation.md):
  no operation holds two table locks; delegation locks src, the derivation tree and dst
  one at a time, and the tree lock always comes after a table lock.)*
- **Contexts.** Interrupt handlers never touch a capability table.
- **Observability.** The kernel wrapper, not the pure crate, emits structured events:
  `cap.insert`, `cap.remove` and `cap.denied`. Each carries the pid, the handle, the
  object type, the rights and the error. A per-error denial counter is kept for each
  process. `ObjectId`s appear in kernel-only traces and never in anything returned to
  user space.

---

## Rationale

**Key Factors:**
- **Unforgeability by construction.** The table is in kernel memory and user space
  holds only indices into its own table. A process therefore cannot name a capability it
  was not given, no matter what bits it guesses. Random 128-bit IDs add nothing to that
  guarantee, and they would require an RNG, a global hash table and per-use hashing.
- **No dangling references without `unsafe`.** Typed indices plus generations give
  use-after-free detection with no raw pointers, no reference counting and no `Drop` in
  the table. Destroying an object does not need to find its capabilities, because they
  fail on their next use.
- **Bounded, host-testable core.** The data structures are fixed-size and pure, and every
  operation is O(1) or O(256). All the invariants can be unit-tested on the host, as was
  done for `ferrous-sched`.
- **ABA closed at both layers.** Slot generations cover stale handles, and object
  generations cover stale objects.

**Alignment with Charter Principles:**
- *Correctness first*: invariants (null slot, no untracked copies, rights ⊆ valid mask) are
  enforced by types and checked operations, not convention.
- *Unsafe is explicit and isolated*: the pure crate has no `unsafe`. The kernel
  has a single audited constructor (raw allocation, in-place initialisation, then
  `Box::from_raw`).
- *Simplicity*: one flat table per process and one rights mask. There is no global
  capability table and no guarded-page-table CNode hierarchy.
- *No ambient authority*: there is no root capability and no default rights. The only
  way to obtain a capability is minting at creation or derivation (2.3.2).
- *Fail fast, fail visibly*: generation wrap retires a slot instead of risking ABA, and
  rights outside the valid mask are a debug assertion.

---

## Alternatives Considered

### Alternative 1: Random 128-bit capability IDs in a global table (CAPABILITY_SYSTEM.md)

**Description:** Each capability is a random secret. User space presents the secret, and
the kernel looks it up in a global table.

**Pros:**
- Capabilities could be passed outside kernel-mediated channels (sparse capabilities).
- A process could hold any number of capabilities.

**Cons:**
- Security rests on randomness quality, and there is no kernel RNG yet.
- It needs a global hash table, with locking and hashing on every syscall.
- Leaked bytes (logs, core dumps, side channels) become usable authority.
- Revocation and "which process holds what" become global scans.

**Why Not Chosen:** Partitioned capabilities (a kernel-held table plus local indices)
provide unforgeability with no secrets, at lower cost and with simpler revocation. This
ADR **supersedes the "Phase 2 decision" sections of `CAPABILITY_SYSTEM.md`** on
capability identifiers.

---

### Alternative 2: Reference-counted pointers (`Arc<Object>`) inside capabilities

**Description:** A capability holds a counted pointer, which keeps the object alive.

**Pros:**
- Resolving a capability is a pointer dereference, with no object-table lookup.
- Objects die exactly when their last capability goes.

**Cons:**
- `Capability` stops being `Copy` and gains a `Drop`, so every table operation can run
  destructors.
- It needs a heap-allocated object per kind, plus atomic increments on every copy.
- "Destroy now" (kill a process that others hold capabilities to) conflicts with
  liveness by reference counting.
- Pointers must be kept from leaking through `cap_info` and debug output.

**Why Not Chosen:** Generations give explicit destruction plus safe staleness detection,
with less `unsafe` surface. Lifetime tied to references can be revisited per object kind
if a kind needs it.

---

### Alternative 3: Bare `u16` slot index as the user handle (no generation)

**Description:** The handle is just the slot number, as in POSIX descriptors and as
sketched in #78.

**Pros:**
- It is the simplest ABI, with the smallest handles.

**Cons:**
- Slot reuse is ABA at the ABI. A stale index silently names a different, newer
  capability. That is a confused-deputy bug inside one process, and it gets worse once
  libraries share a table.

**Why Not Chosen:** The generation costs nothing (handles already travel in 64-bit
registers) and turns silent misuse into `StaleHandle`.

---

### Alternative 4: Growable `Vec` table or a seL4-style CNode tree

**Description:** A table that grows on demand, or hierarchical guarded CNodes.

**Pros:**
- No fixed per-process limit.
- CNodes allow sharing sub-spaces between processes.

**Cons:**
- Reallocation under a spin lock and unbounded memory per process.
- CNode address decoding is a large source of complexity for no Phase 2 need.

**Why Not Chosen:** #76 requires a fixed size. The 16-bit index field leaves room to grow
the flat table later without an ABI break.

---

### Alternative 5: Per-type rights types (`EndpointRights`, `MemoryRights`, ...)

**Description:** Each object kind gets its own rights type, checked at compile time.

**Pros:**
- Meaningless rights can't even be expressed.

**Cons:**
- Derivation, `cap_info` and the syscall ABI all need a type-erased form anyway.
- Generic code would need a trait or enum layer over every kind.

**Why Not Chosen:** One `Rights(u32)` plus a per-type validity mask gives the same
guarantee at runtime with far less machinery. Typed helper methods recover readability.

---

## Consequences

### Positive

- 2.3.2–2.3.4 and IPC build on fixed, tested types with clear invariants.
- The pure capability core has no `unsafe`. The kernel has one audited allocation constructor.
- The syscall boundary has a single validated entry: `CapHandle::from_raw`, then
  `lookup`, then `require`.
- Stale handles and stale objects are both explicit errors.

### Negative

- Each process holds about 5–7 KiB of capability table, even if it has few capabilities.
- Each process can hold at most 256 capabilities until the table grows.
- Insertion is O(256) rather than O(1).
- Each capability-addressable object table must add per-slot generations (tasks and
  processes in 2.3.4).
- #78's draft syscall signatures change from `u16` indices to `CapHandle`.

### Risks

- **Minting discipline is enforced by review, not by the type system.** *Mitigation:* a
  single constructor, an audit list of `Capability::new` call sites, and the user/kernel
  boundary as the real forgery barrier. A `MintToken` capability-to-mint can be
  introduced later if the call sites spread.
- **Rights meanings for unimplemented kinds may need to change.** *Mitigation:* the bit
  positions are fixed and the meanings are explicitly provisional. Each kind's ADR
  finalizes its column before that kind becomes capability-addressable.
- **Check-then-use window.** *Mitigation:* the object generation check at step 4, and
  documented linearization at lookup. SMP (Phase 3) revisits this with the locking
  design.

### Implementation Notes

- New crate `lib/cap` (`ferrous-cap`, `no_std`, no `alloc`), containing `ObjectId`,
  `ObjectRef`, `ObjectType`, `Rights`, `Capability`, `CapHandle`, `CapabilityTable` and
  `CapError`.
- `kernel/src/cap/` holds the `Process` field, the boxed in-place construction, tracing
  and a boot self-test.
- The 2.3.1 implementation uses placeholder `ObjectId`s for the boot self-test only.
  Real minting arrives with 2.3.4 (initial capability space) and object-table
  generations.

---

## Safety and Security Considerations

**Unsafe Code:**
- **`new_table()` in the kernel is the only `unsafe` in the design.** It performs a raw
  `alloc` with the table's own `Layout`, writes `Slot::initial(i)` to each of the 256
  `Slot` elements, then calls `Box::from_raw`. Its invariants are:
  - the pointer is non-null and was allocated with `Layout::new::<CapabilityTable>()`
    from the global allocator, which is the allocator `Box` frees with;
  - `CapabilityTable` is `#[repr(transparent)]` over `[Slot; CAP_TABLE_SLOTS]`, so the
    allocation holds exactly 256 contiguous `Slot`s;
  - every element is written before the `Box` exists.
- The result is checked by `debug_assert!(table.is_pristine())` in `new_table()`, and in
  every build by boot check 24.1.
- *As built:* the pure crate cannot write slot-by-slot into uninitialised memory without
  `unsafe` (which it forbids). The proposed `init(&mut MaybeUninit<Self>)` was therefore
  replaced by the public, opaque `Slot::initial(i)` plus the documented
  `repr(transparent)` layout.
- Nothing else needs `unsafe`: capabilities contain no pointers, and tables are plain
  arrays.

**Security Implications:**
- The threat model is a malicious user process that controls every syscall argument.
- Every handle bit pattern decodes to exactly one of three outcomes: one of the caller's
  own live capabilities, the null handle, or an error. Out-of-table authority is
  unreachable.
- Rights can only shrink. `require` checks a subset relation, and 2.3.2's derivation
  enforces `new ⊆ parent`.
- No kernel addresses or `ObjectId`s reach user space. `cap_info` (2.3.3) returns only
  `ObjectType` and `Rights`.
- Generation retirement means ABA cannot be forced by churning a slot `2^32` times.

---

## Performance Considerations

- `lookup` costs one bounds check, one generation compare and a 16-byte copy.
  `require` costs a tag compare and a mask test. Object resolution adds one table index
  and a generation compare. There is no hashing and no allocation on the authorization
  path.
- `insert` is a linear scan of at most 256 slots, 5 KiB of contiguous memory.
- Measuring this is deferred to the Phase 2 syscall benchmarks. A free list can replace
  the scan without changing the API if profiling shows a need.

---

## Dependencies

**Depends on:**
- ADR-0007: System call ABI (64-bit argument registers carry `CapHandle`)
- #66 / 2.1.1: `Process` structure (hosts the table)
- `IrqSpinLock` (2.2.1) for the per-process table lock

**Blocks:**
- #77 (2.3.2): adds derivation links to `Slot`, plus `derive`, `delegate` and `revoke`
- #78 (2.3.3): `sys_cap_*` syscalls over `CapHandle`
- #79 (2.3.4): initial capability space and object-table generations
- ADR-0006 / #80, #83: endpoints as capability-addressable objects

---

## Implementation Plan

- [x] `lib/cap`: types, `CapabilityTable` operations, compile-time size assertions, and
  host tests (35 tests, with each invariant mutation-tested). The tests cover the null-slot invariants, lowest-free insertion, a full
  table, generation increments, stale and reserved-bit handles, wrap retirement, the
  rights validity masks and `require`.
- [x] `kernel/src/cap/`: a `CapabilitySpace` field on `Process`, in-place boxed construction,
  and tracing for insert, remove and denied.
- [x] Boot self-test (step 24). It inserts until the table is full, removes and
  reinserts to show a stale handle is rejected, and shows the null handle and slot 0 are
  inert. It is wired into `scripts/verify-boot.sh`.
- [x] Docs (in this ADR's PR): the ADR index, the ROADMAP ADR table and 2.3.1 status,
  and pointers in `CAPABILITY_SYSTEM.md` and `ARCHITECTURE.md` to this ADR replacing the
  cryptographic-ID and global-table text.
- [x] Docs (implementation PR): the CHANGELOG entry and marking 2.3.1 complete in the
  ROADMAP.

---

## References

**Project Documents:**
- [CAPABILITY_SYSTEM.md](../CAPABILITY_SYSTEM.md) - Phase 0 capability design (partly superseded)
- [ARCHITECTURE.md](../ARCHITECTURE.md) - System architecture
- [CHARTER.md](../CHARTER.md) - Design principles
- [ADR-0004](ADR-0004-scheduler-algorithm.md) - Task table (slot-indexed handles)
- [ADR-0007](ADR-0007-system-call-abi-and-dispatch.md) - Syscall ABI and error encoding

**GitHub Issues:**
- Proposal: [#105](https://github.com/iamvirul/ferrous-kernel/issues/105)
- Implementation: [#76](https://github.com/iamvirul/ferrous-kernel/issues/76)
- Follow-ups: [#77](https://github.com/iamvirul/ferrous-kernel/issues/77),
  [#78](https://github.com/iamvirul/ferrous-kernel/issues/78),
  [#79](https://github.com/iamvirul/ferrous-kernel/issues/79)

**External References:**
- seL4 Reference Manual, "Capability Spaces" (CSpace, CNode, CDT)
- Fuchsia Zircon handles (process-local handle values, rights masks)
- Tanenbaum et al., "Using Sparse Capabilities in a Distributed Operating System" (1986),
  the approach rejected in Alternative 1

---

## Notes

- **Out of scope here:**
  - Derivation-link layout, revocation traversal and delegation slot hints (2.3.2's
    ADR or amendment).
  - Errno mapping (2.3.3).
  - The initial capability set (2.3.4).
- **Open question for 2.3.4:** whether `ProcessId`, which is monotonic and never
  reused, needs an object generation at all, or whether processes get an object table
  for uniformity. The `ObjectRef::Process(ObjectId)` shape supports either.
  *[ADR-0012](ADR-0012-initial-capability-space.md) §2 answers it: none is needed,
  and the never-reused pid fills the `ObjectId`.*

---

## Status History

- 2026-12-09: Created (Status: Proposed)
- 2026-12-09: Accepted (PR #176). Implemented in `lib/cap` (`ferrous-cap`: the pure
  types and table, 35 host tests) and `kernel/src/cap/` (`CapabilitySpace`, `mint`, the
  in-place `new_table`). `Process::new` is now fallible (`ProcessCreateError::OutOfMemory`).
  Validated in QEMU in debug and release builds by boot checks 24.1–24.5. Each table
  invariant was mutation-tested.

---

## Supersedes / Superseded By

- **Supersedes:** the capability-identifier "Phase 2 decision" in
  [CAPABILITY_SYSTEM.md](../CAPABILITY_SYSTEM.md) (random 128-bit IDs and a global table).
  That document is not an ADR. It now carries a superseded-in-part banner and inline
  notes pointing to this record.

---

## Approval

- **Proposed by:** iamvirul on 2026-12-09
- **Accepted by:** iamvirul on 2026-12-09 (PR #176)
- **Reviewed by:** —
