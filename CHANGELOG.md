# Changelog

All notable changes to Ferrous Kernel are documented in this file.

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Versioning follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Added

#### Phase 3.1.1 - Hardware Access for Drivers (ADR-0016)
- Capabilities to ranges of I/O ports and of device memory. `sys_cap_derive_part` (21)
  makes a copy for a part of the range; `sys_io_attach` (22) lets the calling process use
  the hardware directly
- The CPU enforces it: an I/O permission bitmap in the TSS that follows the running task,
  and device memory mapped uncached and never executable. The kernel now enables
  no-execute pages, and refuses to run on a CPU without them
- Revoking a capability ends the access of everyone who attached it or a copy of it, before
  the system call returns. Removing one ends only the caller's own; copies that were passed
  on keep working
- An access that no live attachment allows ends the program, and nothing else
- `ferrous_userspace::port`, for drivers
- Boot self-test 33.1–33.7, in which an ordinary program is the driver

#### Phase 3.1.2 - The Device Table (ADR-0017)
- At boot, the kernel lists the devices that programs can be given: the serial port, the
  keyboard controller if ACPI says there is one, and the screen's memory from UEFI. It
  refuses memory, and registers that control the whole machine
- `lib/acpi` reads ACPI's static tables. Lengths, checksums and addresses are checked before
  they are used, and only memory is read
- Init starts with a fifth capability, the authority to open devices. `sys_device_open` (23)
  gives a capability to a device's registers; revoking the authority takes back everything
  opened with it. New error `ENODEV` (19)
- Capabilities to hardware come from this table only: `mint_into` refuses them
- The page attribute table is set at boot, so that "uncached" does not depend on the firmware
- Boot self-test 34.1–34.5: from init to a driver and back, and a pixel on the real screen

#### Phase 3.1.3 - Interrupts for Drivers (ADR-0018)
- `sys_interrupt_bind` (24) has the kernel send a message to an endpoint whenever a device
  interrupts. It carries the badge that the driver chose for it, so that one `receive` waits for
  the device and for clients. Interrupts come before clients
- The line is masked from the interrupt until `sys_interrupt_acknowledge` (25), so that no
  device or driver can keep the CPU busy
- The device table has two more kinds, the interrupts of the serial port and of the keyboard.
  New error `EBUSY` (16) for an interrupt that is bound already
- A binding ends with either capability, the endpoint or the process, before the call that ends
  it returns
- An interrupt on a line without a driver is counted, and the line is now masked
- Boot self-test 35.1–35.6, with real interrupts of the serial port

#### Phase 3.1.5 - Services and Time Limits (ADR-0019)
- Sending, receiving and calling can give up after a time, or not wait at all: flag
  `IPC_TIMEOUT`, a last argument in milliseconds, and the new error `ETIMEDOUT` (110). What was
  not received stays with its sender, and a late answer reaches nobody
- `lib/service`: what every service is asked and what it answers, the same for both sides, and
  which badge means the supervisor, an interrupt or a client
- `ferrous_userspace::service`: the loop that every service needs, and its client
- Boot self-test 36.1–36.6, with a service and two clients in ring 3

### Changed

- `sys_ipc_send` takes `flags` as its third argument, which must be 0 or `IPC_TIMEOUT`. Programs
  that left anything in that register have to be changed
- Init's requests have new labels, from `0x1000` on, and it answers in the format of services

---

## [0.2.0] - 2026-12-25

The kernel now runs programs. It boots, checks itself, and starts init, the first
program in user space. Init starts two more programs and serves their requests; one
of them crashes without disturbing the other, and init then shuts the system down.
This completes Phase 2: processes, a preemptive scheduler, capabilities, and message
passing between isolated programs. See Known Limitations below.

### Added

#### Phase 2.1.1 - Task and Process Data Structures
- `TaskId` and `ProcessId` newtypes over `u64`; opaque and unforgeable
- `TaskState` enum (Ready / Running / Blocked / Exiting / Zombie) with
  `const can_transition_to()` and atomic compare-and-swap via
  `try_transition()`; invalid transitions return `TaskStateError`
- `TaskPriority` enum (Idle / Low / Normal / High / RealTime)
- `RegisterState` (`repr(C)`) holding callee-saved registers plus
  rsp / rip / rflags; field offsets documented for the Phase 2.2.3
  context-switch assembly stub
- `TaskControlBlock` (`repr(C)`) with saved register state, kernel stack
  bounds behind safe wrappers, atomic state, priority, time-slice, and
  owner PID (`kernel/src/task/task.rs`)
- `ProcessState` enum (Active / Exiting / Zombie) with validated
  transitions and `ProcessStateError`
- `Process` with fixed-capacity task list (16 slots), atomic state,
  exit code storage, and stubs for address-space and capability-space
  fields to be populated in Phases 2.1.2 and 2.3.1
  (`kernel/src/task/process.rs`)
- `kernel::task::smoke_test()` with 8 test cases covering ID
  round-trips, state machine enforcement, atomic CAS behaviour, task
  registration, capacity overflow rejection, and exit-code storage

#### Phase 2.1.2 - Address Space Management
- `AddressSpace` struct owning an isolated PML4 physical frame and a
  fixed-capacity region list (32 slots) to avoid heap dependency during
  early boot (`kernel/src/memory/address_space.rs`)
- Kernel higher-half entries (PML4[256-511]) copied from the bootstrap
  PML4 at construction so all address spaces share one kernel mapping
- `RegionKind` enum (Code / Data / Stack / Heap) with `page_flags()`
  returning correct x86-64 PTE flags (`PRESENT | USER_ACCESSIBLE`, plus
  `WRITABLE` for non-code kinds)
- `VirtualRegion` with `overlaps()` guard enforced by `map_region`
- `map_4k_into` / `unmap_4k_from` — page-table walkers operating on an
  explicit PML4 physical address; exploit VA==PA identity mapping
  established in Phase 1.3.3
- `AddressSpace::map_region` validates user-space bounds, alignment, and
  no-overlap; rolls back already-mapped pages on partial failure
- `AddressSpace::unmap_region` clears PTEs, frees per-page frames, and
  compacts the region list via swap-with-last
- `AddressSpace::translate` translates a VA in this space without
  touching CR3
- `AddressSpace::switch_to` loads this space's PML4 into CR3 (full TLB
  flush)
