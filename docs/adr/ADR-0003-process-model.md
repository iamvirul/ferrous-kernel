# ADR-0003: Process Model and User Programs

**Status:** Accepted  
**Date:** 2026-12-25  
**Deciders:** iamvirul  
**Tags:** phase-2, processes, scheduler, elf, syscalls, faults

---

## Context

Milestone 2.5 runs the first real user programs: init (#84), the core system calls and their library
(#85), and a second program that talks to init (#86). This number was reserved for the process model
when Phase 2 began. The pieces since then came from other ADRs, and some decisions were left open.

What the kernel has today:

- `Process`: a pid, a capability space and a task list, in a registry. It has no address space.
- An ELF loader and `AddressSpace`, used by self-tests only.
- A scheduler that gives each task its own page-table root (ADR-0013 §5). Every task it creates runs
  kernel code. The one ring-3 program is a self-test that runs on the boot task.
- `sys_exit`, which closes a process's endpoints and frees its buffers. Its address space, kernel stack
  and task slot are never freed, and its exit code is only logged.
- **Any CPU exception halts the machine,** also one that a user program causes.

What the issues leave open or contradict:

- #84 says init must never exit, and #86 has init call `sys_exit(0)`.
- #85 numbers the system calls 0 to 3. ADR-0007 fixed other numbers, with 0 reserved.
- #86 needs init to start a second program, but no issue names a system call for it.
- ADR-0012 left it to this milestone whether a parent gets a capability to its child.

**Related GitHub Issues:**
- Implements design for: #84 (2.5.1), #85 (2.5.2), #86 (2.5.3)
- Depends on: ADR-0002, ADR-0007, ADR-0008, ADR-0010, ADR-0012, ADR-0013, ADR-0014, ADR-0015

---

## Decision

**Decision:**
> A process is one address space, one capability space and, in Phase 2, **one task**. A process that may
> allocate memory can **spawn** another from an ELF image, passing it **one capability**. When a
> process exits or **crashes, only that process ends:** everything it held is freed, and its parent can
> collect how it ended. Init is an ordinary program with two special rules: the kernel starts it, and the
> machine halts when it ends.

### 1. What a process owns

| Resource | Freed |
|----------|-------|
| Address space: pages, page tables, buffer window | when it ends |
| Capability space, endpoints it created, message buffers | when it ends |
| Task slot and kernel stack | when the next user task is created |
| How it ended (its *status*) | when its parent has collected it, or has ended itself |

- **One task per process.** Several need answers that nothing requires yet: who may remove a capability
  another task waits with (ADR-0015), and which task's exit ends the process.
- The kernel stack cannot be freed by the task that is still running on it. A task slot is reused only
  after its task has been switched away from for good.
- Kernel tasks are not processes. They keep pid 0 and are never reaped.

### 2. Address space layout

| Range | Use |
|-------|-----|
| below `0x0080_0000_0000` (512 GiB) | the kernel's identity map, shared by all, not accessible to users |
| `0x1000_0000_0000` | the program, where it is linked |
| `0x2000_0000_0000` | the stack: 64 KiB, with nothing mapped on either side |
| `0x5000_0000_0000` | device memory ([ADR-0016](ADR-0016-driver-hardware-access.md)) |
| `0x6000_0000_0000` | message buffers (ADR-0014) |

- `AddressSpace::new` sets up the shared parts, and `map_region` **refuses to touch them**. A program
  linked into the low range would otherwise change page tables that every process shares.
- Address 0 is never accessible, so using a null pointer is a fault.
- **Every page is cleared before a program sees it.** The frame allocator does not do that (ADR-0014).

### 3. Spawning

```text
sys_process_spawn(frames, image, image_len, gift, gift_rights) -> process handle      (19)
```

- **It needs `FrameAllocator` with `WRITE`,** which ADR-0012 defined as the authority to allocate memory
  *and create address spaces*.
- `image` is an ELF file in the caller's memory, at most 256 KiB. The kernel copies it first and then
  only looks at the copy.
- **The child starts with two capabilities:** itself (ADR-0012), and the *gift* at a fixed handle,
  `BOOTSTRAP_HANDLE`. The caller names the gift and its rights, under the rules for sending one in a
  message (ADR-0015 §2). Usually it is a send-only endpoint, through which the child asks for the rest.
  Handle 0 means no gift.
- **The caller gets a capability to the child** with `READ`, `GRANT` and `CONTROL`. `READ` allows waiting
  for it (§5). `CONTROL` is for killing it, which does not exist yet.
- The child is complete before it can run. If anything fails, nothing of it remains.

**Images are untrusted input.** The loader accepts static `ET_EXEC` files for x86-64 only. It checks
every offset and size without overflow, and rejects segments that overlap, wrap, are not page-separable
or lie outside the range for programs. All segments together may take at most 4 MiB of memory, so a
small file cannot ask for a huge cleared area. A segment that is not writable in the file is mapped read-only.
A bad image is `ENOEXEC`.

**A program starts** in ring 3 at its entry point, with interrupts on, all general registers and the FPU
in their initial state, and the stack pointer as after a call from address 0.

### 4. Ending

A process ends by `sys_exit(code)`, or because its task caused a CPU exception in ring 3. Both take the
same path, on the task's own kernel stack:

1. Let go of a caller it owes a reply (ADR-0013 §3). Close its endpoints. Free its buffers.
2. Switch to the kernel's page tables and free the address space.
3. Release its capabilities. What it delegated or sent stays valid (ADR-0010).
4. Record its status and wake whoever waits for it. Its own children go on without a parent.
5. Leave the scheduler for good.

**A crash is contained.** The exception handler checks the privilege level that was interrupted. From
ring 3, it logs the process, the exception, the instruction and, for a page fault, the address. Then it
ends that process. From ring 0, it halts the machine as before, because the kernel's own state can no
longer be trusted. Non-maskable interrupts, double faults and machine checks always halt: they are not
the program's doing.

`SYSCALL` from the last instruction before the non-canonical range also ends the process. It used to
panic the kernel.

### 5. Waiting

```text
sys_process_wait(process) -> status                                                   (20)
```

- Blocks until the process has ended. Needs `READ` on it. The status is `code` in the low 32 bits if it
  exited, and `(1 << 32) | exception` if it crashed.
- **It is collected once.** A second wait is `ESRCH`. If several tasks are already waiting when the
  process ends, all of them get the status.
- A process cannot wait for itself (`EINVAL`).
- An ended process keeps its registry entry until it is collected, so a parent that never waits uses up
  entries. When the parent ends, they are freed.

### 6. Init

- Init is pid 1, holds the manifest of ADR-0012 and has no parent. Its program is part of the kernel image.
- The kernel starts it after the self-tests. The boot task then ends.
- **When init ends, the machine halts.** `sys_exit(0)` is a request to shut down, and is logged as such.
  Any other code, or a crash, is logged as an error. This satisfies both issues: a *failed* init is a
  clear error (#84), and a *finished* one is a clean halt (#86).

### 7. Building programs

- `lib/userspace` is the library: entry point, panic handler, and safe wrappers for the system calls.
- Programs live in `userspace/`, a Cargo workspace of its own, because they are built for
  `x86_64-unknown-none`, not for the kernel's target.
- The kernel's build script builds them and embeds the ELF files. It builds `core` from source, so it needs
  the `rust-src` component, but no additional target.

### 8. System calls

Numbers stay as ADR-0007 and its successors assigned them. The four in #85 exist as 1 (`exit`),
2 (`yield`), 11 (`send`) and 12 (`receive`). New are 19 and 20, and one errno.

| Condition | errno |
|-----------|-------|
| a handle is not a live capability | `EBADF` |
| wrong type or missing right; a gift without `GRANT` or with more rights than the caller has | `EACCES` |
| the image is empty or too large, unknown rights, waiting for oneself | `EINVAL` |
| the image cannot be read | `EFAULT` |
| not a program the kernel can load | `ENOEXEC` (8), new |
| no memory | `ENOMEM` |
| the caller has no room for the handle | `EMFILE` |
| no process or task entry is free | `ENFILE` |
| the process was already collected | `ESRCH` |

---

## Rationale

**Key Factors:**
- **One gift is enough.** With an endpoint to its parent, a child can receive anything else in messages.
  Nothing has to be delegated to a process that is already running, and no pid is involved.
- **One way to end.** Exit and crash free the same things in the same order, so a crash cannot leak more
  than an exit.
- **Freeing the address space at once,** instead of through a reaper task, keeps memory use predictable and
  adds no task that can fall behind.

**Alignment with Charter Principles:**
- *Fault containment*: a crashing program cannot take the kernel with it.
- *No ambient authority*: spawning and waiting name capabilities, and a child starts with one thing its
  parent chose.
- *Simplicity*: one task per process, two new system calls.

---

## Alternatives Considered

### Alternative 1: `fork`

**Pros:**
- #86 mentions it, and it needs no image.

**Cons:**
- Copies an address space, and has to decide for every capability, buffer and pending call whether the
  child gets it. Copying all of them is ambient authority.

**Why Not Chosen:** Contradicts the capability model, and is far more work.

---

### Alternative 2: Create a stopped process, fill it, then start it

**Pros:**
- The parent can pass any number of capabilities.

**Cons:**
- Three system calls, and a state in which a process exists but cannot run.

**Why Not Chosen:** The gift gives the same power with one call.

---

### Alternative 3: The kernel starts both programs of #86

**Pros:**
- No new system call.

**Cons:**
- Init could not do its job, which is to start the rest of the system.

**Why Not Chosen:** It would have to be replaced at once.

---

### Alternative 4: Report a child's end in a message

**Pros:**
- One mechanism. A server could wait for messages and children at the same time.

**Cons:**
- Sending blocks until someone receives (ADR-0013), and a process that is ending cannot wait.
- Needs messages from the kernel, and a buffer for each.

**Why Not Chosen:** Needs notifications, which do not exist. They can be added next to `wait`.

---

### Alternative 5: Install the prebuilt bare-metal target

**Pros:**
- An ordinary Cargo build, without building `core`.

**Cons:**
- One more thing to install on every machine and in CI.

**Why Not Chosen:** `rust-src` is already part of the setup. The build takes seconds and is cached.

---

## Consequences

### Positive

- Real programs, written in Rust, run isolated from each other and from the kernel.
- A crash in one of them is an event, not the end of the system.
- Memory and task slots of ended programs are reused.

### Negative

- A process cannot wait for a message and for a child at the same time.
- Building the kernel now also builds the programs, and needs `rust-src`.
- System calls take longer for spawning and ending: interrupts are off while an image is copied
  and up to 4 MiB are cleared or freed.

### Risks

- **No quota.** Whoever holds `FrameAllocator` can use up memory and all 64 process entries. *Mitigation:*
  init decides who holds it. Resource groups come in Phase 4.
- **A program that never ends cannot be stopped,** because there is no kill. *Mitigation:* `CONTROL` on
  the process capability is reserved for it, and preemption keeps the others running.
- **Data pages are executable** until the kernel uses the no-execute bit for them. (ADR-0016 enables it,
  but only uses it for device memory.)
- **Revoking a process capability does not end a wait** that uses it. The waiter learns the status once.
- **Correct on one CPU only,** like ADR-0013.

### Implementation Notes

- The ring-3 self-test program needs init's manifest at init's handles. It becomes an ordinary process
  with a manifest of its own, minted only for the self-test, because the real init is created once.
- Exceptions from ring 3 arrive with the user's GS base. The entry code has to run `swapgs` before it calls
  anything that uses per-CPU data (ADR-0009 §3a).
- Task slots of kernel tasks stay as they are, because the self-tests keep their ids.

---

## Safety and Security Considerations

**Unsafe Code:**
- Freeing an address space: only after CR3 has left it, by its only task.
- Freeing a kernel stack and a task slot: only after the task's last switch, with interrupts off.
- Entering ring 3 with cleared registers, so that no kernel value leaks into a program.

**Security Implications:**
- A malicious image can only produce a process that crashes, never a mapping outside its own range.
- A child cannot learn or use anything its parent did not give it.
- A process that crashes frees the callers that waited for it, so it cannot freeze others.

---

## Performance Considerations

- Spawning copies the image twice and clears its pages. It is not a fast path.
- Exceptions and system calls gain no work on their normal paths.

---

## Dependencies

**Depends on:** ADR-0002, ADR-0007, ADR-0008, ADR-0009, ADR-0010, ADR-0012, ADR-0013, ADR-0014,
ADR-0015.

**Changes:** ADR-0007 (numbers 19 and 20, `ENOEXEC`, and the non-canonical return no longer panics),
ADR-0012 (a parent holds a capability to its child).

---

## Implementation Plan

**#85, core system calls:**
- [x] Processes own their address space. Layout rules, cleared pages, and a hardened ELF loader.
- [x] User tasks: creation, first entry into ring 3, reuse of slots and kernel stacks.
- [x] One path for ending; exceptions from ring 3; `spawn` and `wait`.
- [x] `lib/userspace`, the build of `userspace/`, and a test program that uses both.
- [x] Self-tests: yield and exit seen by the kernel; every resource comes back; more programs one after
  another than there are task slots; each kind of crash; malformed images; spawn and wait errors.

**#84, init:**
- [x] `userspace/init`: banner, then a loop that receives requests and dispatches them.
- [x] The kernel starts it last, and halts when it ends.

**#86, the whole of Phase 2:**
- [x] A second program, spawned by init. They run round-robin and exchange messages.
- [x] A program that dereferences a null pointer, while the rest goes on.
- [x] Init shuts down. `verify-boot.sh` checks the sequence.
- [x] Docs: ARCHITECTURE, ROADMAP with the Phase 2 success criteria, CHANGELOG.

---

## References

**Project Documents:**
- [ADR-0007](ADR-0007-system-call-abi-and-dispatch.md) - System call numbers
- [ADR-0009](ADR-0009-timer-interrupts.md) - GS and interrupt entry
- [ADR-0012](ADR-0012-initial-capability-space.md) - Init's manifest
- [ADR-0013](ADR-0013-synchronous-send-receive-call.md) - Waiting, and address spaces across switches
- [ADR-0014](ADR-0014-message-buffers.md) - The buffer window
- [ADR-0015](ADR-0015-ipc-capabilities.md) - Passing capabilities

**GitHub Issues:**
- Implementation: [#84](https://github.com/iamvirul/ferrous-kernel/issues/84),
  [#85](https://github.com/iamvirul/ferrous-kernel/issues/85),
  [#86](https://github.com/iamvirul/ferrous-kernel/issues/86)

**External References:**
- Baumann et al., "A fork() in the road" (HotOS 2019)
- System V ABI, AMD64 supplement: process initialization

---

## Notes

- **Out of scope:** several tasks per process, killing, arguments and environment, notifications, loading
  programs from a disk, and restarting a failed service (Phase 3).

---

## Status History

- 2026-12-25: Created (Status: Proposed)
- 2026-12-25: Accepted (PR #194). #85 implemented in:
  - `ferrous-elf`: what makes an image acceptable, host-tested with hostile input;
  - `ferrous-syscall`: numbers 19 and 20, `ENOEXEC`, `ExitStatus` and decoding for programs;
  - `ferrous-userspace` and `userspace/probe`, built by `kernel/build.rs`;
  - `kernel/src/task/program.rs`: starting, ending and waiting; `sched::spawn_user`, which reuses slots;
  - `boot/src/main.rs`: exceptions from ring 3.

  *As built:*
  - The kernel stack of a program's task is 32 KiB. With 16, starting a program overflowed it in debug
    builds. There is no guard page below it, so every switch checks that its lowest bytes are untouched.
  - `SYSCALL` now also clears NT, AC and IOPL. A program could set NT, and the next `IRETQ`, of whichever
    task the timer had interrupted, then faulted in the kernel and halted the machine.
  - A mapping that fails for lack of memory now also frees the page tables made for it.
  - The kernel heap is behind an interrupt-safe lock, because starting a program allocates in a system
    call. Running out of heap is an error there, never a panic.

  Validated in QEMU in debug and release builds by boot checks 32.1–32.8. 37 of 38 mutants are caught.
  The other lets DF into the kernel, which QEMU's emulator clears by itself.
- 2026-12-25: #84 and #86 implemented together, because init's requests need a program that makes them:
  - `userspace/init`, with the requests as a library for other programs; `userspace/worker` and
    `userspace/crasher`, which are embedded in init and started by it;
  - `program::start_init`, and halting when init ends.

  *As built:* a program tells init before it ends, and init then waits for it. Init does not notice one
  that crashes without a word, because it cannot wait for messages and for a process at once (see
  Negative). #84 also lists a capability for scheduler control. There is nothing yet that it would allow,
  so the manifest of ADR-0012 stays as it is.

  Validated in QEMU in debug and release builds. Boots in which init crashes, init panics, and a program
  ends unexpectedly each halt with an error that says so.

---

## Supersedes / Superseded By

- Supersedes nothing. It amends the ADRs listed under Dependencies.

---

## Approval

- **Proposed by:** iamvirul on 2026-12-25
- **Accepted by:** iamvirul on 2026-12-25 (PR #194)
- **Reviewed by:** —
