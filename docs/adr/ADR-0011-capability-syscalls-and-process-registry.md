# ADR-0011: Capability System Calls and the Process Registry

**Status:** Accepted  
**Date:** 2026-12-09  
**Deciders:** iamvirul  
**Tags:** phase-2, capabilities, syscalls, process

---

## Context

Phase 2.3.3 (#79) exposes capability management to user space. User programs must manage
their authority only through these syscalls; they can never create or forge a capability.
Earlier ADRs supply the building blocks:

- **ADR-0005 (#76):** user space names a capability with `CapHandle(u64)`: a slot index
  plus the slot's generation. There are no raw indices.
- **ADR-0010 (#77):** `derive`, `delegate(src, h, dst, rights)`, `revoke` and `remove`,
  with liveness-checked lookups. #77's `slot_hint` was dropped.
- **ADR-0007 (#70):** the syscall ABI. Numbers 1–3 are assigned, errors are returned as
  `-errno` in RAX, and success values stay at or below `i64::MAX`.

Two pieces are missing:

1. **No "calling process".** The ring-3 test program runs on the boot task, and no
   `Process` exists for it. A syscall has no capability space to act on.
2. **No process registry.** `sys_cap_delegate` names its target by pid, but nothing maps
   a pid to a `Process`. `Process` values are created standalone, as in the boot
   self-tests.

The full process model (ADR-0003, still unwritten) and the initial capability space (#78,
2.3.4) come later. This ADR adds only the minimum the syscalls need, in a form those later
designs can extend.

**Related GitHub Issues:**
- Implements design for: #79 (2.3.3 Capability-Based Syscalls)
- Depends on: ADR-0005 (#76), ADR-0010 (#77), ADR-0007 (#70)
- Feeds: #78 (2.3.4 Initial Capability Space), #83 (2.4.4 IPC capability transfer)

**Note:** the ROADMAP had #78 and #79 swapped. #78 is 2.3.4 and #79 is 2.3.3, and this
PR fixes the table.

---

## Decision

**Decision:**
> Five syscalls, numbered 4–8, take a `CapHandle` and `u32` rights in registers, and map
> every `CapError` to a Linux-style errno that reveals nothing about kernel objects.
> **The caller is the process that owns the current task** (the TCB's `owner_pid`), looked
> up in a new **fixed-size process registry** that maps pid → `Arc<Process>`. A task whose
> owner is not registered has no capability space, so every capability syscall it makes
> fails with `EBADF`. There is no ambient authority.

### 1. Syscall numbers and arguments

| Number | Syscall | Arguments | Success value |
|--------|---------|-----------|---------------|
| 4 | `sys_cap_info` | `handle` | `(type << 32) \| rights` |
| 5 | `sys_cap_derive` | `handle, rights` | new handle |
| 6 | `sys_cap_delegate` | `handle, target_pid, rights` | the handle in the **target's** table |
| 7 | `sys_cap_revoke` | `handle` | number of capabilities revoked (subtree size) |
| 8 | `sys_cap_remove` | `handle` | `0` |

- **`handle` (RDI)** is decoded by `CapHandle::from_raw`. Reserved bits 48–63 give
  `EBADF`.
- **`rights` (RSI, or RDX for delegate)** is a `u32` in a 64-bit register. Any upper-half
  bit, or any reserved rights bit, gives `EINVAL` (via `Rights::from_bits`). The kernel
  never silently masks user rights: a malformed request is an error, not a weaker
  request.
- **`target_pid` (RSI)** is the full 64-bit `ProcessId`. It is looked up in the registry,
  and an unknown pid gives `ESRCH`.
- **`sys_cap_remove`** is not in #79's list. ADR-0010 makes "delete my copy" a separate
  operation from "revoke the subtree", and without it user space could only drop a
  capability by revoking everything derived from it.
- **`sys_cap_info` packing.**
  - Bits 0–31 hold the rights and bits 32–39 hold the `ObjectType` discriminant
    (ADR-0005). Bits 40–63 are zero.
  - The value fits in `MAX_SUCCESS_VALUE`.
  - No `ObjectId`, index, generation or kernel address is returned.
- **Handles as return values** have their top 16 bits zero, so they are also below
  `MAX_SUCCESS_VALUE`.

### 2. Error mapping

`SyscallError` gains five errnos, all Linux-compatible:

| `CapError` / condition | errno | Why |
|------------------------|-------|-----|
| `InvalidHandle`, `Null`, `NullSlot`, `EmptySlot`, `StaleHandle`, `Revoked`; caller has no process | `EBADF` (9) | "This handle does not name a capability you hold" |
| `WrongType`, `InsufficientRights` (including a missing `GRANT` and rights escalation) | `EACCES` (13) | You hold it, but it does not allow this |
| `InvalidRights`; non-zero upper rights bits | `EINVAL` (22) | Malformed argument (an existing variant) |
| `TableFull` | `EMFILE` (24) | Your table is full |
| `TreeFull` | `ENFILE` (23) | The system-wide pool is full |
| unknown `target_pid`; `ObjectGone` | `ESRCH` (3) | No such process or object |

- **Why some errors are merged.** All the "not a live capability of yours" cases are
  merged into one errno. A stale handle, a revoked one and an empty slot all mean the same
  thing to the caller, and telling them apart reveals revocation timing across processes
  for no benefit. The kernel still tells them apart internally: the per-error denial
  counters and `cap.denied` events keep the exact `CapError`.
- **No kernel object identities.** No errno, and no success value other than `cap_info`'s
  type and rights, reveals anything about kernel objects.

### 3. The process registry (`kernel/src/task/registry.rs`)

```rust
pub const MAX_PROCESSES: usize = 64;
static REGISTRY: IrqSpinLock<Registry>;          // [Option<Arc<Process>>; MAX_PROCESSES] + next pid

pub fn create() -> Result<Arc<Process>, ProcessCreateError>;   // allocates the next pid, registers
pub fn lookup(pid: ProcessId) -> Option<Arc<Process>>;          // O(MAX_PROCESSES) scan, clones the Arc
pub fn unregister(pid: ProcessId) -> Option<Arc<Process>>;
pub fn current() -> Option<Arc<Process>>;                       // lookup(owner_pid of current task)
```

- **Pids are monotonic and never reused.** They start at 1; pid 0 is the kernel, which
  has no `Process`. A stale pid can therefore never name a newer process. This settles
  ADR-0005's open question for now: processes do not need an object generation while pids
  are never reused.
- **Fixed size.** A 64-entry table; a full table makes `create()` fail with a new
  `ProcessCreateError::TableFull`. The fixed size follows the task table (64 slots,
  ADR-0004). The `Process` itself is on the heap behind an `Arc`.
- **The `Arc`'s job.** `lookup` clones the `Arc` and drops the registry lock before any
  capability operation. A target that is unregistered mid-`delegate` therefore stays
  alive until the call finishes, and its `CapabilitySpace` is dropped (releasing its
  derivation nodes, ADR-0010) only when the last `Arc` goes.
- **Lock order:** registry → *(released)* → capability table → derivation tree. The
  registry lock is never held while any capability lock is taken.
- **Current process.** `current()` reads the current task's `owner_pid` from the
  scheduler and looks it up. The scheduler gains `set_owner(task, pid)`, which the boot
  harness uses to run the ring-3 test program as a registered process. 2.5's real process
  spawn will set the owner when it creates a task.

### 4. Delegation target authority

For Phase 2, **any registered process is a valid delegation target**. The authority being
spread is checked (the caller must hold `GRANT`), but the right to *reach* the target is
not.

The consequence is that a process holding `GRANT` can push capabilities into another
process's table. That is not an escalation: the receiver gains authority, never loses any.
It would, however, be an **availability attack**:
- once the victim's 255 usable slots are full, the victim's own `derive` fails with
  `EMFILE`;
- the victim could not recover, because only the delegator learns the new handles and no
  syscall lists a table.

Phase 2 therefore **bounds unsolicited delegation** instead of trusting it:

- **Received quota.** Each table counts the entries it *received* from another process
  through `delegate`. That count can never exceed `RECEIVED_LIMIT = 128` slots. A
  delegation that would go past it fails for the **delegator** with `EMFILE` and leaves the
  target unchanged.
- **The target always keeps 127 slots** that no other process can fill. Flooding cannot
  make the target's own `mint`/`derive` fail; only the target's own capabilities can fill
  those slots.
- **What counts as received.** Delegating to your own process (`src == dst`) counts as
  your own entry, not a received one. A received entry stops counting when it is removed,
  revoked, or reclaimed by lazy clearing.
- **Mechanism.** Each slot records whether it was received (a flag stored in the slot,
  set only by cross-process `delegate`), and the table keeps the count. The quota is
  checked and updated under the target's table lock.
- **Discovery is deferred to IPC (2.4.4).** Received capabilities reach the target through
  a channel it chose to read: IPC transfer reports the new handles in the received message.
  Until then, the only cross-process delegation is the boot self-test, which passes handles
  out of band. A received capability the target never learns of costs at most quota space,
  and the delegator can revoke it. *Done in [ADR-0015](ADR-0015-ipc-capabilities.md).*

The full fix comes once processes are capability-addressable objects: delegation will
require a `Process` capability for the target, with `WRITE` meaning "may receive
capabilities". This is recorded as a risk.

### 5. Revoked handles, side effects and idempotency (#79)

**One rule for revoked handles.** Every capability syscall, **including `sys_cap_remove`**,
first looks its handle up with a liveness check (ADR-0010 §4).
- A revoked handle gives `EBADF`, and its slot is reclaimed (cleared and its generation
  bumped) as part of the same call.
- The result for a revoked handle therefore does not depend on call order: any first touch
  gives `EBADF` and frees the slot, and every later touch gives `EBADF` too.
- At the syscall layer, `remove` no longer differs from the others. The kernel-internal
  `CapabilitySpace::remove` may still accept dead entries for teardown and cleanup.

**Side effects:**
- **`cap_info`** changes nothing a caller can observe beyond reclaiming a revoked slot. That
  slot was already unusable; the only visible change is table space returning.
- **`derive` and `delegate`** create a new capability on every success, so they are not
  idempotent. A *failed* call creates nothing: the node is rolled back (ADR-0010) and the
  received quota is untouched. Its only possible side effect is the same reclamation of a
  revoked source slot. Retrying after any error is therefore safe.
- **`revoke` and `remove`** succeed once. A retry gets `EBADF`, and the state is the same
  either way.

### 6. Test plan

The ring-3 test program (ADR-0007, step 18) becomes **process 1**. Before entering
ring 3, the boot harness:
- creates it through the registry;
- sets the boot task's owner to it;
- mints one test capability for it: an endpoint with `READ | WRITE | GRANT`;
- creates **process 2** as the delegation target.

The test program checks, in order:
1. `info`
2. `derive`, plus escalation → `EACCES`
3. `delegate` to pid 2, delegation without `GRANT` → `EACCES`, and an unknown pid →
   `ESRCH`
4. `revoke` (count), plus the derived handle → `EBADF`
5. `remove`
6. bad handles and rights → `EBADF` / `EINVAL`
7. `remove` on a revoked handle → `EBADF`

As before, the exit code names the first failed check. Until #78 the test capability is
minted by the harness explicitly. This is the same audited `mint_into`, not a hidden
grant.

---

## Rationale

**Key Factors:**
- **The caller comes from the scheduler, not from user input.** The kernel never trusts a
  user-supplied "who am I". Owner pid → registry is the only path to a capability space.
- **No ambient authority even for unregistered tasks.** Kernel-only tasks (pid 0) have no
  `Process`, so a capability syscall from them is `EBADF`, not a privileged path.
- **Merged errnos.** They keep the ABI small and stable and avoid side channels. The
  precise error stays visible to kernel tracing.
- **Minimal registry.** It is just enough for pid lookup and "current", with
  never-reused pids and an `Arc` for lifetime. The process model ADR can replace the
  storage without changing the syscall ABI.

**Alignment with Charter Principles:**
- *No ambient authority*: the caller is derived, never asserted; unregistered tasks hold
  nothing.
- *Correctness first*: every argument is validated before use, and malformed rights are
  rejected rather than masked.
- *Simplicity*: five syscalls, one errno table and one fixed registry.

---

## Alternatives Considered

### Alternative 1: `u16` indices in the ABI (as drafted in #79)

**Pros:**
- Smaller values.

**Cons:**
- It reintroduces the ABA hazard that ADR-0005 removed with the generation in the handle.

**Why Not Chosen:** ADR-0005 already decided this; handles travel in 64-bit registers
anyway.

---

### Alternative 2: A distinct errno per `CapError`

**Pros:**
- Maximal diagnostics for user space.

**Cons:**
- It turns kernel-internal distinctions into ABI.
- Stale vs. revoked vs. empty leaks revocation timing across processes.

**Why Not Chosen:** The internal distinction is preserved by kernel tracing and the
denial counters.

---

### Alternative 3: Pass the caller's pid in a register

**Pros:**
- No scheduler coupling.

**Cons:**
- It lets user code claim to be any process.

**Why Not Chosen:** The caller must be derived by the kernel.

---

### Alternative 4: Masking out-of-range rights bits instead of rejecting them (#79's draft wording)

**Pros:**
- Lenient callers keep working.

**Cons:**
- A typo in a rights mask silently becomes a weaker (or different) request.

**Why Not Chosen:** "Validate at the boundary" means rejecting, not repairing.

---

### Alternative 5: Wait for the full process model (ADR-0003) before the syscalls

**Pros:**
- No interim registry.

**Cons:**
- It blocks 2.3.3 and IPC capability transfer on a much larger design.

**Why Not Chosen:** The registry is small and deliberately replaceable behind `lookup`,
`current` and `create`.

---

## Consequences

### Positive

- User space can derive, delegate, revoke, delete and inspect capabilities, which
  completes the 2.3 authority model except for initial capabilities (#78).
- 2.5 can use the registry and `set_owner` when it spawns real processes.
- IPC capability transfer (2.4.4) reuses `delegate` and the errno mapping.

### Negative

- The registry is a second global table, with an O(64) linear lookup.
- Any registered process is a delegation target (§4), bounded by the received quota.
- Each slot gets a received flag, plus a count per table.
- `ESRCH` for an unknown pid reveals whether a pid exists. Pids are not secret in Phase 2,
  and capability-addressed targets will remove this.

### Risks

- **Table flooding through delegation (§4).** *Mitigation:* it requires `GRANT`, and the
  `RECEIVED_LIMIT` quota keeps 127 slots of every table for the target's own
  capabilities. It is fully fixed once targets need a `Process` capability.
- **`set_owner` misuse.** *Mitigation:* the function is kernel-internal and audited, it
  rejects unknown tasks, and the boot harness is the only caller in Phase 2.

### Implementation Notes

- `ferrous-syscall`:
  - `SyscallNumber::{CapInfo, CapDerive, CapDelegate, CapRevoke, CapRemove}`;
  - the errnos `BadHandle` (EBADF), `Access` (EACCES), `NoProcess` (ESRCH),
    `TooManyCaps` (EMFILE) and `SystemCapsFull` (ENFILE);
  - pure argument decoders (`decode_rights`, `pack_cap_info`), host-tested.

  The `CapError` → errno map lives in the kernel, because `ferrous-syscall` does not
  depend on `ferrous-cap`.
- `kernel/src/task/registry.rs`; `scheduler::set_owner` / `current_owner`.
- `kernel/src/syscall/cap.rs`: the five handlers and the error mapping.
- `boot/src/main.rs`: processes 1 and 2, the test capability, and the extended ring-3
  program.

---

## Safety and Security Considerations

**Unsafe Code:**
- None added. Handlers take only register values: no user pointers.

**Security Implications:**
- **Boundary validation:** every argument is validated before any table access: the
  handle encoding, rights bits including the upper half, and the pid in the registry.
- **No object identities:** none cross the boundary.
- **Authority source:** the caller's identity comes from the scheduler only.

---

## Performance Considerations

- Each call costs an O(64) registry scan (plus an O(64) scan for `delegate`'s target) and
  then the ADR-0010 costs.
- There is no allocation on any syscall path; `Arc` clones are reference-count updates.

---

## Dependencies

**Depends on:** ADR-0005, ADR-0007 (extends its number table and errno set) and ADR-0010.

**Blocks:**
- #78 (2.3.4) uses `registry::create` for init.
- #83 (2.4.4) reuses delegation through the syscall layer.

---

## Implementation Plan

- [x] `ferrous-syscall`: numbers, errnos, rights decoding and info packing, with host
  tests.
- [x] Process registry, `set_owner` and `current()`, with a boot self-test.
- [x] Capability syscall handlers and the errno mapping, with the uniform revoked-handle
  rule (§5).
- [x] Received-entry flag and `RECEIVED_LIMIT` quota on cross-process `delegate` (§4),
  host-tested, with a boot check that a flooded target can still derive.
- [x] Ring-3 test program: the derive → delegate → revoke round trip, and the error cases.
- [x] Docs: mark this ADR Accepted; add the numbers to ADR-0007's table; update the
  ROADMAP and the CHANGELOG.

---

## References

**Project Documents:**
- [ADR-0005](ADR-0005-capability-data-structures.md) - Capability data structures and `CapHandle`
- [ADR-0007](ADR-0007-system-call-abi-and-dispatch.md) - Syscall ABI and dispatch
- [ADR-0010](ADR-0010-capability-derivation-delegation-revocation.md) - Derivation, delegation, revocation
- [CAPABILITY_SYSTEM.md](../CAPABILITY_SYSTEM.md) - Phase 0 capability design

**GitHub Issues:**
- Implementation: [#79](https://github.com/iamvirul/ferrous-kernel/issues/79)
- Follow-ups: [#78](https://github.com/iamvirul/ferrous-kernel/issues/78),
  [#83](https://github.com/iamvirul/ferrous-kernel/issues/83)

**External References:**
- Linux `errno(3)` (EBADF, EACCES, EMFILE, ENFILE, ESRCH)
- Fuchsia Zircon `zx_handle_duplicate` / `zx_object_get_info` (handle-based capability syscalls)

---

## Notes

- `sys_cap_info` on the null handle returns `EBADF`, like any other handle that names
  nothing.
- A future `sys_cap_delegate` variant may take a `Process` capability handle instead of a
  pid (§4); the number table leaves room.

---

## Status History

- 2026-12-09: Created (Status: Proposed)
- 2026-12-09: Accepted (PR #180). Implemented in:
  - `ferrous-syscall`: numbers 4–8; `ESRCH`/`EBADF`/`EACCES`/`ENFILE`/`EMFILE`;
    `decode_rights_arg`; `pack_cap_info`.
  - `ferrous-cap`: received entries, `RECEIVED_LIMIT` and `CapError::ReceiveQuotaFull`.
    Slots grow to 32 bytes, so a table is 8 KiB (48 bytes and 12 KiB since ADR-0015).
  - `kernel/src/task/registry.rs`.
  - `scheduler::{set_owner, current_owner}`, with an atomic TCB owner.
  - `kernel/src/syscall/cap.rs`.

  Validated in QEMU in debug and release builds:
  - boot checks 26.1–26.7 cover the registry, the caller taken from the scheduler, the
    quota and its recovery, the errno table, the handlers, the node pool, and the
    absence of any ambient fallback;
  - the ring-3 program, running as a registered process, passes checks 15–37: the
    derive → delegate → revoke round trip, with a derived child delegated and revoked,
    and every error case.

  Mutation tests caught every mutant tried: 6 in the pure crates, and 8 in the kernel,
  each run through a full QEMU boot. One kernel mutant, an ambient fallback to
  process 1, initially survived; check 26.7 (then 26.6) was added to catch it.

  Review fixes in the same PR:
  - `sys_cap_delegate` looks its source up before it resolves the target pid, so a
    revoked source is `EBADF` (and reclaimed) even for an unknown pid (§5).
  - ADR-0010 is amended so that `release` splices out a node with children: derive and
    self-delegation could otherwise fill the shared pool through a chain of released
    nodes.

---

## Supersedes / Superseded By

- **Extends:** ADR-0007 (new syscall numbers 4–8 and errnos). It supersedes nothing.

---

## Approval

- **Proposed by:** iamvirul on 2026-12-09
- **Accepted by:** iamvirul on 2026-12-09 (PR #180)
- **Reviewed by:** —