- `AddressSpace::destroy` tears down all user regions and frees the PML4
  frame
- `memory::address_space::smoke_test()` with 6 test cases covering
  overlap detection, construction, map+translate, unmap, invalid-input
  rejection, and destroy

#### Phase 2.1.3 - ELF Binary Loader
- `kernel/src/task/elf.rs` module added for statically-linked ELF64 executable parsing and loading.
- Safe `read_struct` parsing to map byte slices into `#[repr(C)]` ELF headers without allocations or external dependencies.
- `load_elf` loads `PT_LOAD` segments into a target `AddressSpace` with page-aligned mappings (`RegionKind::Code` and `RegionKind::Data`), including BSS zero-filling.
- `ParseError` enum provides robust error handling for invalid binaries.
- `elf::smoke_test()` added to test loader parsing and mapping functionality.

#### Phase 2.1.5 - System Call Interface (minimal, ADR-0007)
- New `ferrous-syscall` crate (`lib/syscall`): host-testable ABI with the
  typed `SyscallNumber` (0 reserved; `Exit` = 1, `Yield` = 2, `Log` = 3),
  `SyscallError` (Linux-compatible `EFAULT`/`EINVAL`/`ENOSYS`, returned as
  `-errno`), `encode_result`, and `UserPtr<T>` (overflow, bounds,
  alignment, and null checks). 26 unit tests
- `kernel::syscall::dispatch`: exhaustive `match` on `SyscallNumber`;
  unknown and reserved numbers return `-ENOSYS`; no heap use, and bounded
  time on every path
- `copy_from_user` (`kernel/src/syscall/user_memory.rs`): walks the active
  page tables and requires `PRESENT | USER` at every level before copying.
  This rejects lower-half identity-map (supervisor-only) addresses and
  never page-faults on a bad user pointer
- `address_space::is_user_readable_in()` and `active_pml4_phys()`.
  `USER_SPACE_END` now has a single definition in the ABI crate
- Handlers: `sys_exit` (logs the code, then halts until the scheduler
  exists), `sys_yield` (returns 0 until Phase 2.2.2), and `sys_log` (≤ 512
  bytes, UTF-8 validated; arguments are checked in every build, output
  only in debug builds)
- Boot Step 18: an assembled, position-independent ring-3 program runs 13
  syscall checks (success, ENOSYS, EFAULT for kernel/unmapped/overflowing/
  page-crossing pointers, EINVAL for length and UTF-8) and exits with code
  0 only if all pass; `verify-boot.sh` requires that exit code

#### Phase 2.2.1 - Runnable Task Queue
- New `ferrous-sched` crate (`lib/sched`, `unsafe` forbidden): generic
  `RunQueue<T, N>`, a fixed-capacity FIFO ring buffer with no heap.
  `enqueue` rejects duplicates (`AlreadyQueued`) and overflow (`Full`).
  The scheduler must still never enqueue the running task: the queue
  cannot see it, so it keeps only half of the queued-XOR-running
  invariant. `remove` takes a
  task from any position and keeps the others in order. All operations
  run in bounded time. 20 unit tests, including remove-from-middle across
  the wraparound and a 10,000-operation model check against a `Vec`
- `kernel::sync::IrqSpinLock`: the kernel's first lock. It disables
  interrupts, then spins on an atomic. The guard releases the lock
  *before* its interrupt scope ends, and guards of different locks may be
  dropped in any order
- `arch::x86_64::cpu`: `interrupts_enabled`, `disable_interrupts`, which
  returns an RAII `InterruptGuard`, and `irq_disable_depth`. A per-CPU
  nesting count re-enables interrupts only when the *last* guard drops,
  and only if they were on before the first one, so an out-of-order
  release can never re-enable them while a lock is held
- `ferrous_core::irq::IrqNesting`: that counting logic as a pure,
  host-tested state machine (8 tests, including out-of-order release)
- `kernel::sched`: `RunQueue` (`TaskId`, capacity 256) and the
  `SharedRunQueue` lock alias. Boot smoke test 19.1–19.5 covers the lock
  (including out-of-order release of two locks), plus FIFO,
  remove-from-middle, duplicate and full rejection, and drain
- Known gap: restoring IF=1 is not exercised at boot, because the kernel
  runs with interrupts off and the PIC/APIC are not yet masked (Phase
  2.2.4)

#### Phase 2.2.3 - Context Switching (ADR-0008)
- `arch::x86_64::context`: `switch_context`, a `global_asm!` routine that
  saves rbx, rbp, r12–r15, `rsp`, and a resume `rip` into the outgoing
  task's `RegisterState`, restores the incoming task's, and resumes it with
  `jmp [rip]`. Offsets come from `offset_of!` and the layout size is
  asserted at compile time. The new-task entry trampoline needs no forged
  stack frames
- `sched::switch::switch_to(prev, next, &InterruptGuard)`: sets TSS.RSP0
  to the incoming task's kernel stack on every switch, and loads CR3 only
  when the root changes (counted by `cr3_load_count`). The guard parameter
  proves interrupts are off. It asserts that `next` has a resumable
  context; debug builds also check `next.rsp` bounds and that the stack is
  identity-mapped under `next`'s root
- `sched::switch::init_kernel_task_context`: builds a new task's initial
  context (trampoline `rip`, entry in `r12`, ABI-aligned `rsp`)
- `TaskControlBlock` gains `page_table_root` (constructor parameter and
  accessor); `address_space::load_page_table_root`
- Boot smoke test 20.1–20.3: two-task ping-pong (9 switches, strict A/B
  alternation, TSS.RSP0 checked on every switch, no CR3 load on the same
  root), callee-saved sentinels in both directions, and CR3 between two
  address spaces (each task sees its own value; 4 root changes, 4 loads).
  Mutation-tested: dropping one register restore, skipping the TSS update,
  or skipping the CR3 load each fails the boot
- Eager x87/MMX/SSE switching: each TCB holds a 16-byte-aligned
  `FpuState` (`FXSAVE` format). `switch_context` runs `fxsave64` first and
  `fxrstor64` before the stack switch, so no compiler-generated SSE can run
  in between. New tasks start from `FpuState::initial()` (FNINIT control
  word, power-on MXCSR). Eager rather than lazy (CR0.TS) avoids LazyFP
  (CVE-2018-3665)
