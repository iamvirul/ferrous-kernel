# ADR-0019: What Services Are Asked, and Waiting With a Limit

**Status:** Accepted  
**Date:** 2027-01-02  
**Deciders:** iamvirul  
**Tags:** phase-3, drivers, ipc, protocol, timeouts, syscalls

---

## Context

A driver can now reach its device (ADR-0016, ADR-0017) and hear its interrupts (ADR-0018). What is missing
is what it says to others. #111 asks for a standard message format and transport between drivers, the
kernel and the supervisor, on which the serial driver (#112), the supervisor (#115) and its watchdog
(#118) will build.

#111 was written before Phase 2. Most of its transport exists in another form:

- **Messages** have a fixed format of 128 bytes (ADR-0006), which carries words, capabilities and a buffer.
- **Senders wait** until they are received. Endpoints queue tasks, not messages (ADR-0006 §1).
- **A call is answered once,** by whoever received it, and the kernel keeps track of who owes whom
  (ADR-0013).
- **The badge** says who sent a message, and cannot be faked (ADR-0015).

What does not exist:

- **Any agreement on what the words mean.** Init has labels of its own. Two drivers would have two ways to
  say "I failed".
- **A way to stop waiting.** ADR-0013 §7 left timeouts out, because nothing needed them, and named the
  price: "a server that simply hangs still hangs its clients". A watchdog that hangs together with what it
  watches is none.

**Related GitHub Issues:**
- Implements design for: #111 (3.1.5 Driver-Kernel IPC protocol)
- Depends on: ADR-0006, ADR-0013, ADR-0014, ADR-0015, ADR-0018
- Feeds: #112 (3.2.1), #113 (3.2.2), #115 (3.3.1), #118 (3.3.4)

---

## Decision

**Decision:**
> A driver is a **service**: a program that answers calls at one endpoint. What every service is asked, how it
> answers, and how it says that it failed, is fixed in one pure crate, `ferrous-service`. Sending, receiving
> and calling can have a **time limit**. There are **no message queues**, and no new message format.

### 1. Waiting with a limit

`sys_ipc_send`, `sys_ipc_receive` and `sys_ipc_call` take one more flag, `IPC_TIMEOUT`, and a last argument,
the limit in milliseconds, which is only looked at with the flag:

```text
sys_ipc_send(endpoint, message, flags, timeout) -> 0                                 (11)
sys_ipc_receive(endpoint, message, flags, timeout) -> 0                              (12)
sys_ipc_call(endpoint, message, reply, flags, timeout) -> 0                          (13)
```

- After the limit, the call fails with the new error `ETIMEDOUT` (110). Never before it, and at most two timer
  ticks (20 ms) after it, plus the time until the task gets its turn.
- **0 means not to wait at all.** Without the flag, the wait has no limit. A flag is clearer than a special
  value: a program that computes the time that is left would otherwise wait for ever at 0.
- `sys_ipc_send` has `flags` for the first time. It refuses those that are about receiving.

What `ETIMEDOUT` means:

| Call | Then |
|------|------|
| receive | No message came. |
| send | It was not received, and never will be. The sender keeps the buffer and capabilities. |
| call, not received yet | The same. |
| call, received | The service has it, and may or may not act on it. It owes no answer any more: its `sys_ipc_reply` gets `ESRCH`. |

A caller cannot tell the last two apart. What a service is asked should therefore do no harm if it is asked
twice, or the client must be able to find out.

**How it works.** The kernel notes a deadline for a task when it blocks. The timer interrupt ends the waits
that are due, like anyone else who ends one: take the task off the queue, or cancel the debt, record the
outcome, and only then wake it (ADR-0013 §1). So a message and the limit cannot both win. A tick at which
nothing is due costs one comparison.

### 2. Who is asking

The badges of a service's endpoint say who sent a message. Whoever makes the capabilities keeps to this:

| Badge | Sender |
|-------|--------|
| `2^64 - 1` | the **supervisor**, which started the service and may end it |
| `2^63 + n`, `n < 256` | the kernel, with **interrupt** number `n` of the service (ADR-0018) |
| less than `2^63` | a client |

### 3. What a service is asked

The label of a message says what. Labels below `0x1000` mean the same to every service, and the rest is up to
each.

| Label | Request | Words | Answer |
|-------|---------|-------|--------|
| 1 | `Ping`: are you there? | – | the version of this protocol, 1 |
| 2 | `ShutDown`: end yourself. Only from the supervisor | – | –. The process ends soon after |
| 3 | `Write` these bytes to the device | their number, and up to 40 bytes; or none, and a buffer (ADR-0014) | how many were taken |
| from `0x1000` | the service's own | | |

Label 4 is no request. It is what a service sends to whoever started it once it takes requests: `ready`, a plain
message without an answer.

### 4. What it answers

| Label | Meaning |
|-------|---------|
| 0 | done; the words are the result |
| 1 | `UnknownRequest` |
| 2 | `Malformed`: not exactly as described here |
| 3 | `NotAllowed` from this sender |
| 4 | `DeviceFailed` |

- **Every service must answer `Ping`, soon.** It means that the service still receives and answers, which is
  more than that its process exists.
- Nothing is repaired. A number of bytes that does not match the words, bytes after the last one, or a buffer
  that means nothing is `Malformed`, as in `Message::validate`.

### 5. In code

- **`lib/service`** has the types, and turns them into messages and back. No `unsafe`, no system calls,
  tested on the host. The kernel can use it too, which it will as a client of the serial driver (#113).
- **`ferrous_userspace::service`** has the loop that every service would otherwise write: `serve` receives,
  answers `Ping`, ends on `ShutDown`, refuses what is malformed, and frees buffers. A driver implements
  `Service`: what to do for an interrupt, for a write, and for its own requests. `Client` is the other side.
- **Init is a service as well.** Its own requests have moved to labels from `0x1000` on, and it answers in this
  format.

### 6. What #111 asks for, and where it is

| #111 | Here |
|------|------|
| a message of 64 bytes with a header | `Message`, 128 bytes (ADR-0006) |
| `msg_type`, `payload_len` | the label, and the number of words |
| `sender_pid`, filled in by the kernel | the badge. Programs never learn pids |
| sequence numbers, and a reply with the same one | not needed. A task has one call at a time, and the kernel gives its answer to nobody else |
| a queue of 64 messages per process, `QueueFull` | none. The sender waits, if it wants only for some time, or not at all |
| `URGENT` messages from the kernel | interrupts come before clients (ADR-0018) |
| timeout for receiving | §1, and for sending and calling |
| `IrqNotification`, `IrqAck` | ADR-0018 |
| `CapRequest`, `CapGranted` | a program asks init, and the answer carries the capability (ADR-0015) |
| `CapRevoked` | no message. Using it fails, and access to hardware ends at once (ADR-0016) |
| `DmaSyncRequest` | for #110 to decide |
| `HealthPing`, `HealthPong` | `Ping` and its answer |
| `ShutdownRequest`, `ReadySignal` | `ShutDown` and `ready` |
| 100 requests and replies between two processes | boot check 36.6, with two clients at once |
| log lines for each message | none. They would be most of the log |

---

## Rationale

1. **Correctness:** A limit ends a wait through the same door as everything else that does. What a message
   means is decided in one place, for both sides.
2. **Safety:** What another program sent is either a request or refused. Nobody can be held up by a service for
   longer than they chose.
3. **Simplicity:** No new system call, object or format. What is the same for all services is written once.

---

## Alternatives Considered

### Alternative 1: A message queue for each process

**Description:** What #111 sketches: the sender puts a message into a ring of 64 and goes on.

**Pros:** Senders never wait. A watchdog can ping many services at once.

**Cons:** Where a message is copied twice, and is neither with the sender nor the receiver, everything it
carries needs an owner. A full queue needs an answer from every sender. Anyone who may send can fill it.

**Why Not Chosen:** ADR-0006 decided against it for these reasons, and a limit gives senders what they need:
they do not have to wait.

### Alternative 2: A system call that sets an alarm

**Description:** One call that makes whatever the task does next fail after a while.

**Cons:** State that outlives a call, and can hit the wrong one.

**Why Not Chosen:** The limit belongs to the wait.

### Alternative 3: Describe the protocol in a document only, or in a description language

**Cons:** A document does not stop two drivers from understanding it differently. A generator is a tool to
maintain, for three requests.

**Why Not Chosen:** Shared code that both sides use is a description that cannot be out of date.

### Alternative 4: Use the kernel's error numbers in answers

**Cons:** A client could not tell "the kernel says there is no such endpoint" from "the service says there is no
such device".

**Why Not Chosen:** Two sources of errors, two types.

---

## Consequences

### Positive

- A program can ask a driver and go on without it. This is what the supervisor's watchdog needs.
- A new driver has to say what it does with its device, and little else.

### Negative

- A supervisor that pings services one after another waits for each one that hangs, up to its limit.
- A limit is rounded to timer ticks of 10 ms.
- A program cannot tell how long it has waited when a message comes earlier. That needs a clock, which
  programs do not have yet.
- There is no `Read`. It comes with the first device that is read from.

### Risks

- **A client gives up and asks again, and both are carried out.** *Mitigation:* §1 says what to design for. The
  answer to `Write` says how much was taken.
- **A service that sends to its client hangs with it.** *Mitigation:* a service answers and does not call its
  clients. If it must, it can use a limit too.
- **Somebody gives a client the supervisor's badge.** *Mitigation:* only who may receive at the endpoint can make
  badges, and `Sender::badge` names the one for each.

---

## Safety and Security Considerations

- **New `unsafe` code:** reading the bytes of a received buffer in `ferrous-userspace`, which the kernel has
  checked and nobody else can write to.
- The timer interrupt now takes the IPC lock. Whoever holds it has interrupts off.

---

## Implementation Plan

- [x] `ferrous-service`: requests, answers, senders. Host tests.
- [x] `ferrous-ipc`: a caller that stops waiting. Host tests.
- [x] `kernel/src/ipc`: `Timeout`, deadlines, and the timer interrupt.
- [x] Flags and timeouts of syscalls 11–13, and `ETIMEDOUT`.
- [x] `ferrous-userspace`: `service`, and the calls with a limit. Init and the worker use the format.
- [x] Boot self-test 36.
- [x] Docs: the ADRs above, ARCHITECTURE, ROADMAP, CHANGELOG.

---

## References

**Ferrous Kernel Documents:**
- [ADR-0006](ADR-0006-ipc-mechanism.md) - Messages and endpoints, and why there are no queues
- [ADR-0013](ADR-0013-synchronous-send-receive-call.md) - Waiting, waking, calls and debts
- [ADR-0015](ADR-0015-ipc-capabilities.md) - Badges, and capabilities in messages
- [ADR-0018](ADR-0018-interrupts-for-drivers.md) - Interrupts as messages

**GitHub Issues:**
- Implementation: [#111](https://github.com/iamvirul/ferrous-kernel/issues/111)
- Related: [#112](https://github.com/iamvirul/ferrous-kernel/issues/112),
  [#113](https://github.com/iamvirul/ferrous-kernel/issues/113),
  [#115](https://github.com/iamvirul/ferrous-kernel/issues/115),
  [#118](https://github.com/iamvirul/ferrous-kernel/issues/118)

---

## Notes

- **Out of scope:** ending a process that hangs, a clock for programs, reading from devices, and how a program
  gets its device from init (#112).

---

## Status History

- 2027-01-02: Created (Status: Proposed), with the implementation.
- 2027-01-02: Accepted (PR #201), which also contains the implementation.

  Validated in QEMU in debug and release builds, with 256 MiB and 4 GiB, by boot checks 36.1–36.6 and check
  91 of the ring-3 program. In them, the service and its clients are programs. 411 host tests pass.

  All 28 mutants are caught.

  Not exercised by any test: real hardware, a limit and a message at the very same tick (the order is decided
  under one lock), and a service for a real device, which comes with #112.

---

## Supersedes / Superseded By

- Supersedes nothing. It amends ADR-0007 (an error), ADR-0013 (arguments of three syscalls, and §7, which left
  timeouts out) and ADR-0003 (init's requests).

---

## Approval

- **Proposed by:** iamvirul on 2027-01-02
- **Accepted by:** iamvirul on 2027-01-02 (PR #201)
- **Reviewed by:** —
