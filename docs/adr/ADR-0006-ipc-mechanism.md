# ADR-0006: IPC Mechanism: Endpoints, Channels and Messages

**Status:** Accepted  
**Date:** 2026-12-22  
**Deciders:** iamvirul  
**Tags:** phase-2, ipc, endpoints, capabilities, syscalls

---

## Context

Message passing is the primary way isolated processes communicate in Ferrous. Milestone 2.4
builds it in four tasks. This ADR fixes the types for the first, 2.4.1 (#80), and the rules
the other three build on: send and receive (#81), large buffers (#82) and capabilities in
messages (#83).

The inputs disagree with each other:

| Question | `IPC_ARCHITECTURE.md` (Phase 0) | #80 | #81 / #82 |
|----------|---------------------------------|-----|-----------|
| Where does a message wait? | per-endpoint queue, 64 messages | per-endpoint ring buffer | nowhere: the sender blocks until the receiver takes it (#81) |
| Endpoint states | Unconnected, Connected, Closed | Open, Waiting, Closed | — |
| Setup | a `connect` step pairs two endpoints | a `Channel` type is a pair | — |
| Inline payload | 256 bytes | fixed-size header | small messages fit the fixed struct (#82) |

What the kernel already has:

- `ObjectRef::Endpoint(ObjectId)` and an `EndpointFactory` authority that init holds. ADR-0012
  says creating an endpoint must check that authority from this task on.
- No kernel object table yet. ADR-0005 defines how one must behave (slot generations), but
  every endpoint capability so far has been a test placeholder.
- `ferrous_sched::RunQueue`, a host-tested FIFO ring that rejects duplicates and can remove
  from the middle.
- `scheduler::block_current` and `wake`. At most 64 tasks (`MAX_TASKS`).

**Related GitHub Issues:**
- Implements design for: #80 (2.4.1 Endpoint and Channel Data Structures)
- Sets rules for: #81 (2.4.2), #82 (2.4.3), #83 (2.4.4)
- Depends on: ADR-0005, ADR-0010, ADR-0011, ADR-0012

(The issues cite `docs/IPC_DESIGN.md`. The file is `docs/IPC_ARCHITECTURE.md`.)

---

## Decision

**Decision:**
> IPC is **rendezvous**: a sender blocks until a receiver takes its message. An endpoint is
> therefore a **FIFO of blocked tasks**, not a buffer of messages. A message in transit lives
> in the fixed slot of the task that is blocked on it. A message is a 128-byte `repr(C)` value with six inline
> words, four capability slots and one buffer reference. A channel is two endpoints that
> close together. Endpoints live in a fixed, generation-checked object table.

### 1. Where a message waits

#81 requires that a sender stays blocked until its message is accepted. So a task has **at
most one message in flight**, and it cannot send another until that one is gone. The message
therefore needs one slot per *task*, not a ring per *endpoint*:

- `messages: [Message; MAX_TASKS]`, one 128-byte slot per task, 8 KiB in total.
- An endpoint queues the *task* that is blocked sending. The queue is a bounded ring, and
  the send path allocates nothing, as #80 asks.
- **The slot used is always that of the blocked task.** A sender that has to wait puts its
  message in its own slot. If a receiver is already waiting, the sender does not block, so
  the message goes into the *receiver's* slot, which is free because a blocked receiver is
  not sending. Using the sender's slot there would let its next send overwrite a message
  that the receiver has not read yet.
- **There is no "queue full".** The ring has `MAX_TASKS` entries and a blocked task occupies
  one, so it cannot overflow. Senders need no second wait list and no retry error.
- **Senders do not compete for memory.** Flooding an endpoint costs the attacker one blocked
  task per message and takes no space from other senders.

This departs from the literal wording of #80 ("message queue backed by a ring buffer"). The
messages still arrive in FIFO order from a bounded ring; the ring holds their senders.

### 2. Endpoint

```rust
pub struct Endpoint<W, const N: usize> {
    owner: u64,                 // pid of the creator
    peer: Option<ObjectId>,     // the other half of a channel
    closed: bool,
    side: Side,                 // who is queued: Senders or Receivers
    queue: RunQueue<W, N>,      // blocked tasks, oldest first
}
```

**One queue is enough.** Senders and receivers never wait at the same time: a sender that
finds a receiver waiting is matched at once, and the other way round. `side` says which kind
is queued.

**States** are computed from the fields, not stored, so they cannot disagree with them:

| State | Meaning | `send` | `receive` | `close` |
|-------|---------|--------|-----------|---------|
| `Open` | no receiver is waiting; senders may be queued | queue the sender | take the oldest sender, or become `Waiting` | → `Closed` |
| `Waiting` | one or more receivers are blocked | match the oldest receiver | queue behind them | → `Closed` |
| `Closed` | terminal | error | error | error |

The type is a pure state machine: it decides, and the kernel acts.

```rust
pub fn send(&mut self, sender: W) -> Result<Action<W>, EndpointError>;
pub fn receive(&mut self, receiver: W) -> Result<Action<W>, EndpointError>;
pub fn cancel(&mut self, task: W) -> bool;              // the task was killed or timed out
pub fn close(&mut self) -> Result<RunQueue<W, N>, EndpointError>;  // everyone to wake

pub enum Action<W> { Block, Match(W) }
```

`#81` turns `Match` into a copy and a wake-up, and `Block` into `block_current`. This task
adds no blocking syscall.

### 3. Message

```rust
#[repr(C)]
pub struct Message {
    pub label: u64,           //   0: chosen by the protocol
    pub badge: u64,           //   8: set by the kernel; senders pass 0
    pub reserved: u64,        //  16: must be 0; for the Phase 3 trace id
    pub word_count: u8,       //  24: 0..=6
    pub cap_count: u8,        //  25: 0..=4
    pub buffer_mode: u8,      //  26: 0 move, 1 copy; 0 without a buffer (padding until ADR-0014)
    pub cap_rights: [u8; 4],  //  27: rights for each of `caps` (padding until ADR-0015)
    pub _pad: u8,             //  31: must be 0
    pub words: [u64; 6],      //  32: inline data, 48 bytes
    pub caps: [u64; 4],       //  80: capability handles
    pub buffer: BufferRef,    // 112: { handle: u64, offset: u32, len: u32 }
}                             // 128 bytes, two cache lines
```

- **The layout is ABI.** Compile-time assertions pin the size and every offset.
- **`validate()` rejects, never repairs,** as in ADR-0011. An over-long count, a non-zero
  `badge`, `reserved` or padding byte, or a non-zero word or capability slot beyond its count
  is `EINVAL`. The last rule keeps a sender from leaking stale data by accident. The rules for
  `buffer_mode` and `buffer` are in ADR-0014, those for `caps` and `cap_rights` in ADR-0015.
- **`badge`** will tell a receiver who sent the message, in a way the sender cannot forge. It
  is in the layout now because adding it later would break the ABI. #83 decides its value; it
  is 0 until then. *It is the badge of the capability used
  ([ADR-0015](ADR-0015-ipc-capabilities.md)).*
- **`caps` and `buffer`** are laid out now and used later. Until #83 and #82, a send must
  reject a message with `cap_count > 0` or a non-null `buffer`, so that no program comes to
  rely on them being ignored. *Both work since ADR-0014 and ADR-0015.*
- **48 inline bytes, not 256.** Rendezvous copies every message through the kernel twice, and
  #82 gives larger payloads their own path. Most requests are an operation and a few
  arguments.

### 4. Channel

```rust
pub struct Channel { a_to_b: ObjectId, b_to_a: ObjectId }
```

- A channel is **two endpoints linked as peers**, one per direction. Side A holds `WRITE` on
  `a_to_b` and `READ` on `b_to_a`; side B holds the opposite.
- **Closing either endpoint closes both.** Otherwise a client waiting for a reply from a
  service that closed its half would block forever.
- **There is no `connect` step and no `Unconnected` state.** An endpoint works from creation.
  Many clients can send to one endpoint, which the Phase 0 pairing did not allow.
- `kernel::ipc::create_channel` creates both or neither. It has no syscall yet. #81 decides
  how `ipc_call` receives its reply, and whether user space needs channels directly.

### 5. The endpoint table

```rust
pub struct ObjectTable<T, const N: usize>;   // in ferrous-cap
// insert(T) -> ObjectId,  get / get_mut(ObjectId),  remove(ObjectId) -> T
```

- This is ADR-0005's object table: each slot has a generation that is bumped on removal, a
  stale `ObjectId` is `ObjectGone`, and a slot whose generation would wrap is retired.
- It is generic because #82's buffers need the same rules.
- The kernel holds one `IrqSpinLock` around the endpoint table and the message slots
  together. A match touches both, so one lock makes it atomic.
- **128 endpoints** system-wide. A queue entry is a 16-bit task slot, so an endpoint is about
  300 bytes and the table about 38 KiB of static memory. Nothing is allocated on the heap.
- **Lock order:** the endpoint lock is taken with no capability lock held, and released before
  the scheduler is called.

### 6. Creating and closing

| Number | Syscall | Arguments | Needs | Result |
|--------|---------|-----------|-------|--------|
| 9 | `sys_endpoint_create` | `factory` | `EndpointFactory` with `WRITE` | handle to the new endpoint |
| 10 | `sys_endpoint_close` | `handle` | `Endpoint` with `CONTROL` | `0` |

- **These are not in #80's checklist.** ADR-0012 requires the factory check from this task on,
  and an endpoint nobody can create or free would be untestable from ring 3.
- **Endpoint rights are now final** (ADR-0005 left them provisional): `READ` receives, `WRITE`
  sends, `GRANT` delegates and **`CONTROL` closes**. `CONTROL` is new for this type. Without
  it, every client that may send could also shut the service down.
- The creator receives all four rights, as a new root minted by `mint_into`. It is not a child
  of the factory capability, because a child names the same object as its parent. Revoking a
  factory stops new endpoints and leaves existing ones alone.
- **Closing removes the endpoint at once.** Its waiters are woken with an error and its slot is
  freed with a new generation. Capabilities that still name it fail on their next use.
- **The creator owns it.** When the owning process is unregistered, its endpoints are closed.
  A delegated receiver does not keep an endpoint alive, and ownership cannot be transferred.
- If the new capability does not fit in the caller's table, the endpoint is removed again.

**Errors**, in addition to ADR-0011's:

| Condition | errno |
|-----------|-------|
| the endpoint is closed or gone | `EPIPE` (32), new |
| the endpoint table is full | `ENFILE` (23), system-wide limit |

A task that was blocked when an endpoint closed and one that arrives a moment later get the
same `EPIPE`, so callers do not have to handle a race.

### 7. Rules for the tasks that follow

[ADR-0013](ADR-0013-synchronous-send-receive-call.md) describes how #81 met its two.

- **#81: a wake-up must not be lost.** `scheduler::wake` fails if the task has not blocked yet.
  Between queueing a task and blocking it, nobody else may run. Inside a syscall that already
  holds on one CPU, because interrupts are off from entry until the switch. Kernel tasks that
  run with interrupts on do not get that for free, and SMP will not. #81 must state how it
  guarantees it, and its test harness uses kernel tasks.
- **#81: a killed or timed-out task must be cancelled** (`Endpoint::cancel`) before its slot is
  reused. Otherwise a later match would wake a stranger.
- **#83: message capabilities** are resolved while the sender is still blocked, so its table is
  alive. A capability revoked in the meantime must fail the transfer, not vanish silently.
  *([ADR-0015](ADR-0015-ipc-capabilities.md) resolves them when the message is sent, and delivers one
  that was revoked since: its first use fails.)*

---

## Rationale

**Key Factors:**
- **The memory follows the tasks.** Only a blocked task needs a message slot. With
  per-endpoint rings, 128 endpoints of 64 messages would reserve 1 MiB, a quarter of the
  kernel heap, to hold at most 64 messages that can exist.
- **Fewer states mean fewer races.** One queue, no full condition, no connect step and a
  computed state leave little to get out of step.
- **The ABI is laid out once.** Message fields that later tasks need are placed now and
  refused until they work.

**Alignment with Charter Principles:**
- *Simplicity*: reuses the scheduler's ring, one lock, no allocation.
- *No ambient authority*: creating needs `EndpointFactory`, every other operation names an
  endpoint capability.
- *Fail fast, fail visibly*: malformed messages and unsupported fields are errors.
- *Correctness first*: the state machines are pure and host-tested.

---

## Alternatives Considered

### Alternative 1: A message ring in every endpoint (#80 as written)

**Pros:**
- Matches the issue and the Phase 0 document. Leaves room for asynchronous sends.

**Cons:**
- Under rendezvous the ring can never hold more messages than there are blocked senders, so
  nearly all of it is unused.
- About 8 KiB per endpoint, too large for a kernel stack or a static table, so creating one
  needs a fallible heap allocation built in place.

**Why Not Chosen:** It pays for buffering that #81 rules out. If asynchronous sends are added
later, a buffered endpoint can be a separate object kind.

---

### Alternative 2: Buffered sends that block only when full

**Pros:**
- Bursts do not block the sender.

**Cons:**
- It contradicts #81.
- The kernel holds data for senders that may be gone, and one client can fill the queue for
  all others.

**Why Not Chosen:** Rendezvous is the simpler model and #81 chooses it explicitly.

---

### Alternative 3: Connected endpoint pairs only (Phase 0)

**Pros:**
- Every endpoint has exactly one peer, so the sender's identity is implicit.

**Cons:**
- A service needs one endpoint per client and a way to wait on all of them.
- Adds a state, a syscall and an error (`NotConnected`).

**Why Not Chosen:** Badges (#83) identify senders without it. A channel still gives a private
pair when one is wanted.

---

### Alternative 4: Message slots inside the TCB

**Pros:**
- The message sits with the task that owns it.

**Cons:**
- TCBs are shared through raw pointers and atomics. Writing 128 bytes there needs new `unsafe`
  code and its own synchronization.

**Why Not Chosen:** An array under the IPC lock gives the same ownership with no `unsafe`.

---

### Alternative 5: Any holder of `WRITE` or `READ` may close

**Pros:**
- No new right.

**Cons:**
- Any client could shut down a shared service.

**Why Not Chosen:** Closing affects everyone, so it needs its own right.

---

## Consequences

### Positive

- IPC uses a fixed 46 KiB or so, whatever user space does.
- `EndpointFactory` stops being a capability that nothing checks.
- `ferrous-cap` gains the object table that ADR-0005 described and #82 needs.

### Negative

- A sender always blocks. Asynchronous patterns need a second task.
- The message layout is ABI from its first version.
- Endpoint capabilities can outlive their endpoint, and occupy table slots until removed.

### Risks

- **A blocked sender can wait forever** if no one receives. *Mitigation:* closing wakes every
  waiter, and owner exit closes. Timeouts are left to #81.
- **One holder of `EndpointFactory` can use all 128 endpoints.** *Mitigation:* only init has
  it, and it chooses whom to trust. Per-process quotas come with resource groups (Phase 4).
- **Two processes sending to each other deadlock.** *Mitigation:* inherent to rendezvous. #81's
  `ipc_call` and channels give the request/reply shape that avoids it.

### Implementation Notes

- New crate `lib/ipc` (`ferrous-ipc`): `Message`, `Endpoint`, `Channel`, `EndpointError`. It
  depends on `ferrous-cap` for `ObjectId` and on `ferrous-sched` for the ring.
- `ferrous-cap`: `ObjectTable`, and `CONTROL` valid for endpoints.
- `kernel/src/ipc/`: the static state, creation, closing and owner cleanup.
- `ferrous-syscall`: numbers 9 and 10, and `EPIPE`.

---

## Safety and Security Considerations

**Unsafe Code:**
- None planned. `Message` holds only integers, so every bit pattern is a valid value; #81
  copies it with the existing user-memory checks and then validates it.

**Security Implications:**
- The threat model is a process that controls its message contents and syscall arguments.
- It cannot name an endpoint it was not given, close one without `CONTROL`, set its own badge,
  or use memory belonging to other senders.
- A stale capability cannot reach a new endpoint in a reused slot, because generations differ.
- Endpoint ids stay in the kernel. Trace events carry them, syscalls never return them.

---

## Performance Considerations

- Matching is O(1). Queueing and `cancel` scan the endpoint's queue, at most 64 entries;
  the scan while queueing rejects a task that is already there.
- Creating scans at most 128 table slots, as does closing a dead owner's endpoints.
- A message is copied twice: from the sender into a slot, and from the slot to the receiver.

---

## Dependencies

**Depends on:** ADR-0004, ADR-0005, ADR-0010, ADR-0011, ADR-0012.

**Extends:** ADR-0005 (endpoint rights are final) and ADR-0011 (syscalls 9–10, `EPIPE`).

**Blocks:** #81, #82, #83.

---

## Implementation Plan

- [x] `ferrous-cap`: `ObjectTable` with generation, reuse, retirement and exhaustion tests;
  `CONTROL` for endpoints.
- [x] `ferrous-ipc`: `Message` with layout assertions and validation tests; `Endpoint` with
  tests for every state and transition; `Channel`.
- [x] `ferrous-syscall`: the two numbers and `EPIPE`.
- [x] `kernel/src/ipc/`: state, `create_endpoint`, `create_channel`, `close`, and closing on
  unregister, with trace events.
- [x] Boot self-test (next free step): creation needs the factory; closing needs `CONTROL`; a
  stale capability gets `EPIPE` after its slot is reused; closing one half of a channel closes
  the other; a failed creation leaves no endpoint; unregistering the owner frees everything.
- [x] Ring-3 test program: create, delegate send-only, fail to close through it, close, and
  get `EPIPE` afterwards.
- [x] Docs: `IPC_ARCHITECTURE.md`, ADR-0007's number table, ARCHITECTURE, ROADMAP, CHANGELOG.

---

## References

**Project Documents:**
- [IPC_ARCHITECTURE.md](../IPC_ARCHITECTURE.md) - Phase 0 IPC design (partly superseded)
- [ADR-0004](ADR-0004-scheduler-algorithm.md) - Run queue, blocking and waking
- [ADR-0005](ADR-0005-capability-data-structures.md) - Object ids and rights
- [ADR-0011](ADR-0011-capability-syscalls-and-process-registry.md) - Capability syscalls and errnos
- [ADR-0012](ADR-0012-initial-capability-space.md) - `EndpointFactory`

**GitHub Issues:**
- Implementation: [#80](https://github.com/iamvirul/ferrous-kernel/issues/80)
- Follow-ups: [#81](https://github.com/iamvirul/ferrous-kernel/issues/81),
  [#82](https://github.com/iamvirul/ferrous-kernel/issues/82),
  [#83](https://github.com/iamvirul/ferrous-kernel/issues/83)

**External References:**
- Liedtke, "Improving IPC by Kernel Design" (1993), on synchronous IPC
- seL4 Reference Manual, "Message Passing (IPC)" (endpoints as queues of threads, badges)

---

## Notes

- **Out of scope:**
  - blocking syscalls, `ipc_call` and timeouts (#81);
  - buffers and shared pages (#82);
  - badges and capability transfer (#83);
  - causality tracking (Phase 3), for which `reserved` is held.

---

## Status History

- 2026-12-22: Created (Status: Proposed)
- 2026-12-22: Accepted (PR #185). Phase 2.4.1 is implemented in:
  - `ferrous-cap`: `ObjectTable`, and `CONTROL` for endpoints;
  - `ferrous-ipc`: `Message`, `Endpoint` and `Channel`;
  - `kernel/src/ipc/`: the endpoint table, creation, closing and owner cleanup;
  - `kernel/src/syscall/ipc.rs`: `sys_endpoint_create` and `sys_endpoint_close`.

  The per-task message slots (§1) are left to #81, the first code to use them.
  Validated in QEMU in debug and release builds by boot checks 28.1–28.5, which wake two
  tasks blocked on a channel, and by ring-3 checks 46–53. All 30 mutants tried are caught.

---

## Supersedes / Superseded By

- **Supersedes in part:** [IPC_ARCHITECTURE.md](../IPC_ARCHITECTURE.md): the per-endpoint
  message queue, the endpoint states, the `connect` operation and the 256-byte inline payload.

---

## Approval

- **Proposed by:** iamvirul on 2026-12-22
- **Accepted by:** iamvirul on 2026-12-22 (PR #185)
- **Reviewed by:** —