- Inherited interrupt scope hand-off: `cpu::end_inherited_interrupt_scope`,
  called by the new-task trampoline, closes the scope the switching task
  opened, so the per-CPU nesting count balances across every switch
- Boot checks 20.4 (xmm0–15 and MXCSR preserved in both directions; new
  task starts with the clean MXCSR) and 20.5 (nesting depth balanced at
  every task body, 23 checks). Mutation-tested: dropping `fxsave` or
  `fxrstor` loses all 18 checked states (mask `0x3ffff`: 16 XMM registers,
  MXCSR, x87); dropping the hand-off unbalances the nesting count
- Fixes from an independent second review, each mutation-tested:
  - `switch_to` also updates `CpuLocal.kernel_stack`, the stack the SYSCALL
    stub loads. Previously only TSS.RSP0 was updated, so a switched-in task
    making a syscall would have run on another task's stack
  - `switch_to(prev: *mut, next: *const, &InterruptGuard)` takes raw
    pointers, so no `&mut` / `&` to a TCB is held across the suspension
    (that would be aliasing UB once the scheduler reads `prev` after
    resuming)
  - The depth-1 contract: debug builds assert that the switch guard is the
    only open interrupt scope (holding a lock across a switch would
    deadlock the new task)
  - The new-task trampoline checks rsp ≡ 8 (mod 16) and traps (`ud2`) on a
    mis-built frame
  - The debug identity-map check now covers both stacks, both TCBs and the
    switch code
  - The self-test checks both 64-bit lanes of every XMM register and the
    x87 stack (a dropped `fxrstor` now reports mask `0x3ffff`)
- Fixes from the CodeRabbit review:
  - AMD x87 pointer leak: before every `fxrstor64`, `fnclex; emms; fild`
    from a kernel constant overwrites FIP/FDP/FOP. AMD does not restore
    them from an image with no pending exception, so the previous task's
    values would leak (CVE-2006-1056 class)
  - The identity-map debug check also probes `next`'s saved `rsp`
  - Each XMM lane gets a distinct sentinel, so a lane swap is detected
  - Documented contracts: the low-level switch needs a depth-1 interrupt
    scope, not merely IF = 0; a cached `page_table_root` must outlive its
    tasks (`TaskControlBlock::new`, `AddressSpace::destroy`)
- ADR-0008 amended for all of the above. ISR/NMI FPU preservation is
  recorded as a requirement for #75
- Still outstanding: AVX/XSAVE state (not enabled), and system-wide
  interrupt enabling (needs PIC/APIC setup, #75)

#### Phase 2.2.2 - Round-Robin Scheduler (ADR-0004)
- `ferrous_sched::RoundRobin<T, N>`: a pure, host-tested policy.
  Single-CPU, single-priority, strict FIFO, with a fixed slice. It offers
  `admit`, `tick` (sets `need_resched` when the slice runs out),
  `switch(Yield | Preempt | Block | Exit)` and `remove`. The idle task is
  never queued; it runs only when the queue is empty. When work arrives, a
  wake or the next tick only *requests* a reschedule (`need_resched`).
  Idle gives up the CPU at the next safe point (`preempt_if_needed`) or
  yield, since neither `wake` nor `tick` switches. 20 policy tests, including a
  20,000-operation invariant stress test
- `RunQueue::enqueue_known_absent`: O(1) re-queue for the scheduler hot
  path. The duplicate scan is kept as a debug assertion
- `kernel::sched::scheduler`:
  - A static 64-slot task table (`TaskId` = slot index, so TCBs never
    move), with `init`, `spawn` and caller-provided 16 KiB
    `KernelStack`s
  - `schedule()` decides under the scheduler lock, releases it, then
    calls `switch_to` (the ADR-0008 depth-1 contract)
  - Entry points: `yield_now`, `block_current` / `wake`, `exit_current`
  - Timer interface for #75: `scheduler_tick()` (ISR hook; charges CPU
    time and never switches) plus the `preempt_if_needed()` safe point
  - Observability: `cpu_ticks(id)`, `context_switch_count()`,
    `runnable_count()`
- `TaskControlBlock::cpu_ticks` / `charge_tick`
- `sys_yield` now calls the scheduler
- Boot smoke test 21.1–21.4:
  - three tasks interleave in strict FIFO order (`ABCABCABC`);
  - two busy tasks driving the tick hook are preempted after exactly
    `TIME_SLICE_TICKS` ticks, with 20 ticks charged to each;
  - idle runs only with an empty queue;
  - block, wake and exit work, and a lone yield performs no switch.
  Mutation-tested: an uncharged tick, an off-by-one slice, a lock held
  across the switch, and a yield that is not re-queued are each caught
- Pending #75: live timer preemption (the ISR calls `scheduler_tick` and
  then `preempt_if_needed`). Pending #74: the production idle body (HLT
  with interrupts enabled)

#### Phase 2.2.4 - Timer Interrupts and Preemption (ADR-0009)
- `arch::x86_64::port`: the single audited `inb` / `outb` / `io_wait`
  wrapper
- `arch::x86_64::pic`: 8259 pair remapped to vectors 32–47 with only IRQ0
  unmasked. EOI helpers, and spurious IRQ7/IRQ15 detected through the
  in-service register
- `arch::x86_64::pit`: channel 0 in mode 2 at `TIMER_HZ = 100` (divisor
  11932, range-checked at compile time)
- `arch::x86_64::interrupts`:
  - one asm stub per PIC line, plus `irq_dispatch`;
  - the timer path charges a tick, sends EOI, then `preempt_if_needed()`;
  - `ticks()` uptime, plus spurious, unexpected and user-mode IRQ
    counters (the ISR preemption counter was later replaced by
    `scheduler::preemption_count`, Phase 2.2.5);
  - a build-time `compile_error!` if the kernel is ever built with SSE,
    because the stubs skip FXSAVE on the soft-float assumption
- **GS invariant:** ring-0 `GS_BASE` is always `CpuLocal`. `cpu::init`
  sets it (after `gdt::init`); IRQ stubs `swapgs` + `lfence` only on ring-3
  entry and exit; `jump_to_user_mode` runs `swapgs` before `iretq`.
  `switch_to` never touches GS. Debug builds check the invariant on every
  IRQ and syscall entry (`cpu::kernel_gs_active`)
