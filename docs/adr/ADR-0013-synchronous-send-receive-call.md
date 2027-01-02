# ADR-0013: Synchronous Send, Receive and Call

**Status:** Accepted  
**Date:** 2026-12-22  
**Deciders:** iamvirul  
**Tags:** phase-2, ipc, scheduler, syscalls

---

## Context

Phase 2.4.2 (#81) makes endpoints usable: blocking send, blocking receive, and call, which
sends a request and waits for the answer in one syscall. ADR-0006 fixed the types and the
rendezvous model, and left four things to this task:

1. how a wake-up is kept from being lost;
2. how a woken task learns what happened to it;
3. how `ipc_call` gets its reply;
4. the syscalls themselves, including the first copy *into* user memory.

Two facts about the current kernel shape the answers.

**A wake-up can be lost.** `scheduler::wake` fails if its target is not `Blocked` yet. A task
that queues itself on an endpoint and is preempted before it blocks can be matched and woken in
between. The wake fails, and the task then blocks for good. `schedule()` asserts that no
interrupt scope is open, so a caller cannot protect the gap itself.

**A ring-3 task cannot survive being switched out.** The harness loads the ring-3 program's page
tables with `AddressSpace::switch_to`, but the task's TCB keeps the kernel root it was created
with. `switch_to` loads the root from the TCB when the task resumes, so the program would come
back with its memory unmapped. Nothing has triggered this, because no other task has been
runnable while ring 3 ran. Blocking IPC makes it certain.

**Related GitHub Issues:**
- Implements design for: #81 (2.4.2 Synchronous Send/Receive)
- Depends on: ADR-0004, ADR-0006 (#80), ADR-0008, ADR-0011
- Feeds: #82 (2.4.3), #83 (2.4.4), #85 (2.5.2), #86 (2.5.3)

---

## Decision

**Decision:**
> Queueing on an endpoint and blocking happen in **one interrupt-disabled scope** that is
> handed to the scheduler, so no wake can fall between them. Each task has a **slot** that
> holds its message while it waits and its outcome when it is woken. `ipc_call` leaves the
> caller blocked until the server uses a **one-shot reply right**, which the kernel records on
> the server's task when it receives the call.

### 1. Blocking without losing a wake-up

```rust
pub fn block_current_with(scope: InterruptGuard);   // in the scheduler
```

The caller disables interrupts, takes the IPC lock, queues itself, drops the lock, and passes
the **guard** to `block_current_with`. The scheduler uses that same guard as the switch guard.

- Interrupts are off from before the task is queued until it has switched away. On one CPU
  nothing else runs in that window, so every task found on a queue is already `Blocked`.
- Taking the guard by value makes misuse hard: it cannot be called without an interrupt scope,
  and the depth-1 assertion of `switch_to` (ADR-0008) still catches a lock left held.
- `wake` failing on a queued task is now a kernel bug, so IPC code asserts instead of logging.
- **This holds on one CPU only.** With SMP, another CPU could match the task after the lock is
  dropped and before it is off its CPU. The SMP scheduler (Phase 3) has to replace this, for
  example with a wake token checked before blocking.

### 2. Task slots

One slot per task, under the same lock as the endpoint table (ADR-0006 §5):

```rust
enum Slot {
    Idle,
    Sending { message: Message, wants_reply: bool },  // queued on an endpoint
    Receiving,                                        // queued on an endpoint
    AwaitingReply,                                    // its call was received
    Done(Result<Message, Closed>),                    // woken: what happened
}
```

plus, per task, `owes: Option<TaskSlot>`: the caller this task has to answer (§3).

- Whoever completes a wait writes `Done` **before** waking the task. The woken task takes the
  outcome and returns to `Idle`. A task that wakes without an outcome is a kernel bug and
  panics; it is not retried silently.
- The transitions are a pure type in `ferrous-ipc`, `Exchange<N>`, so every one can be tested on
  the host. The kernel adds the locking, blocking and waking.

| Event | Effect |
|-------|--------|
| `send`, a receiver waits | the receiver is `Done(message)` and woken; the sender goes on |
| `send`, nobody waits | the sender is `Sending` and blocks |
| `receive`, a sender waits | take its message; the sender is `Done` and woken |
| `receive`, a *caller* waits | take its message; the caller becomes `AwaitingReply` and stays blocked; the receiver `owes` it |
| `receive`, nobody waits | the receiver is `Receiving` and blocks |
| `reply` | the caller is `Done(message)` and woken; the debt is cleared |
| endpoint closed | every queued task is `Done(Closed)` and woken |

### 3. Call and reply

`ipc_call(endpoint, message)` sends and then waits for one reply. The caller needs only `WRITE`
on the endpoint: it has no reply endpoint, and passes none.

- When a task receives a call, the kernel records the caller in that task's `owes`. That is a
  **one-shot right to answer**: `ipc_reply(message)` uses it up.
- `ipc_reply` never blocks, because the caller is already waiting. Without a caller to answer
  it fails with `ESRCH`.
- **It takes no handle.** The authority came with the call, can be used once, and reaches only
  the task that asked. This is the one IPC operation that does not name a capability.
- **A server that never answers is not left holding its client.** If a task that owes a reply
  receives again, the unanswered caller is woken with `EPIPE`. The same happens if the task
  exits. The caller learns that no answer will come, which it could not find out by waiting.
  Only a receive that passes its checks counts: one refused for a bad handle or pointer leaves
  the debt in place.
- A task that owes a reply may itself send and call, so a server can consult another service
  before it answers.
- **One debt per task.** A server that wants to answer later or out of order needs one task per
  open request. Reply rights that can be stored and passed on would be a capability type of
  their own; #83 can add one if a service needs it.
- Closing an endpoint does not cancel calls that were already received. Their server still owes
  the answer.

Between the send and the wait there is no gap: when a receiver is already waiting, the caller
becomes `AwaitingReply` under the same lock that hands its message over. A fast server cannot
reply too early.

### 4. Syscalls

| Number | Syscall | Arguments | Needs |
|--------|---------|-----------|-------|
| 11 | `sys_ipc_send` | `endpoint, message: *const` | `WRITE` |
| 12 | `sys_ipc_receive` | `endpoint, buffer: *mut` | `READ` |
| 13 | `sys_ipc_call` | `endpoint, message: *const, reply: *mut` | `WRITE` |
| 14 | `sys_ipc_reply` | `message: *const` | a pending call (§3) |

*Since [ADR-0014](ADR-0014-message-buffers.md), receive and call take a last argument `flags`, and
messages may carry a buffer. Since [ADR-0015](ADR-0015-ipc-capabilities.md), they may also carry
capabilities. Since [ADR-0019](ADR-0019-services-and-timeouts.md), all three can have a time limit, and
`sys_ipc_send` takes `flags` too.*

All return `0` on success. Pointers name one 128-byte `Message` (ADR-0006 §3), with no
alignment requirement.

**Order of checks:** the handle and its rights, then the pointers, then the message. A caller
without authority learns nothing about its other arguments (as in ADR-0012).

| Condition | errno |
|-----------|-------|
| not a live capability; wrong type or missing right | `EBADF`; `EACCES` |
| the message cannot be read, or the output buffer cannot be written | `EFAULT` |
| malformed message, including counts beyond the fixed arrays | `EINVAL` |
| `cap_count > 0` or a buffer reference, until #83 and #82 | `EINVAL` |
| the endpoint is or becomes closed; no reply will come | `EPIPE` |
| `ipc_reply` with no caller waiting | `ESRCH` |

- **The output buffer is checked before anything is taken or blocked on.** Otherwise a bad
  pointer would consume a message and lose it. It is checked again when the message is copied
  out, because the task may have slept in between. If that second check fails, the receiver gets
  `EFAULT` and the message is lost, although its sender was told it arrived. Nothing can unmap a
  waiting task's memory today; a future unmap syscall has to consider it.
- **Capabilities are checked when the syscall starts,** as everywhere (ADR-0005 §7). Revoking one
  while its holder is blocked does not wake the holder; #83 decides what happens to messages in
  flight. *Since [ADR-0015](ADR-0015-ipc-capabilities.md), a task that is queued with a revoked
  capability is woken with `EBADF`. A call that was received is still answered.*
- **`copy_to_user` is new.** It mirrors `copy_from_user`, and its page walk also requires
  `WRITABLE` at every level. The kernel writes on the user's behalf, so a read-only user page
  must be `EFAULT` whatever the kernel's own access would allow.
- **`Message` converts to and from bytes in safe code.** No reference to user memory is ever made.

### 5. A task's address space follows it

```rust
pub fn adopt_address_space(root: u64);   // in the scheduler
```

- It sets the running task's root and loads CR3 **together**, with interrupts off. The TCB field
  becomes atomic, as `owner_pid` already is.
- The boot harness uses it for the ring-3 program instead of `AddressSpace::switch_to`.
- `switch_to` gains an assertion that the outgoing task's root equals the active CR3, so changing
  one without the other fails at once instead of at some later switch.
- The comment in `copy_from_user` that the syscall path never changes CR3 is no longer true.
  What it relies on still is: a blocked task resumes with its own CR3, and no mapping changes
  between a check and its copy, because interrupts are off for both.

### 6. Ending a task

`ipc::release_task(task)` must run before a task ends: it takes the task off any queue, clears
its slot, and fails the caller it still owes. Kernel tasks and `sys_exit` call it on the way
out. Killing a *blocked* task does not exist yet; #85 must also clear any debt that names it.

### 7. What is left out

- **Timeouts.** *(Added by [ADR-0019](ADR-0019-services-and-timeouts.md) §1.)* #81 does not ask for them, and nothing yet needs one: the abandoned-call rule
  covers a server that moves on, and closing covers one that goes away. A server that simply
  hangs still hangs its clients. `Endpoint::cancel` and the scheduler's sleep queue are the
  parts a timeout needs.
- **Non-blocking variants** and a combined reply-and-receive.
- **Direct hand-off.** A woken task goes to the back of the run queue. Switching straight to it
  would save latency but bypass the round-robin policy (ADR-0004).
- **A channel syscall.** `ipc_call` covers request and reply over one endpoint, so channels stay
  kernel-only until something needs both directions at once.

---

## Rationale

**Key Factors:**
- **The lost wake-up is made impossible, not handled.** A token or a retry would work too, but
  every waiter would then need a loop and a way to tell a real wake from a stale one.
- **One endpoint serves any number of clients.** The reply finds its way without the server
  holding a capability to each client.
- **Every wait ends with a stated outcome.** A task never has to infer why it is running again.

**Alignment with Charter Principles:**
- *Correctness first*: the state machine is pure and host-tested; impossible states panic.
- *Simplicity*: no new object kind, no allocation, one lock.
- *Fail fast, fail visibly*: abandoned callers get an error, and a CR3 mismatch asserts.

---

## Alternatives Considered

### Alternative 1: A wake token per task

**Description:** `wake` on a task that has not blocked sets a flag, and the next block returns
at once.

**Pros:**
- Also correct with SMP.

**Cons:**
- A token can outlive its reason, so every wait must loop and re-check.

**Why Not Chosen:** The scheduler is single-CPU by design today (ADR-0004), where one
interrupt-disabled scope is exact. This is the likely SMP replacement.

---

### Alternative 2: `ipc_call` with a separate reply endpoint

**Description:** The caller passes a second handle to receive on, such as its half of a channel.

**Pros:**
- No new kernel state, and `reply` is an ordinary send.

**Cons:**
- The server needs a capability to each client's reply endpoint, which needs #83.
- Send and receive are two steps, so a fast server could reply before the client waits.
- #81 specifies `ipc_call(endpoint, msg)` with one capability.

**Why Not Chosen:** It makes the common case depend on a later task.

---

### Alternative 3: Reply capabilities

**Description:** Each received call puts a one-shot reply capability in the server's table.

**Pros:**
- Every operation names a capability. Replies can be deferred, reordered and delegated.

**Cons:**
- A mint, a derivation node and a table slot for every call, any of which can fail and leave the
  server unable to receive.

**Why Not Chosen:** Too costly for the main path, for flexibility nothing needs yet. It can be
added beside the implicit right.

---

### Alternative 4: Refuse to receive while a reply is owed

**Pros:**
- The server's bug surfaces in the server.

**Cons:**
- A server that ignores the error loops without ever receiving, and its client still waits.

**Why Not Chosen:** Waking the client is the outcome that lets the system move on.

---

## Consequences

### Positive

- Two processes can exchange messages, which is the core of milestone 2.4.
- Ring-3 tasks can be switched out safely, which #86 needs in any case.
- Waiting needs no retry loop in any caller.

### Negative

- The no-lost-wake guarantee is tied to a single CPU and must be redone for SMP.
- One outstanding reply per task limits how a server can be written.
- `ipc_reply` is an exception to "every operation names a capability".

### Risks

- **A hung server hangs its callers.** *Mitigation:* accepted for Phase 2 (§7). Killing the server
  releases them through §6 once #85 exists.
- **Tasks calling each other in a cycle deadlock.** *Mitigation:* inherent to synchronous calls;
  documented for service authors.
- **A forgotten `release_task` leaves a caller blocked.** *Mitigation:* the exit paths are few and
  call it, and the boot test covers a server that exits while owing.

### Implementation Notes

- `ferrous-ipc`: `Exchange`, and `Message::{from_bytes, to_bytes}`.
- `kernel/src/ipc/`: `send`, `receive`, `call`, `reply`, `release_task`.
- `kernel/src/sched/`: `block_current_with`, `adopt_address_space`, the CR3 assertion.
- `kernel/src/syscall/`: numbers 11–14 and `copy_to_user`.

---

## Safety and Security Considerations

**Unsafe Code:**
- `copy_to_user`: one copy, after a walk that proves every page present, user-accessible and
  writable at all levels. Same structure and preconditions as `copy_from_user`.
- `adopt_address_space`: loads CR3, with the same contract as `load_page_table_root`.

**Security Implications:**
- A reply can reach only the task whose call was received, once.
- A receiver gets the sender's 128 bytes and nothing from the kernel or from an earlier message,
  because `take` empties the slot. `badge` stays 0 until #83.
- A process cannot make the kernel write outside its own writable memory.

---

## Performance Considerations

- A message is copied twice. Each operation takes the IPC lock once, and once more to collect the
  outcome after blocking.
- A call costs two context switches when the server is waiting: to it and back.
- Slots take about 144 bytes per task, 9 KiB in total.

---

## Dependencies

**Depends on:** ADR-0004, ADR-0006, ADR-0008, ADR-0011.

**Extends:** ADR-0004 (`block_current_with`), ADR-0007 (numbers 11–14).

**Blocks:** #82, #83, #86.

---

## Implementation Plan

- [x] `ferrous-ipc`: `Exchange` with a test for every transition above, including nested calls,
  abandonment and closing in each state; message bytes round trip.
- [x] Scheduler: `block_current_with`, `adopt_address_space`, the CR3 assertion.
- [x] `kernel::ipc` operations, and `close` completing waiters with `Closed`.
- [x] `copy_to_user` and the four syscalls.
- [x] Boot self-test (next free step), with kernel tasks and the timer running:
  - send first and receive first; several senders served in order;
  - call and reply, a nested call, and a server that receives again or exits while owing;
  - closing while tasks are blocked sending, receiving and calling;
  - thousands of rounds under preemption;
  - a timer interrupt made to be pending between queueing and blocking (§1), because chance
    almost never hits that window.
- [x] Ring-3 test program: calls a kernel echo server, so it is switched out and resumed; sends
  with bad pointers, a read-only output buffer, a malformed message and missing rights.
- [x] Docs: `IPC_ARCHITECTURE.md`, ADR-0007's number table, ARCHITECTURE, ROADMAP, CHANGELOG.

---

## References

**Project Documents:**
- [ADR-0004](ADR-0004-scheduler-algorithm.md) - Scheduler, blocking and waking
- [ADR-0006](ADR-0006-ipc-mechanism.md) - Endpoints, messages and the rendezvous model
- [ADR-0008](ADR-0008-context-switch-mechanism.md) - The switch guard and page-table roots
- [ADR-0011](ADR-0011-capability-syscalls-and-process-registry.md) - Handles and errnos
- [IPC_ARCHITECTURE.md](../IPC_ARCHITECTURE.md) - Phase 0 IPC design

**GitHub Issues:**
- Implementation: [#81](https://github.com/iamvirul/ferrous-kernel/issues/81)
- Follow-ups: [#82](https://github.com/iamvirul/ferrous-kernel/issues/82),
  [#83](https://github.com/iamvirul/ferrous-kernel/issues/83),
  [#85](https://github.com/iamvirul/ferrous-kernel/issues/85)

**External References:**
- Liedtke, "Improving IPC by Kernel Design" (1993), on call and reply as one operation
- seL4 Reference Manual, on `Call`, `Reply` and implicit reply authority

---

## Notes

- "Message too large", which #81 lists as an error case, cannot happen as such: the size is
  fixed. A count beyond the arrays is `EINVAL`.

---

## Status History

- 2026-12-22: Created (Status: Proposed)
- 2026-12-22: Accepted (PR #187). Implemented in:
  - `ferrous-ipc`: `Exchange`, and `Message::{from_bytes, to_bytes}`;
  - `kernel/src/ipc/`: `send`, `receive`, `call`, `reply`;
  - `kernel/src/sched/`: `block_current_with`, `adopt_address_space`, the CR3 assertion;
  - `kernel/src/syscall/`: numbers 11–14 and `copy_to_user`.

  *As built,* §6's `release_task` is `ipc::release_current`. `exit_current` calls it, so no
  kernel task can forget to, and `sys_exit` now ends in `exit_current` as well. It takes nothing
  off a queue, because a task that is running to its end cannot be on one.

  `sys_exit` used to halt the CPU, so a released caller could not have run. It now unregisters
  the process, which closes its endpoints, ends its task and lets the scheduler go on.
  Reporting the exit to a parent and reaping the task remain #85.

  Validated in QEMU in debug and release builds by boot checks 29.1–29.6 and ring-3 checks
  54–70, the last of which exits while owing a reply (18.3). All 34 mutants tried are caught. One that reopens the window of §1 survived 3000
  calls; check 29.6 was added to force the timing, and catches it on every boot.

---

## Supersedes / Superseded By

- Supersedes nothing. It answers the points ADR-0006 left to #81.

---

## Approval

- **Proposed by:** iamvirul on 2026-12-22
- **Accepted by:** iamvirul on 2026-12-22 (PR #187)
- **Reviewed by:** —
