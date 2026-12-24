# ADR-0014: Message Buffers

**Status:** Accepted  
**Date:** 2026-12-23  
**Deciders:** iamvirul  
**Tags:** phase-2, ipc, memory, capabilities, syscalls

---

## Context

An IPC message carries 48 bytes inline (ADR-0006). Phase 2.4.3 (#82) adds a way to pass larger
payloads without copying them through the kernel.

#82's checklist contradicts itself in two places:

- The sender "retains write capability", but a test must "verify sender can no longer access".
- The buffer is "allocated on send", but there must be "no kernel copy". The data has to be in
  the buffer before it is sent.

It also depends on work that does not exist: the receiver "gets a read-only capability", and
capabilities in messages are #83.

What the kernel has today:

- `Message::buffer: { handle, offset, len }`, laid out by ADR-0006 and refused by every IPC call.
- `ObjectType::MemoryRegion`, never used. `ObjectTable` for new kinds of object (ADR-0006 §5).
- Init's `FrameAllocator` capability. ADR-0012 requires every syscall that allocates memory to
  check it from its first version.
- `AddressSpace::map_region`, which allocates its own frames. It cannot map given frames,
  `unmap_region` does not flush the TLB, and a `Process` does not own its address space: only a
  task's page-table root is recorded.
- A frame allocator that does **not** clear the frames it hands out.
- One CPU, no PCID and no global user mappings. `invlpg` is enough for a page of the active address
  space, and loading CR3 discards the entries of every other.

**Related GitHub Issues:**
- Implements design for: #82 (2.4.3 Message Buffer Management)
- Depends on: ADR-0005, ADR-0006, ADR-0012, ADR-0013
- Independent of: #83 (2.4.4 IPC Capability Integration)

---

## Decision

**Decision:**
> A message buffer is up to 64 KiB of zeroed memory with **one owner at a time**. Sending it
> **moves** it: it disappears from the sender and appears read-only in the receiver, with no
> copy. For less than a page, the sender may instead ask for a **copy** and keep its own. Memory
> is never shared, so what a receiver has checked cannot change under it.

### 1. One owner at a time

A buffer is a kernel object in its own `ObjectTable`, with one of two states:

| State | Mapped | Who can use it |
|-------|--------|----------------|
| `Owned(pid)` | in that process only | the owner, through a `MemoryRegion` capability |
| `InTransit` | nowhere | nobody; the kernel holds it until the message is received |

- **Moving a buffer removes every capability to it from the sender's table,** at the moment it is
  received, whether the receiver keeps it or not. Every use of an old handle is then `EBADF`,
  including `sys_cap_info` and `sys_cap_derive`, which never look at the object itself. The same
  happens when a buffer is released.
- One table is enough, because a buffer cannot be delegated (below): all capabilities to it are in
  its owner's table. That includes any the sender derived, which matters for a move between two
  tasks of *one* process, where a leftover `WRITE` handle could otherwise send the received buffer
  on. Removing an entry releases its derivation node as usual (ADR-0010).
- While a buffer is `InTransit`, it may still come back, so its capabilities stay. Using, sending or
  releasing it is `EBADF` until then.
- The creator receives `READ | WRITE`, and a receiver receives `READ`. **Neither gets `GRANT`,**
  so a buffer can leave a process only inside a message. A delegated handle to memory that is
  mapped elsewhere would mean nothing.
- **Sending requires `WRITE`.** A received buffer therefore cannot be passed on. A service that
  forwards data copies it into a buffer of its own.

The `MemoryRegion` rights of ADR-0005 are final for `READ` (read), and `WRITE` (write and send).

### 2. Move and copy

The sender chooses, in a byte of the message that had to be zero until now (offset 26):

| `buffer_mode` | Payload | The sender afterwards | The receiver gets |
|---------------|---------|-----------------------|-------------------|
| `0` move | up to 64 KiB | has lost the buffer | the same memory, read-only |
| `1` copy | less than one page | keeps its buffer, still writable | a new one-page buffer with the bytes at offset 0 |

- This settles #82's contradiction: each half of it describes one mode.
- **The kernel never picks by size.** Whether the sender still owns its buffer must not depend on
  how much it happened to send.
- **Copy is for reuse.** A client making many small requests keeps one buffer instead of creating
  one per message. On one CPU a move costs no TLB shootdown, so copying saves the create and
  release, not the unmapping.
- **A move transfers the whole buffer,** not only `offset..offset + len`. The range tells the
  receiver where to look. Anything else the sender wrote in it is visible too.
- A message without a buffer has mode `0` and an all-zero `buffer`, exactly as today, so existing
  messages stay valid.
- `EINVAL`: any other mode; mode `1` without a buffer; and, with a buffer, an empty range, a range
  outside the buffer, or a copy of a page or more.

### 3. Where a buffer is mapped

Every buffer has a fixed address, the same in every process:

```text
BUFFER_WINDOW = 0x0000_6000_0000_0000
address(slot) = BUFFER_WINDOW + slot * 128 KiB      (64 slots, 8 MiB)
```

- `slot` is the buffer's index in the object table. Two buffers can never collide, and nothing has
  to search for free addresses.
- **Guard pages come from the layout.** A buffer uses at most the first 64 KiB of its 128 KiB, and
  only the owner has it mapped. So at least 64 KiB of unmapped memory lies on both sides of every
  buffer.
- `AddressSpace::map_region` refuses regions that touch the window or the 64 KiB below it, which
  guard the first slot.
- Pointers inside a moved buffer stay valid, because its address does not change.
- The address reveals the buffer's table index to its owner. That is the one place where a kernel
  object's index is visible to user space; it names nothing the owner does not already hold.

**Page tables.** Mapping always happens in the address space that is active: the sender's when it
sends, the receiver's when it receives. So nothing needs to know another process's address space.
The tables for the window are created when a process first uses it and then kept, so putting a
buffer back after a failed send cannot run out of memory. Each unmapping is followed by `invlpg`.

The one exception is cleaning up after a process, which can happen while another address space is
active. Each buffer therefore records the page-table root it is mapped under, and is unmapped
through that.

### 4. Sending and receiving

1. The sender's handle, rights, ownership, mode and range are checked. Nothing has changed yet.
2. **Move:** the buffer is unmapped from the sender and becomes `InTransit`. **Copy:** a new
   buffer is allocated, filled and becomes `InTransit`.
3. The exchange runs as in ADR-0013. The buffer is already out of the sender's reach, so another
   task of the same process cannot change it while the sender waits.
4. **If the message is not received** because the endpoint closed, a moved buffer is mapped back
   and is the sender's again; a copy is freed. If it is received, a *move* removes every capability to
   the buffer from the sender's table (§1). After a *copy*, the sender keeps its handles and its
   buffer.
5. **The receiver takes the buffer as itself.** The kernel first checks the receiver's message
   pointer once more. Then it maps the buffer read-only, stores a new
   `READ` capability and writes the handle into the message. `len` is unchanged. `offset` is
   unchanged for a move and 0 for a copy, where the bytes now start.

**A receiver must ask for buffers.** `sys_ipc_receive` and `sys_ipc_call` take a new last argument,
`flags`, with bit 0 = accept a buffer. Without it, an arriving buffer is freed and the message
shows none. Otherwise any client could fill up a server that never looks at buffers and so never
releases them.

**If step 5 fails,** because the message pointer is no longer writable, or the receiver's capability
table or memory is full, the buffer is freed, the message is lost and the receiver gets the error.
The sender was told that its message was received, as with the late `EFAULT` of ADR-0013 §4.

- The pointer is checked *before* the buffer is installed, and nothing can change in between. So a
  receiver never ends up holding a buffer whose handle it was not told.
- **If the message was a call, the receiver still owes the reply,** under the existing rule of
  ADR-0013 §3: the caller is answered if the receiver replies, and gets `EPIPE` when the receiver
  next receives or exits.

Calls and replies carry buffers the same way, in both directions.

### 5. Syscalls

| Number | Syscall | Arguments | Result |
|--------|---------|-----------|--------|
| 12 | `sys_ipc_receive` | `endpoint, buffer, flags` | `0` |
| 13 | `sys_ipc_call` | `endpoint, message, reply, flags` | `0` |
| 15 | `sys_buffer_create` | `frames, len` | handle |
| 16 | `sys_buffer_address` | `handle` | its address |
| 17 | `sys_buffer_release` | `handle` | `0` |

- `sys_buffer_create` needs `FrameAllocator` with `WRITE`. `len` is 1 to `MAX_BUFFER_SIZE`
  (64 KiB, one constant), rounded up to whole pages.
- `sys_buffer_release` unmaps the buffer and frees its memory. The owner needs only `READ`, because
  a receiver must be able to release what it was sent.
- **A copy allocates memory, so it needs live authority to allocate.** A message has no room to name
  a `FrameAllocator`, so each buffer remembers the capability it was created with. Once that has been
  revoked or removed, copying from the buffer is `EACCES`. The buffer itself can still be used and
  moved.
- Unknown `flags` bits are `EINVAL`.

| Condition | errno |
|-----------|-------|
| not a live capability, or the buffer is no longer the caller's | `EBADF` |
| wrong type or missing right; a copy without live authority to allocate | `EACCES` |
| bad length, range, mode or flags | `EINVAL` |
| no memory | `ENOMEM` (12), new |
| the caller's capability table is full | `EMFILE` |
| all 64 buffers exist | `ENFILE` |

### 6. Lifetime

- **Every frame is cleared when a buffer is created.** The frame allocator does not do it, and the
  previous contents belong to some other process.
- A buffer ends when its owner releases it, when its owner's process is unregistered, or when it
  arrives at a receiver that did not accept it.
- Removing the last capability does not free the buffer. It stays mapped, and keeps its slot, until
  the process ends.
- **Kernel tasks** have no capability table. They neither send nor accept buffers.

---

## Rationale

**Key Factors:**
- **Moving beats sharing for safety.** With shared memory, a sender can change data after the
  receiver validated it. Every service would have to copy first, which gives up the zero copy.
- **Fixed addresses remove a whole allocator,** and give guard pages and conflict-free mapping by
  construction.
- **Working only in the active address space** avoids giving processes ownership of their address
  spaces now. That belongs to the process model (ADR-0003, #85).
- **#83 is not needed.** A buffer moves with its message, in one place in the kernel. General
  capability transfer can follow without changing it.

**Alignment with Charter Principles:**
- *Correctness and safety first*: no shared writable memory, no uncleared memory.
- *No ambient authority*: allocation names a `FrameAllocator`; receiving a buffer is opt-in.
- *Explicit*: the sender states whether it gives the buffer up.

---

## Alternatives Considered

### Alternative 1: Memory shared between sender and receiver

**Pros:**
- Matches #82's title, and one buffer serves many messages.

**Cons:**
- The sender can change data between the receiver's check and its use.
- Needs reference counting and revocation of mappings in other address spaces.

**Why Not Chosen:** The security cost falls on every receiver. A separate object for deliberate
sharing can be added when a use needs it.

---

### Alternative 2: Copy automatically below one page, move above

**Pros:**
- Literal reading of #82's "fallback". Nothing for the sender to choose.

**Cons:**
- Growing a payload by one byte would silently change who owns the buffer.

**Why Not Chosen:** Ownership has to be predictable.

---

### Alternative 3: Copy straight from sender to receiver memory

**Pros:**
- No kernel object at all for small payloads.

**Cons:**
- The kernel must reach two address spaces at once, check both, and handle a receiver buffer that
  is too small, all while one side is blocked.

**Why Not Chosen:** Much more code in the riskiest place. It could replace the copy mode later
without changing what the sender sees.

---

### Alternative 4: Let processes choose where buffers are mapped

**Pros:**
- Full control over the address space.

**Cons:**
- A receiver would have to name an address before it knows the size, and every choice can conflict.

**Why Not Chosen:** Costs an error path on every receive, for no present need.

---

### Alternative 5: Wait for #83 and send buffers as ordinary capabilities

**Pros:**
- One mechanism for everything in a message.

**Cons:**
- A buffer needs more than its capability moved: mappings, ownership and the undo after a failed
  send.

**Why Not Chosen:** That work is the same either way, and #83 would have to special-case it.

---

## Consequences

### Positive

- Payloads of up to 64 KiB cross between processes without a copy.
- `FrameAllocator` stops being a capability that nothing checks. All of init's manifest is then
  enforced.
- A receiver can validate data once and rely on it.

### Negative

- The signatures of `sys_ipc_receive` and `sys_ipc_call` change. Only in-tree programs use them.
- A received buffer cannot be forwarded without copying it.
- 8 MiB of every process's address space is reserved, and up to 6 page-table frames.

### Risks

- **All 64 buffers can be used up by one holder of `FrameAllocator`.** *Mitigation:* init decides who
  holds it; per-process quotas come with resource groups (Phase 4).
- **A server that accepts buffers must release them.** *Mitigation:* accepting is explicit, and
  process exit frees whatever is left.
- **Buffers are executable,** like all user data pages, because the kernel does not use the
  no-execute bit yet. A receiver would have to jump into the data itself. *Mitigation:* Phase 3 adds
  it for all data.
- **With SMP, unmapping needs a TLB shootdown** before a buffer may leave its sender. This design is
  correct on one CPU only, like ADR-0013.

### Implementation Notes

- `ferrous-cap`: `CapabilityTable` can remove every entry that names a given object, as `retain` does
  for revoked ones. It is O(256).
- `ferrous-ipc`: `BufferMode`, the window arithmetic, range checks and the ownership states, all
  pure.
- `kernel/src/ipc/buffer.rs`: the table, and create, release, detach, reattach and accept.
- `kernel/src/memory/address_space.rs`: mapping given frames in the window, freeing the window's
  tables in `destroy`, refusing regions in it, and a TLB flush in `unmap_region`.

---

## Safety and Security Considerations

**Unsafe Code:**
- Page-table changes, confined to two functions that map and unmap one buffer.
- Clearing and copying frames through the identity map, on frames the buffer object owns.
- The invariant for both: a frame belongs to exactly one buffer, and a buffer is mapped in at most
  one address space.

**Security Implications:**
- A process cannot read memory from before the buffer was created, change a buffer after sending
  it, or write to one it received.
- It cannot use an old handle to reach a buffer that has moved on, because its capabilities are
  removed when the buffer is received. The kernel also checks that the caller is the owner, and the
  object's generation protects a slot that is reused.
- `unmap_region` leaving stale TLB entries is an existing defect. Nothing unmaps memory of a running
  process yet, and buffers will be the first to, so it is fixed here.

---

## Performance Considerations

- A move costs one page-table write and one `invlpg` per page to unmap, and one write per page to
  map: at most 16 pages.
- A copy moves fewer than 4096 bytes and clears one page.
- Creating a buffer clears it, which is its main cost. Moving a buffer does not.

---

## Dependencies

**Depends on:** ADR-0005, ADR-0006, ADR-0008, ADR-0012, ADR-0013.

**Changes:** ADR-0006 (byte 26 of `Message` becomes `buffer_mode`), ADR-0013 (`flags` for receive
and call).

---

## Implementation Plan

- [x] `ferrous-ipc`: window addresses, sizes, ranges, modes and ownership transitions, host-tested.
- [x] Address space: window mapping, the reserved range, TLB flushes, table cleanup in `destroy`.
- [x] `kernel::ipc::buffer`, and its use in send, receive, call, reply and process teardown.
- [x] Syscalls 15–17, `flags` on 12 and 13, and `ENOMEM`.
- [x] Update the ring-3 program's existing receives and calls to pass `flags = 0`. Several leave an
  old value in that register today, which would now be `EINVAL`.
- [x] Boot self-test (next free step), between tasks with their own address spaces:
  - 64 KiB moved: same bytes, same address, read-only, and gone from the sender;
  - a small copy from a non-zero offset, after which the sender still writes to its own;
  - a derived handle that is `EBADF` after a move for `sys_cap_info`, `sys_cap_derive`,
    `sys_buffer_address`, `sys_buffer_release` and sending, also between two tasks of one process;
  - a copy of a page or more, from a kernel task whose message no system call has validated, is
    refused;
  - a copy that is refused once the `FrameAllocator` is revoked;
  - a new buffer is zeroed even when it reuses a dirty frame;
  - guard pages on both sides are unmapped;
  - a closed endpoint gives the buffer back;
  - an unaccepted buffer, a full receiver, a message pointer that has become invalid and an exiting
    owner leak no frame.
- [x] Ring-3 test program: create, fill, call with a buffer, lose access to it, and release the one in
  the reply.
- [x] Docs: `IPC_ARCHITECTURE.md`, the init manifest, ADR-0005, 0006, 0007 and 0013, ROADMAP,
  CHANGELOG.

---

## References

**Project Documents:**
- [ADR-0005](ADR-0005-capability-data-structures.md) - Object types and rights
- [ADR-0006](ADR-0006-ipc-mechanism.md) - Message layout and `ObjectTable`
- [ADR-0012](ADR-0012-initial-capability-space.md) - `FrameAllocator`
- [ADR-0013](ADR-0013-synchronous-send-receive-call.md) - Send, receive, call and reply
- [MEMORY_ARCHITECTURE.md](../MEMORY_ARCHITECTURE.md) - Memory design

**GitHub Issues:**
- Implementation: [#82](https://github.com/iamvirul/ferrous-kernel/issues/82)
- Related: [#83](https://github.com/iamvirul/ferrous-kernel/issues/83),
  [#85](https://github.com/iamvirul/ferrous-kernel/issues/85)

**External References:**
- Liedtke, "Improving IPC by Kernel Design" (1993), on mapping instead of copying
- Druschel and Peterson, "Fbufs: A High-Bandwidth Cross-Domain Transfer Facility" (1993), on
  buffers at the same address in every domain

---

## Notes

- **A message or reply struct inside a buffer that is being moved** is no longer there when the reply
  arrives. The program gets `EFAULT`, and a buffer in that reply is freed (§4).
- **Out of scope:** forwarding, sharing, several buffers per message, and buffers above 64 KiB.

---

## Status History

- 2026-12-23: Created (Status: Proposed)
- 2026-12-24: Accepted (PR #189). Implemented in:
  - `ferrous-ipc`: `buffer` (window addresses, modes, owners, custody) and the message's
    `buffer_mode`;
  - `ferrous-cap`: `CapabilityTable::remove_object`;
  - `kernel/src/ipc/buffer.rs`: creation, custody in transit, delivery and release;
  - `kernel/src/memory/`: mapping in the buffer window, and the TLB flush on unmap;
  - `kernel/src/syscall/`: numbers 15–17, and `flags` on receive and call.

  Validated in QEMU in debug and release builds by boot checks 30.1–30.6 and ring-3 checks
  71–81. All 30 mutants tried are caught. One, a copy that runs past a page boundary into the
  next physical frame, survived until 30.3 scattered the frames of the buffer.

  Not exercised by any test: running out of physical memory partway through creating or
  receiving a buffer.

---

## Supersedes / Superseded By

- Supersedes nothing. It amends ADR-0006 and ADR-0013 as listed under Dependencies.

---

## Approval

- **Proposed by:** iamvirul on 2026-12-23
- **Accepted by:** iamvirul on 2026-12-24 (PR #189)
- **Reviewed by:** —