- **Per-task interrupt intent:** `switch_to` saves `prev`'s intent
  (`outer OR NOT live`) in `RegisterState.rflags.IF` and installs `next`'s
  (`AND live`), using `IrqNesting::replace_outermost_enabled`. New tasks
  are created with IF set
- `cpu::enable_interrupts()` sets a global "interrupts live" flag and runs
  `sti` (depth 0, once)
- Boot loads the GDT/TSS and GS once, early, then installs the IRQ gates,
  initialises the PIC and PIT, and enables interrupts. Step 17 no longer
  reloads them
- Boot smoke test 22.0–22.5:
  - PIC masks read back;
  - the first ticks arrive within a TSC-bounded wait (independent of
    IRQ0);
  - `hlt` is woken by the timer;
  - two non-yielding tasks are preempted by the real timer, with IF = 1;
  - the idle task (switched out before enablement) runs with IF = 1.
- The ring-3 test program now spins long enough to take timer IRQs.
  `verify-boot.sh` requires a non-zero ring-3 IRQ count, through new
  regex expectations (`EXPECTED_PATTERNS`)
- Mutation-tested: dropping the IF-intent fix, the per-task exchange, the
  timer EOI, or the ring-3 exit `swapgs` each fails the boot. The last was
  initially *missed*: GS flips parity per IRQ and low memory stays
  writable, so it was caught only once the entry-point GS assertions were
  added

#### Phase 2.2.5 - Idle Task and Timed Sleep (ADR-0004 §5)
- `sched::idle::idle_task`: the permanent idle task. It asserts IF = 1
  (panicking on what would otherwise be a silent deadlock), counts the
  halt, runs `hlt`, and loops. It never calls the scheduler: the timer ISR
  preempts it once work exists. `idle_halts()` shows it halts rather than
  spins
- `scheduler::init(boot_stack, idle_stack)` installs that idle task itself;
  the custom idle entry parameter is removed
- `scheduler::sleep_ticks(n)`: blocks until at least `n` scheduler ticks
  have passed; `scheduler_tick` wakes due sleepers, and `wake()` cancels a
  pending sleep. Observability: `scheduler_ticks()`, `idle_ticks()`,
  `idle_percent()` and `is_queued()`
- `ferrous_sched::SleepQueue<N>`: pure, host-tested sleep bookkeeping, with
  13 tests. A sleeper is never woken early (including by a scan that
  another due sleeper triggers); a due sleeper that has not blocked yet is
  retried on the next tick; a cancelled sleep never fires; a tick with
  nothing due is O(1)
- **Fixed:** the timer-preemption counter added in #75 incremented in the
  ISR only after `preempt_if_needed` returned, which happens when the
  *preempted* task is resumed. It therefore missed preemptions whose victim
  had not run again. `scheduler::preemption_count()` now counts at decision
  time, and the ISR counter is removed
