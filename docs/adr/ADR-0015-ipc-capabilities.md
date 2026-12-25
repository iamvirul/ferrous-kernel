# ADR-0015: Capabilities in Messages and Endpoint Badges

**Status:** Accepted  
**Date:** 2026-12-25  
**Deciders:** iamvirul  
**Tags:** phase-2, ipc, capabilities, security, syscalls

---

## Context

Phase 2.4.4 (#83) joins IPC and capabilities: messages carry capabilities, a receiver can tell its
clients apart, and revocation reaches tasks that are blocked in IPC.

What the kernel has today:

- `Message::caps`, up to four handles, laid out by ADR-0006. A message with `cap_count > 0` is
  refused.
- `Message::badge`, set by the kernel and always 0. ADR-0006 left its value to #83.
- Endpoint capabilities with `READ` (receive), `WRITE` (send), `GRANT` and `CONTROL` (close). #83's
  "separate Send and Receive bits" exist, and `sys_cap_derive` makes a send-only copy.
- `delegate`, which adds a child to another process's table. It needs `GRANT`, and a table holds at
  most 128 received capabilities (ADR-0011 §4).

What is missing or unsettled:

- **A server cannot tell who sent a message.**
- **#83 says "moved/copied"** without choosing, and its `cap_derive_endpoint(src_cap, rights_mask)`
  has no place for a badge.
- **`caps` has no room for rights.** `GRANT` is needed to send a capability, so without a mask every
  receiver would also get `GRANT`.
- **A sender may be gone before its message is looked at.** If the receiver was already waiting, a
  plain send does not block. The sender can revoke, remove or exit before the receiver runs. ADR-0006
  §7 assumed that it would still be blocked.
- **Revocation does not reach blocked tasks.** A capability is checked when the syscall starts. A task
  that is waiting to receive when its capability is revoked still gets the next message. ADR-0013 §4
  left this to #83.

**Related GitHub Issues:**
- Implements design for: #83 (2.4.4 IPC Capability Integration)
- Depends on: ADR-0006, ADR-0010, ADR-0011, ADR-0013, ADR-0014
- Feeds: #84 (2.5.1), #86 (2.5.3)

---

## Decision

**Decision:**
> A message can carry up to four capabilities. Each is **copied** as a child of the sender's, with
> rights the sender chooses, and is **held by the message** from the moment it is sent. An endpoint
> capability can have a **badge**, set once by someone who may receive from that endpoint, and the
> kernel stamps it on every message sent with it. Revoking an endpoint capability also **ends the wait
> of any task that is queued with it**.

### 1. Badges

A badge is a non-zero 64-bit number stored in an endpoint capability. 0 means that it has none.

- **The kernel copies it into `Message::badge`** on every send and call. The sender still has to pass
  0, and cannot influence or read the value.
- **Only a holder of `READ` can set one**, through `sys_cap_derive_endpoint` (§5). Badges are for
  whoever receives, so only a receiver may hand them out. Otherwise a client with an unbadged
  send-only capability could name itself after another client.
- **It can be set only once.** A capability with a badge cannot be given a different one.
- **Every copy inherits it,** whether made by `sys_cap_derive`, `sys_cap_delegate` or a message. A
  client that passes its access on is answerable for what is done with it.
- **It names a capability, not a process.** The server chooses the number, for example an index into
  its own client table, and can give one process two badges for two roles.
- **Badge 0 means "not identified".** A server that needs to know its clients gives out badged
  capabilities only, and refuses 0.
- Replies have badge 0. A caller already knows whom it called.

#83 describes a badge "stamped by the kernel on delegation". Here, it is chosen when the capability is
derived and stamped when a message is sent. What #83 asks for holds: the receiver learns who sent the
message, and the sender cannot forge it.

### 2. What the sender writes

One padding byte per capability becomes its rights. The message stays 128 bytes:

```rust
    pub buffer_mode: u8,      //  26
    pub cap_rights: [u8; 4],  //  27: rights for each capability in `caps`
    pub _pad: u8,             //  31: must be 0
```

- `caps[i]` is a handle of the sender, and `cap_rights[i]` the rights the receiver shall have.
- The rules are those of `sys_cap_delegate`: the handle needs `GRANT`, and the rights must be a subset
  of its own. The receiver gets `GRANT` only if the sender asks for it.
- **Always a copy, never a move.** A sender that wants to give a capability away removes its own
  afterwards. The receiver's copy survives that (ADR-0010 §1). Until then the sender can revoke it.
- What must not travel has no `GRANT`, so it needs no special case: a process's own capability
  (ADR-0012) and message buffers (ADR-0014).
- `cap_rights` beyond `cap_count` must be 0, like the other unused fields. Messages without
  capabilities look as they do today.

### 3. In transit

1. **On send,** the kernel looks up every capability and creates its child in the derivation tree. The
   child belongs to the message, not to a table. If one fails, the others are released, the sender
   gets the error, and nothing is sent.
2. **While it waits,** the capability stands on its own. The sender may remove its handle or exit. If
   it, or anyone above it, *revokes*, the child dies with the rest of the subtree.
3. **On receipt,** the receiver stores the capabilities in its own table, as received entries that
   count against its quota. The message then shows its new handles, and `cap_rights` what it got.
4. **If the message is not received,** the children are released. The sender's own handles were never
   touched.

This amends an invariant of ADR-0010: every live node is held by a table slot *or by a message in
transit*. There are at most 64 tasks × 4 = 256 of the latter.

**A capability revoked in transit is delivered anyway,** and its first use fails with `EBADF`. That is
what a receiver sees if the revocation comes a moment later, so there is no race to handle. ADR-0006
§7 asked that such a transfer must not "vanish silently". It does not: the handle is there and says
so when used.

**The kernel holds each of these capabilities in exactly one place.** The message in the exchange
becomes a non-`Copy` type that contains them. A send that fails or is cancelled hands the same value
back to the sender, so the compiler rules out storing or releasing one twice.

### 4. Receiving

**A receiver must ask for capabilities,** as it does for buffers: bit 1 of `flags` on
`sys_ipc_receive` and `sys_ipc_call`. Without it, they are released, and the message shows none
(`cap_count` is 0). Otherwise any client could fill the quota of a server that never looks at `caps`.

- **All or nothing, of what the receiver accepts.** If its table or quota has no room for all of the
  capabilities, none is stored, the message is lost and the receiver gets `EMFILE`. A receiver that
  accepts both (bits 0 and 1) gets the capabilities and the buffer, or an error and neither. If the
  message was a call, the reply is still owed. These are the rules of ADR-0014 §4.
- **A dead capability needs no room.** If the table is full, storing one capability first clears revoked
  ones, as always (ADR-0010 §4). That can include one from the same message that was revoked on the
  way (§3). The receiver cannot tell: its handle is `EBADF` either way, and never names the capability
  that took the slot. Losing the message instead would let a revocation cost the receiver a message it
  has room for.
- The message pointer is checked again before anything is stored, so a receiver never holds a
  capability whose handle it was not told.
- This closes the gap ADR-0011 §4 left open: a process now learns which capabilities it received.
- **Kernel tasks without a process** can neither send nor accept capabilities, as with buffers.

### 5. Syscalls

| Number | Syscall | Arguments | Result |
|--------|---------|-----------|--------|
| 18 | `sys_cap_derive_endpoint` | `endpoint, rights, badge` | handle |

It is `sys_cap_derive` for endpoints, plus the badge. The source must be an endpoint capability with
`READ` and without a badge.

| Condition | errno |
|-----------|-------|
| a handle, also one in `caps`, is not a live capability | `EBADF` |
| a capability in `caps` lacks `GRANT`, or more rights were asked for than it has | `EACCES` |
| `sys_cap_derive_endpoint`: not an endpoint, no `READ`, already badged, or more rights than the source | `EACCES` |
| unknown rights bits or flags, badge 0, or unused fields that are not 0 | `EINVAL` |
| no room in the receiver's table or quota (to the receiver); no room for a derived capability | `EMFILE` |
| the derivation tree is full | `ENFILE` |
| the capability used for this send, receive or call was revoked while waiting (§6) | `EBADF` |

### 6. Revocation

After `sys_cap_revoke`, the next operation of every affected holder fails with `EBADF`, as before.
The endpoint stays open for everyone else. In addition:

- **Every task that is queued with a revoked capability is taken off the queue and gets `EBADF`.** Its
  message is not delivered, and the buffer and capabilities in it go back or are released, as if the
  endpoint had closed.
- For a receiver, this closes a real hole: it could otherwise take one more message after losing the
  right to.
- **A message that was already received is finished.** Its call can still be answered, because the
  right to answer came with the call (ADR-0013 §3), and its sender still gets the answer.

That is how this design reads #83's "in-flight messages are drained": what was received is completed,
and what was not is withdrawn.

For this, each queued task records its endpoint and the derivation node of the capability it used.
After a revocation, the kernel checks at most 64 of them. Revoking and checking happen in one
interrupt-disabled scope, so no message can be exchanged in between.

---

## Rationale

**Key Factors:**
- **Holding capabilities in the message removes the timing question.** It no longer matters whether
  the sender still exists when the receiver runs, and the derivation tree already makes revocation
  reach them.
- **A badge chosen by the server is useful at once.** It can index a table. A number chosen by the
  kernel would first have to be matched to a client some other way.
- **Copying is enough.** Moving is copying and then removing, and both exist.
- **One rule for everything a message carries:** the receiver opts in, all or nothing, and the loss of
  a message is reported to the receiver.

**Alignment with Charter Principles:**
- *No ambient authority*: a badge says which capability was used, not who the process is.
- *Revocation is always possible*: now also for a task that is already waiting.
- *Simplicity*: no new object types, one new syscall.

---

## Alternatives Considered

### Alternative 1: The sender's process id as badge

**Pros:**
- No new syscall and no change to capabilities.

**Cons:**
- Decisions would rest on who a process is, not on what it holds. That is ambient authority.
- A client that passes its access on would appear as a stranger, and one process could not have two
  roles.

**Why Not Chosen:** Conflicts with the capability model.

---

### Alternative 2: The kernel picks a unique badge on each delegation

**Pros:**
- Closest to #83's wording and to `cap_derive_endpoint(src_cap, rights_mask)`.

**Cons:**
- Whoever delegates has to learn the number and tell the server which client it means.
- A badge would change along a chain of delegations, so a server could not follow it.

**Why Not Chosen:** More work for every server, with no more protection.

---

### Alternative 3: Resolve capabilities when the message is received

**Description:** ADR-0006 §7: look the handles up while the sender is still blocked.

**Pros:**
- Nothing is held in transit.

**Cons:**
- A plain send would have to stay blocked until the receiver has run, even if it was already waiting.
- Handles could change meaning between send and receipt.
- A sender's mistake, such as a missing `GRANT`, would show up at the receiver.

**Why Not Chosen:** Slower, and it reports errors to the wrong side.

---

### Alternative 4: A move mode

**Pros:**
- Hands a capability over in one step, and matches the Phase 0 design.

**Cons:**
- Needs an undo when the message is not received, and a second meaning for every slot.

**Why Not Chosen:** Copy and remove gives the same result. Buffers need a move because their memory
can have only one owner. Capabilities do not.

---

### Alternative 5: Leave blocked tasks alone when their capability is revoked

**Pros:**
- No bookkeeping. The capability was valid when the operation started.

**Cons:**
- A revoked receiver takes one more message, at any later time.
- A revoked sender may wait forever, and its message is still acted on.

**Why Not Chosen:** Contradicts ADR-0010, where access ends at the moment of revocation.

---

### Alternative 6: Notice revoked waiters only when a message is exchanged

**Pros:**
- No work during revocation.

**Cons:**
- A revoked task stays blocked until someone else happens to use the endpoint.

**Why Not Chosen:** Checking at most 64 entries is cheap, and the outcome does not depend on others.

---

## Consequences

### Positive

- Services can hand out access to each other without a global namespace.
- A server can keep state per client, and revoke one client without affecting the rest.
- Every field of `Message` except `reserved` has its meaning.

### Negative

- To revoke one client on its own, a server must keep the badged capability it derived for that client,
  which takes one of its table's 255 slots. If it removes that one, only revoking the capability above
  it, and with it every client, still reaches them.
- A capability grows from 16 to 24 bytes, and a process's table from 8 to 12 KiB, although only
  endpoints use the badge.
- Message slots grow by 160 bytes per task, 10 KiB in total.
- Revoking costs up to 64 more checks.
- Bytes 27–30 of `Message` change meaning. Until now they had to be 0, and `cap_count` too, so no
  existing message is affected.

### Risks

- **A client can fill the quota of a server that accepts capabilities.** From then on, messages with
  capabilities are lost to every client. *Mitigation:* accepting is explicit, the server knows the
  badge and can remove what it does not need, and 127 slots stay its own.
- **Holders of `READ` on one endpoint can badge what they like,** so two servers that share an endpoint
  must trust each other. *Mitigation:* they already receive each other's messages.
- **Correct on one CPU only,** like ADR-0013: §6 relies on disabled interrupts.
- **Several tasks in one process:** one could remove the capability another is waiting with. That is not
  a revocation, so the wait would go on. *Mitigation:* a process has one task today. Whoever adds more
  has to decide this.
- **Killing a blocked task (#85)** must release what its message carries. *Mitigation:* the same step
  that withdraws a message in §6 does it.

### Implementation Notes

- `ferrous-cap`: a badge in `Capability`, allowed for endpoints only. ADR-0005 §3's 16-byte limit
  becomes 24.
- `ferrous-ipc`: `Exchange` becomes generic over what it carries and gives an unsent message back. It
  gains a way to cancel a queued task.
- `kernel/src/cap/`: create a child for a message, store it, release it.
- `kernel/src/ipc/`: `send` and `receive` learn which capability is used, not only which endpoint.

---

## Safety and Security Considerations

**Unsafe Code:**
- None planned.

**Security Implications:**
- A process can only send what it holds with `GRANT`, and never more rights than it has.
- It cannot choose, change or read the badge on its messages.
- A receiver sees its own new handles, never the sender's, and nothing about the kernel objects
  behind them.
- A capability in transit cannot outlive the revocation of its source.
- A process that did not ask for capabilities cannot have any forced on it by a message.
  `sys_cap_delegate` still can, up to the quota, until ADR-0011's fix.

---

## Performance Considerations

- A message without capabilities costs one more comparison on each side.
- Each capability costs a table lookup and a new tree node on send, and an insert on receipt, which
  scans up to 256 slots.
- The badge comes from the capability that is looked up anyway.

---

## Dependencies

**Depends on:** ADR-0005, ADR-0006, ADR-0010, ADR-0011, ADR-0013, ADR-0014.

**Changes:** ADR-0005 §3 (size of a capability), ADR-0006 (bytes 27–30 of `Message`, and §7 on when
capabilities are resolved), ADR-0010 (who holds a node), ADR-0013 (revocation while blocked, and a
second `flags` bit).

---

## Implementation Plan

- [x] `ferrous-cap`: the badge, its rules and its inheritance, host-tested.
- [x] `ferrous-ipc`: `cap_rights`, the generic `Exchange` and cancelling, host-tested.
- [x] Kernel: capabilities in transit, delivery and undo, badges on send and call.
- [x] Kernel: withdraw queued tasks on revocation.
- [x] Syscall 18 and the new `flags` bit.
- [x] Boot self-test (next free step), between processes:
  - #83's scenario: A gives B a send-only badged capability, B sends, A sees the badge, A revokes, and
    B's next send fails;
  - a badge survives derive, delegate and a message, cannot be changed, and cannot be set without
    `READ`;
  - capabilities arrive with exactly the rights asked for, in requests and in replies, and the
    receiver can use them after the sender has removed its own;
  - a missing `GRANT`, too many rights or a dead handle among several sends nothing and leaks no node;
  - one that is revoked in transit arrives and is `EBADF`, also when the next one takes its slot;
  - not accepted, no room, a closed endpoint and an invalid message pointer leave no node behind,
    also together with a buffer;
  - a blocked sender, receiver and caller each get `EBADF` when their capability is revoked, while
    another client of the same endpoint is not disturbed;
  - a call that was already received is still answered.
- [x] Ring-3 test program: send a capability, receive one and use it, and see its badge in the echo.
- [x] Docs: `IPC_ARCHITECTURE.md`, `CAPABILITY_SYSTEM.md`, the ADRs above, ROADMAP, CHANGELOG.

---

## References

**Project Documents:**
- [ADR-0006](ADR-0006-ipc-mechanism.md) - Message layout and rules for #83
- [ADR-0010](ADR-0010-capability-derivation-delegation-revocation.md) - Derivation tree and revocation
- [ADR-0011](ADR-0011-capability-syscalls-and-process-registry.md) - Delegation and the received quota
- [ADR-0013](ADR-0013-synchronous-send-receive-call.md) - Send, receive, call and reply
- [ADR-0014](ADR-0014-message-buffers.md) - Opt-in and failure rules for buffers

**GitHub Issues:**
- Implementation: [#83](https://github.com/iamvirul/ferrous-kernel/issues/83)
- Related: [#84](https://github.com/iamvirul/ferrous-kernel/issues/84),
  [#85](https://github.com/iamvirul/ferrous-kernel/issues/85),
  [#86](https://github.com/iamvirul/ferrous-kernel/issues/86)

**External References:**
- seL4 Reference Manual, "Badges" and "Capability Transfer"

---

## Notes

- **Out of scope:** reply rights as capabilities (ADR-0013 §3), reading one's own badge, badges on
  other kinds of object, and more than four capabilities per message.

---

## Status History

- 2026-12-25: Created (Status: Proposed)
- 2026-12-25: Accepted (PR #191). Implemented in PR #192:
  - `ferrous-cap`: the badge, `Capability::{child, badged_child}` and `CapError::AlreadyBadged`;
  - `ferrous-ipc`: `cap_rights`, and `Exchange`, which owns the messages in it and gives an unsent
    one back (`Outcome::Unsent`);
  - `kernel/src/cap/`: `CarriedCap`, a capability in transit, with `lend` and `store`, which
    `delegate` now uses too;
  - `kernel/src/ipc/`: `Envelope`, a message with everything it carries, `Via`, the capability an
    operation goes through, and `end_revoked_waits`;
  - `kernel/src/syscall/`: number 18 and `flags` bit 1.

  *As built,* sending and receiving also check that the capability is still live inside the scope that
  queues the task. A system call cannot be interrupted between its check and that point, but a kernel
  task can.

  Validated in QEMU in debug and release builds by boot checks 31.1–31.7 and ring-3 checks 82–90. All
  31 mutants tried are caught.

  Not exercised by any test: a full derivation tree during a send, and an interrupt between revoking
  and ending the waits, which only a kernel task could take.

---

## Supersedes / Superseded By

- Supersedes nothing. It amends the ADRs listed under Dependencies.

---

## Approval

- **Proposed by:** iamvirul on 2026-12-25
- **Accepted by:** iamvirul on 2026-12-25 (PR #191)
- **Reviewed by:** —