- **Fixed:** the boot kernel stack grew from 64 KiB to 128 KiB. With the
  sleep table, debug-build `Option<Scheduler>` temporaries pushed the boot
  path into the guard page (a clean #PF, as designed)
- Scheduler self-tests (pre-interrupt) no longer use a test idle that
  woke boot. Boot waits by yielding, so idle is never needed before
  interrupts are live. Switch counts are re-derived (21.1: 16; 21.2: 9);
  21.3 asserts idle was never queued or run; 21.5 parks a task before
  enablement, and timer check 22.5 resumes it to verify its interrupt
  intent
- Boot smoke test 23.1–23.5 (interrupts live):
  - boot sleeps 20 ticks with nothing else runnable, and idle runs 20 of
    them;
  - the timer wakes boot and preempts idle;
  - idle executes `hlt` 20 times in 20 ticks (one per IRQ, so not
    spinning);
  - idle is never queued, and idle time is reported.
- Mutation-tested:
  - a busy-spinning idle is caught (637,567 loops in 20 ticks);
  - so is waking a sleeper before it has blocked;
  - and a tick that never wakes sleepers, which hangs the harness.
  Waking a sleeper one tick early was *initially missed*: the O(1)
  early-exit hid the per-slot boundary check. A two-sleeper test now
  catches it

#### Phase 2.3.1 - Capability Data Structures (ADR-0005)
- `ferrous-cap` (`lib/cap`): a new pure, `no_std`, `unsafe`-free crate.
  `Capability` is a typed `ObjectRef` plus `Rights`: 16 bytes, `Copy`,
  pointer-free, and only mintable through `Capability::new`. Also:
  - `ObjectId { index, generation }` and `ObjectType`;
  - `Rights` with the fixed bits READ, WRITE, EXECUTE, GRANT and CONTROL,
    a per-type validity mask, and reserved bits rejected;
  - `CapHandle(u64)`: a 16-bit index plus a 32-bit slot generation, with
    reserved bits rejected and `0` as the null handle;
  - `CapError`.
- `CapabilityTable`: 256 fixed slots, with slot 0 a permanent null slot.
  - `insert` takes the lowest free slot.
  - `lookup` and `remove` check the index, generation and occupancy.
  - `remove` bumps the slot generation, so stale handles are rejected
    even after the slot is reused.
  - A slot whose generation would wrap is retired, never reused.
- `kernel::cap::CapabilitySpace`: the per-process table behind an
  `IrqSpinLock`, built in place on the heap without a stack temporary, with
  a fallible allocation. It provides `check` (lookup plus `require`, with
  the capability copied out before the lock is released), per-error
  denial counters, and `cap.insert` / `cap.remove` / `cap.denied` trace
  events. `kernel::cap::mint` is the single minting entry point.
- `Process` now owns a `CapabilitySpace`. `Process::new` returns
  `Result<_, ProcessCreateError>`, and out of memory is an error, not a
  panic.
- Boot smoke test 24.1–24.5: the heap-built table is pristine; insert and
  check work; the null handle is inert; a stale handle is rejected after
  slot reuse; the table holds 255 capabilities, then reports full; and
  every denial is counted.
- 35 host tests. Eleven mutants of the table invariants were all caught:
  no generation bump, slot 0 allocatable, no retirement, missing null,
  stale, reserved-bit, rights-mask or `require` checks, and live
  generation 0.

#### Phase 2.3.2 - Capability Derivation, Delegation and Revocation (ADR-0010)
- `ferrous_cap::DerivationTree<N>`: a fixed pool of generation-tagged
  nodes, with no recursion and no allocation. Every capability instance has
  a node: minted capabilities are roots, and derived or delegated ones are
  children.
  - `revoke` frees a node's whole subtree, then any ancestors left unheld
    and childless, in one iterative pass: O(subtree + reclaimed ancestors),
    bounded by the pool.
  - `release`, a plain delete, frees the node. A node with children is
    spliced out: its children move up to its parent (or become roots), so
    delegated copies survive and stay revocable from every ancestor.
    Every live node is held, so the pool holds no more nodes than the
    tables hold capabilities (amended in Phase 2.3.3).
  - A node whose generation would wrap is retired.
- Table slots now hold a `CapEntry`: the capability plus its `NodeId`.
  Slots are 28 bytes, so a table is 7 KiB. `retain` sweeps dead entries,
  and `CapError` gains `Revoked` and `TreeFull`.
- `kernel::cap`:
  - a global 4096-node tree;
  - `mint_into`, the single minting entry point (it replaces `mint` plus a
    raw `insert`, so there are no untracked copies);
  - `CapabilitySpace::derive`, which keeps rights ⊆ the parent's and needs
    no `GRANT` within the same table;
  - `delegate`, which needs `GRANT` and keeps rights ⊆ the parent's;
  - `revoke`, which removes the capability and all descendants in every
    process and returns the subtree size;
  - `remove`, which deletes one copy only.
- Lookup checks node liveness, so revoked holders fail with `Revoked` and
  their slot is cleared on first use. Before reporting `TableFull`, a full
  table sweeps out revoked entries. A failed insert rolls back its node.
  Dropping a `CapabilitySpace` releases all its nodes. The lock order is
  table, then tree, and no operation holds two table locks.
- Boot smoke test 25.1–25.5:
  - derive works, and rights escalation is denied;
  - delegation is denied without `GRANT`, and an A → B → C chain across
    three processes is built;
  - revoking from the middle kills B's and C's copies while A's survive,
    and C's dead slot is cleared lazily;
  - the delegator's `remove` keeps C working, and revoking the root then
    reaches it (4 revoked);
  - the tree returns to its starting node count after teardown.

  24.5 now also checks one node per capability, which catches a leaked node
  on a failed mint.
- 58 `ferrous-cap` host tests, including a structural consistency checker
  and a 4000-deep chain revoke. Twelve tree and table mutants were all
  caught: no descent, no generation bump, freeing with children, no
  cascade, no revoke cascade, a broken sibling unlink, a child of a dead
  node, no retirement, liveness ignoring the generation, and two sweep
  mutants. Seven kernel mutants were all caught by the QEMU boot: no release
  on `Drop`, no liveness check, no `GRANT` check, no rollback, no subset
  check, no release on `remove`, and `derive` wrongly requiring `GRANT`.

#### Phase 2.3.3 - Capability Syscalls and the Process Registry (ADR-0011)
- `ferrous-syscall`:
  - syscalls 4–8: `sys_cap_info`, `sys_cap_derive`, `sys_cap_delegate`,
    `sys_cap_revoke` and `sys_cap_remove`;
  - the errnos `ESRCH`, `EBADF`, `EACCES`, `ENFILE` and `EMFILE`;
  - `decode_rights_arg`, which rejects (never masks) upper-half bits, and
    `pack_cap_info`/`unpack_cap_info`, which pack the type in bits 32–39
    and the rights in 0–31.
- `ferrous-cap`: entries delegated in from another process are marked
  *received*. A table accepts at most `RECEIVED_LIMIT` (128) of them, so a
  flooded process always keeps 127 slots of its own. Past the limit the
  delegator gets `ReceiveQuotaFull` (`EMFILE`). Slots are now 32 bytes, so
  a table is 8 KiB.
- `kernel::task::registry`: a fixed 64-entry pid → `Arc<Process>` table
  with monotonic, never-reused pids. It provides `create`, `lookup`,
  `unregister` and `current`.
- The TCB owner is now atomic, and `scheduler::set_owner` /
  `current_owner` read and set it. The caller of a capability syscall is
  the running task's owner, never a user-supplied value. Kernel tasks
  (pid 0) hold no capabilities.
- `kernel::syscall::cap`: the five handlers and the `CapError` → errno
  map. Every "not a live capability of yours" case is `EBADF`. A revoked
  handle is `EBADF` for every syscall, `remove` included, and its slot is
  reclaimed. `delegate` checks its source before it resolves the target
  pid, so a revoked source is `EBADF` even for an unknown pid. A full
  table or quota is swept of revoked entries before the call reports
  `EMFILE`.
- `ferrous-cap`: `DerivationTree::release` splices a released node with
  children out of the tree instead of keeping it as an unheld interior
  node (ADR-0010 amendment). Before, a process could derive from its
  newest capability, remove the previous one, and repeat, filling the
  shared 4096-node pool (`ENFILE` for everyone) while holding three slots.
- Boot smoke test 26.1–26.7: the registry; the caller taken from the
  scheduler; the received quota, a flooded target still deriving, and the
  quota reopening after revocation; the errno table; argument validation
  in the handlers and the revoked-source rule for `delegate`; 4096
  derive-and-remove rounds leaving the node pool unchanged; and no ambient
  fallback for kernel tasks.
- The ring-3 test program runs as a registered process (18.2). It holds
  one harness-minted endpoint capability and reads the delegation target's
  pid from a slot the harness patches. Its new checks 15–37 cover:
  - `info`;
  - `derive`, escalation (`EACCES`), and rights or handles with
    upper-half or reserved bits set (`EINVAL`/`EBADF`);
  - `delegate` without `GRANT` (`EACCES`), to an unknown pid (`ESRCH`),
    and successfully, both of the root and of a derived child;
  - `revoke` of the delegated derived child (2 revoked: it and the
    target's copy), leaving its parent intact;
  - `remove`, plus a stale `remove` (`EBADF`);
  - slot reuse at a new generation;
  - `revoke` of the root (4 revoked), plus `remove`/`info` of revoked
    handles and `delegate` of one to an unknown pid (`EBADF`).
- Mutation tests caught all 14 mutants tried:
  - 6 in the pure crates: no quota, counting every entry as received, a
    quota off-by-one, masking upper rights bits, a wrong info shift, and a
    missing syscall number;
  - 8 in the kernel, each through the QEMU boot: delegation never marked
    received, no sweep on the quota, `remove` without a liveness check,
    masking rights, a wrong errno for `Revoked`, ignoring the target pid,
    `current` returning any process, and an ambient fallback to process 1.
    The last one initially *survived*, and check 26.7 (then 26.6) was
    added to catch it.

#### Phase 2.3.4 - Initial Capability Space for Processes (ADR-0012)
- **ABI change:** `sys_log` takes a capability handle first (`handle, ptr,
  len`) and needs a `DebugLog` capability with `WRITE`. Any process could
  log before. The authority is checked before the pointer.
- `sys_log` prints control characters escaped, so each call writes one
  line. User text was printed as is, so an embedded newline could forge a
  kernel log line. `ferrous_syscall::SingleLine` does the escaping.
- `ferrous-cap`: the object types `FrameAllocator`, `EndpointFactory` and
  `DebugLog` (discriminants 7–9, rights `WRITE | GRANT`), `SELF_RIGHTS`,
  and `INIT_MANIFEST`, the one list of authorities the kernel grants.
- `ferrous-syscall`: the well-known handles `SELF_HANDLE`,
  `INIT_FRAMES_HANDLE`, `INIT_ENDPOINTS_HANDLE` and `INIT_LOG_HANDLE`.
- `task::registry`:
  - `create` gives a process a capability to itself (`READ | CONTROL`, not
    delegable) and nothing else;
  - `create_init` creates pid 1 with the manifest, once per boot. Pid 1 is
    reserved for it, and other pids start at 2;
  - both grant before they register, so a failed creation registers
    nothing and releases what it had granted.
- `ProcessId::object_id`: a process is named by its never-reused pid, which
  answers ADR-0005's open question about process generations.
- Boot smoke test 27.1–27.5: rollback of a partly granted init; init holds
  exactly the manifest, and is created once; a child holds only itself; a
  child cannot log until init delegates to it, cannot pass that on without
  `GRANT`, and loses it on revoke. `verify-boot.sh` expects each manifest
  line, so a new grant fails the boot test until it is reviewed.
- The ring-3 test program runs as init with its real manifest; the harness
  no longer mints a capability for it. New checks 38–45 cover the self
  capability, `sys_log`'s authority checks, delegating a subset to a child
  and the forged-line attempt.
- 20 mutants, all caught in the end. One *survived* at first: giving every
  process a "self" capability that names init. The test compared the
  capability with the function that had built it. It now checks against the
  pid directly.

#### Phase 2.4.1 - IPC Endpoints, Channels and Messages (ADR-0006)
- `ferrous-ipc` (`lib/ipc`), a new pure crate:
  - `Message`: 128 bytes, `repr(C)`, with every field's offset checked at
    compile time. `validate` rejects malformed messages, including a
    sender-set badge and stale data in unused slots.
  - `Endpoint`: a FIFO of blocked tasks. Senders and receivers share one
    queue, because they never wait at the same time. Its state (Open,
    Waiting, Closed) is computed, not stored.
  - `Channel`: two endpoints, one per direction.
- `ferrous-cap`: `ObjectTable`, the generation-checked kernel object table
  ADR-0005 described. `CONTROL` is now valid for endpoints and means close.
- `kernel::ipc`: a static table of 128 endpoints. Closing wakes every
  waiter and frees the slot at once; closing half of a channel closes both
  halves; unregistering a process closes the endpoints it created. A
  creation that fails leaves nothing behind.
- New syscalls: `sys_endpoint_create` (9) requires `EndpointFactory` with
  `WRITE`, so that part of init's manifest is now enforced.
  `sys_endpoint_close` (10) requires `CONTROL`. New errno `EPIPE` for a
  closed endpoint.
- Boot smoke test 28.1–28.5: the factory and `CONTROL` checks; `EPIPE`
  through a stale capability after its slot is reused; rollback when either
  table is full; two tasks blocked on a channel both woken by closing one
  half; and cleanup when the owner goes. Ring-3 checks 46–53 cover creating
  and closing through real syscalls.
- 30 mutants, all caught: 13 in the kernel, each booted in QEMU, and 17 in
  the pure crates.

#### Phase 2.4.2 - Synchronous Send, Receive and Call (ADR-0013)
- New syscalls: `sys_ipc_send` (11), `sys_ipc_receive` (12),
  `sys_ipc_call` (13) and `sys_ipc_reply` (14). Handles and rights are
  checked first, then pointers, then the message. A bad output buffer is
  refused before anything is sent or taken.
- `ferrous_ipc::Exchange`: one message slot per task, how each wait ended,
  and which caller each task owes an answer. A server that receives again
  or ends without answering lets its caller go with `EPIPE`. A server may
  call another before it answers.
- `scheduler::block_current_with`: a task queues itself and blocks in one
  interrupt-disabled scope, so its wake-up cannot be lost in between.
- `scheduler::adopt_address_space` changes CR3 and the task's recorded
  page-table root together, and `switch_to` asserts that they agree.
- `sys_exit` ends the process instead of halting the CPU: it unregisters
  the process, which closes its endpoints, lets go of a caller it never
  answered, and lets the scheduler run the next task.
- `copy_to_user`: requires every page to be present, user-accessible and
  writable at every level.
- Boot smoke test 29.1–29.6: both orders of arrival; nested calls;
  abandoned calls; closing in every state; 3000 calls from three clients;
  and a pending preemption forced between queueing and blocking. Ring-3
  checks 54–70 exchange messages with a kernel task, and the program then
  exits while owing it a reply (18.3).
- 34 mutants, all caught. One that brought back the lost wake-up survived
  3000 calls, which is why 29.6 forces the timing.

#### Phase 2.4.3 - Message Buffers (ADR-0014)
- New syscalls: `sys_buffer_create` (15), `sys_buffer_address` (16) and
  `sys_buffer_release` (17). Creating needs `FrameAllocator`, so all of
  init's manifest is now enforced. New errno `ENOMEM`.
- A message can carry a buffer of up to 64 KiB. It *moves*: it is unmapped
  from the sender and mapped read-only in the receiver, without a copy.
  With `buffer_mode = 1`, a range of less than a page is copied instead and
  the sender keeps its buffer.
- **ABI change:** `sys_ipc_receive` and `sys_ipc_call` take a last argument
  `flags`. Bit 0 accepts a buffer; without it, one that arrives is freed.
  Byte 26 of `Message` is now `buffer_mode`.
- Buffers have fixed addresses in a window that nothing else can be mapped
  in, with guard pages on both sides. They are cleared when created.
- Moving a buffer removes every capability to it from its sender. If a
  message is not received, its buffer returns to the sender as it was.
- Unregistering a process frees its buffers. `AddressSpace::destroy` frees
  the window's page tables.
- Boot smoke test 30.1–30.6 moves and copies buffers between two address
  spaces. It checks that no frame is lost when the endpoint closes, the
  buffer is not wanted, or it cannot be delivered. In ring-3 checks 71–81,
  the test program and a server process exchange buffers. Running out of
  physical memory while creating or receiving a buffer is not tested.
- 32 mutants, all caught. One, a copy that ran past a page boundary into
  whatever frame came next, survived until the test scattered the frames.

#### Phase 2.4.4 - Capabilities in Messages (ADR-0015)
- A message can carry up to four capabilities. They are copied, with rights
  the sender chooses for each, and need `GRANT`. The message holds them on
  the way, so the sender may exit, and revoking the original reaches them.
- Badges: `sys_cap_derive_endpoint` (18) puts a number in an endpoint
  capability. The kernel stamps it on every message sent with it, so a
  server knows its clients and they cannot pose as each other. Only a holder
  of `READ` can set one, and only once.
- Receivers opt in to capabilities with bit 1 of `flags`; buffers still need
  bit 0. What a receiver does not accept is dropped, and of what it accepts
  it gets everything or, with an error, nothing.
- Revoking an endpoint capability ends the wait of every task queued with it
  (`EBADF`). Before, a revoked receiver still got one more message. A call
  that was received is still answered.
- **ABI change:** bytes 27–30 of `Message` are now `cap_rights`. They had to
  be 0, as did `cap_count`.
- A process's capability table grows from 8 to 12 KiB.
- `Exchange` owns the messages in it and returns one that is not received,
  so nothing a message carries can be stored or released twice.
- Boot smoke test 31.1–31.7 runs #83's scenario and the failure paths
  between three processes. In ring-3 checks 82–90, the test program lends a
  capability to a server and uses the one it gets back.
- 31 mutants, all caught. A full derivation tree during a send is not tested.

#### Phase 2.5.2 - Core System Calls and Programs (ADR-0003)
- Real programs: a process owns its address space, and is started from an ELF
  image with `sys_process_spawn` (19). It passes the child one capability.
  `sys_process_wait` (20) tells how a child ended. New errno `ENOEXEC`.
- An exception in ring 3 ends the process that caused it. It used to halt the
  machine.
- Exit and crash free everything: memory, page tables, endpoints, buffers,
  capabilities. Task slots and kernel stacks are used again.
- `lib/elf` judges images, which may come from any program. `lib/userspace` is
  the library programs are written with. `userspace/` holds the programs,
  built and embedded by the kernel's build script (needs `rust-src`).
- Every page is cleared before a program sees it, and no program can map
  memory below 512 GiB, where all address spaces share the kernel's tables.
- The ring-3 self-test program is an ordinary process now, and boot goes on
  after it. CI checks that the boot gets to its end without a panic.
- Boot smoke test 32.1–32.8: exits, 12 kinds of crash, everything a crashed
  program held, more programs than task slots, and a start that runs out of
  memory at each allocation in turn.
- 38 mutants, 37 caught. The other needs real hardware to show.

#### Phases 2.5.1 and 2.5.3 - Init and the First Programs (ADR-0003)
- `userspace/init` is the first program. The kernel starts it when boot is
  done. It starts others, answers their requests, and collects them.
- When init ends, the machine halts: exit code 0 is a shutdown, and anything
  else an error.
- `userspace/worker` gets a log capability from init and lets it do sums.
  `userspace/crasher` uses a null pointer. The worker and init go on.
- Every success criterion of Phase 2 is met.

#### Documentation and Tooling
- README badges: CI, Release, CodeQL, latest release version, license,
  Rust language, and architecture
- ROADMAP.md: current phase updated to Phase 2; tasks 2.1.1 and 2.1.2
  marked complete
- ARCHITECTURE.md: Scheduler abstractions section updated with
  implemented types and file locations; boot sequence annotated with
  v0.1.0 completion status

### Fixed

#### Machines with more than 1 GiB of RAM
- The kernel reset the machine early in boot, without a message, on machines with
  more than 1 GiB of RAM. Its page tables covered only the first GiB, and firmware
  loads the kernel near the end of RAM. They now cover all RAM, up to 512 GiB
  (`MemoryMap::identity_map_end`), and the kernel's frame allocator uses all of it, up
  to the 64 GiB it can track. v0.1.0 has the same fault
- If the kernel is loaded where it cannot map memory, it says so and halts
- CI and the release workflow also boot with 4 GiB; `verify-boot.sh` has `--memory`
- `make-image.sh` works again on macOS versions that refuse `mount -t msdos` without
  root, and leaves no disk attached when it fails

#### Phase 2.5.2 - Found while running programs
- A program could halt the machine: it could set the NT flag, make a system
  call, and leave the flag to whatever task the timer had interrupted, whose
  return then faulted in the kernel.
- Mapping memory lost up to two page-table frames when it ran out of memory
  halfway.
- The kernel heap's lock left interrupts on. A system call that allocates could
  have waited forever for a task that was interrupted while allocating.
- The unit tests did not run in CI. The step failed at linking, and its failure
  was ignored. It runs the tests of the pure crates now, and can fail.

#### Phase 2.4.3 - Stale translations after unmapping
- Unmapping a page did not flush the TLB, so memory of the active address
  space stayed reachable after `unmap_region` had unmapped and freed it.
  Nothing had unmapped memory of a running process before. The rollback of
  a failed `map_region` had the same gap.

#### Phase 2.4.2 - Ring-3 address space across a context switch
- The ring-3 test program's page tables were loaded without telling the
  scheduler, so the program would have resumed with its memory unmapped
  the first time it was switched out. Nothing had triggered it, because no
  other task was runnable while it ran.

#### Phase 2.1.4 - Kernel/User Mode Transition (ring 3 round trip now validated in QEMU)
- Boot: switch to `KERNEL_STACK` in `kernel_entry` before calling
  `kernel_main`, instead of `mov rsp` inside `kernel_main`'s body. The old
  switch left `kernel_main`'s ~34 KiB debug frame addressed above the stack
  top, corrupting the IDT and kernel page tables; this was the real cause of
  the Phase 2.1.2 "hang" (actually a triple fault)
- `BitmapFrameAllocator` never hands out PFN 0: physical address 0 is
  indistinguishable from null under VA == PA, and `AddressSpace::new` was
  receiving a PML4 at PA 0
- `syscall::init` sets `EFER.SCE`; without it ring-3 `syscall` raised #UD
- `kernel_entry`, `kernel_main`, `exception_handler`, and
  `syscall_dispatcher` are `extern "sysv64"`: on `x86_64-unknown-uefi`,
  `extern "C"` is Win64 and read arguments from the wrong registers (every
  exception report printed a garbage vector)
- Exception common stub realigns RSP to 16 bytes before calling the handler
- User smoke-test stub spins with `pause` after SYSRET instead of `hlt`,
  which is privileged and faults at CPL 3

### Known Limitations

- Single core only; no SMP
- Release kernels do not print what programs log (ADR-0007); debug kernels do
- Init does not notice a program that crashes without announcing its end
- No timeouts on IPC: a server that hangs also hangs its callers
- The programs are built into the kernel image; there is no filesystem to load them from
- No drivers in user space, keyboard input, display output or networking

---

## [0.1.0] - 2026-05-16

First tagged release. The kernel boots from UEFI firmware, initialises physical
and virtual memory, enters the kernel proper, and produces observable structured
output over COM1 serial before halting cleanly. Foundation milestone only; see
Known Limitations below.

### Added

#### Phase 1.1 - Bare Metal Boot
- UEFI bootloader (`ferrous-boot`) targeting `x86_64-unknown-uefi`
- Kernel entry point receives typed `BootInfo` from the bootloader
- Private 64 KiB kernel stack with guard page established before kernel entry
- GDT and IDT loaded; 32 CPU exception handlers installed
- Serial output available from the first instruction after UEFI handoff
- Boot identity message: `=== Ferrous Kernel ===` followed by `Hello from Ferrous!`

#### Phase 1.2 - Memory Map
- Physical memory map parsed from UEFI memory descriptors
- Usable RAM regions identified, deduplicated, and reported at boot
- Memory map passed to the kernel via `BootInfo`

#### Phase 1.3.2 - Physical Frame Allocator
- Bitmap-based physical frame allocator covering all usable RAM
- 4 KiB frame allocation and deallocation
- Reports free / total frame counts at initialisation

#### Phase 1.3.3 - Virtual Memory
- Kernel page tables (PML4) built from scratch after `exit_boot_services`
- CR3 loaded with new tables; higher-half kernel alias verified at boot
- 1 GiB identity map and direct-physical map established

#### Phase 1.3.4 - Page Table Management
- `map_4k` and `unmap_4k` for individual 4 KiB page mappings
- Guard page support: unmapped addresses translate to `None`
- Smoke tests verify translate, map, unmap, and guard page behaviour

#### Phase 1.3.5 - Heap Allocator
- Linked-list heap allocator backed by physical frames
- `alloc` crate available in kernel code (`Vec`, `Box`, `String`, `BTreeMap`)
- Smoke tests verify push/index/deref/starts_with on heap-allocated types

#### Phase 1.4.1 - Logging Framework
- `log` crate integration with `SerialLogger` backend
- Log levels ERROR, WARN, INFO, DEBUG routed to COM1
- Format: `[LEVEL] crate: message`

#### Phase 1.4.2 - Panic Handler
- `#[panic_handler]` emits ASCII banner, source location, and message to COM1
- RBP-chain stack trace walker prints raw frame return addresses
- Smoke test verifies handler survives normal execution

#### Phase 1.4.3 - Assertion and Debug Macros (`ferrous-core`)
- `kassert!`, `kassert_eq!`, `kassert_ne!` - panic with expression context on failure
- `kdebug_assert!`, `kdebug_assert_eq!`, `kdebug_assert_ne!` - elided in release builds
- `kunreachable!` and `ktodo!` for path-impossible markers
- Smoke tests verify all nine macro variants

#### Phase 1.4.4 - Serial Console Driver
- `kernel/src/drivers/serial.rs`: production `SerialPort` with configurable baud
  rate (`BaudRate`), framing (`DataBits`, `Parity`, `StopBits`), multi-port
  support (`ComPort`), and typed `SerialError`
- `kernel/src/drivers/console.rs`: `Console` trait (supertrait of `fmt::Write`)
  and `SerialConsole` implementation
- `boot/src/serial.rs`: `BootSerialPort` for the UEFI boot phase; zero-cost
  `Copy` type; mirrors the hardware model without a kernel-crate dependency
- Module-level free functions (`serial_init`, `serial_write_str`, etc.) preserve
  the existing API used by the panic handler and stack-trace walker
- Smoke tests cover `fmt::Write`, non-blocking receive (`try_read_byte`), and
  RX FIFO status (`data_available`)

#### Tooling
- `scripts/make-image.sh`: produces a 64 MiB FAT32 bootable disk image
  (`EFI/BOOT/BOOTX64.EFI`); supports macOS (`hdiutil` + `newfs_msdos`) and
  Linux (`mtools`)
- `scripts/verify-boot.sh`: headless QEMU boot verification; checks all expected
  serial output strings within a configurable timeout; suitable for CI
- GitHub Actions CI: build and boot-verify on every push and pull request
- GitHub CodeQL: static analysis and security scanning

### Known Limitations

- Single core only; no SMP
- No interrupt-driven I/O; all serial I/O is polled
- No keyboard input or display / framebuffer output
- No filesystem or persistent storage
- No networking
- No user-space processes or syscall interface

---

[Unreleased]: https://github.com/iamvirul/ferrous-kernel/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/iamvirul/ferrous-kernel/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/iamvirul/ferrous-kernel/releases/tag/v0.1.0
