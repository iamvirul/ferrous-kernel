# Ferrous Kernel - System Architecture

**Version:** 0.2  
**Date:** 2026-05-16  
**Status:** Phase 2 — Core Kernel Services (in progress)

---

## Overview

This document describes the high-level architecture of Ferrous Kernel, a research-grade operating system kernel written in Rust. It defines the core abstractions, system boundaries, and design principles that guide implementation.

**This document is architectural, not implementation-specific.** Detailed design documents will be created for each subsystem (memory management, capability system, IPC, etc.).

For project goals and design principles, see [CHARTER.md](CHARTER.md).  
For development timeline, see [ROADMAP.md](ROADMAP.md).

---

## Architectural Goals

The Ferrous architecture is designed to achieve:

1. **Memory Safety** - Rust's type system eliminates entire bug classes
2. **Isolation by Default** - Component failures do not cascade
3. **Small Trusted Core** - Minimal privileged code (<50k lines of Rust)
4. **Capability-Based Security** - No ambient authority, explicit access control
5. **Observability First** - Every decision is traceable and explainable
6. **Modern Workload Support** - Containers and microservices as primitives

---

## System Architecture Overview

Ferrous uses a **hybrid microkernel-inspired design** with pragmatic performance considerations:

![alt text](res/system_architecture_overview.png)

### Trust Boundaries

- **Privileged Kernel Core**: Runs in kernel mode (ring 0 on x86_64), handles critical resources
- **User-Space Services**: Run in user mode (ring 3), isolated from kernel and each other
- **IPC Boundary**: The only communication path between isolated components

---

## Core Kernel Components

The privileged kernel core consists of six major subsystems:

### 1. Memory Management

**Responsibility**: Physical and virtual memory allocation, page table management, address space isolation.

**Key Design Principles**:
- Higher-half kernel (kernel at high virtual addresses)
- Per-process address spaces with strong isolation
- NUMA-aware allocation from Phase 1
- Zero-copy optimizations where safe

**Core Abstractions**:
- `AddressSpace` - Per-process virtual memory space
- `PageTable` - Hardware page table management
- `PhysicalFrame` - Physical memory frame allocator
- `VirtualRegion` - Contiguous virtual memory regions

**Memory Safety Guarantees**:
- Rust ownership system prevents use-after-free
- Page table modifications are unsafe but wrapped in safe APIs
- All memory access validated by hardware MMU

**Related Documents**: 
- Detailed design: `docs/MEMORY_ARCHITECTURE.md` (Phase 0 deliverable)

---

### 2. Scheduler

**Responsibility**: Task scheduling, context switching, CPU time accounting, energy-aware decisions.

**Key Design Principles**:
- Energy-aware scheduling (consider power domains, NUMA)
- Preemptive multitasking
- Fairness guarantees for resource groups
- Real-time scheduling classes (future)

**Core Abstractions**:
- `TaskId` / `ProcessId` — opaque newtypes; unforgeable numeric identifiers
- `TaskControlBlock` (`repr(C)`) — saved register state, kernel stack bounds, atomic `TaskState`, priority, time-slice, owner PID (`kernel/src/task/task.rs`)
- `RegisterState` (`repr(C)`) — callee-saved registers + rsp/rip/rflags; field layout fixed for context-switch assembly (Phase 2.2.3)
- `TaskState` — Ready / Running / Blocked / Exiting / Zombie; transitions validated by atomic CAS
- `Process` — one address space, one `CapabilitySpace` and one task, with an atomic `ProcessState`, its parent, and how it ended (`kernel/src/task/process.rs`, ADR-0003)
- Programs — `sys_process_spawn` (19) starts one from an ELF image and passes it a single capability; `sys_process_wait` (20) tells how it ended. Exit and crash take the same path, which frees everything the process held. An exception in ring 3 ends only the process that caused it (`kernel/src/task/program.rs`, `lib/elf`, Phase 2.5.2, ADR-0003)
- User library and programs — `lib/userspace` has the entry point, the panic handler and a safe function for every system call but `sys_cap_delegate`, which needs a pid that programs never learn; programs live in `userspace/` and are embedded by `kernel/build.rs`
- `CapabilitySpace` — a process's fixed 256-slot `CapabilityTable` behind its own `IrqSpinLock`, built in place on the heap, with per-error denial counters and `cap.*` trace events. Lookups copy the entry out and check its derivation node is live before objects are resolved. `mint_into` is the only way to create a root capability; `derive`/`delegate` (needs `GRANT`) create children with rights ⊆ the parent's; `remove` drops one copy; `revoke` kills a capability and every descendant in any process (`kernel/src/cap/`, Phases 2.3.1–2.3.2, ADR-0005, ADR-0010)
- `DerivationTree` — global fixed pool of 4096 generation-tagged nodes, one per capability instance. Revocation frees a subtree, then any ancestors left unheld and childless, in one iterative O(subtree + reclaimed ancestors) pass bounded by the pool; holders' slots are cleared lazily (`lib/cap`, ADR-0010)
- Process registry — fixed 64-entry pid → `Arc<Process>` table with monotonic, never-reused pids. `registry::current()` is the process owning the running task (`scheduler::current_owner`), so the caller of a syscall comes from the scheduler, never from user input (`kernel/src/task/registry.rs`, Phase 2.3.3, ADR-0011)
- Capability syscalls 4–8 — `sys_cap_info` / `derive` / `delegate` / `revoke` / `remove` take a `CapHandle` and `u32` rights, reject malformed arguments rather than masking them, and map every `CapError` to an errno that carries no kernel object identity (`EBADF` for any handle that is not a live capability of the caller). Cross-process delegation counts against a 128-entry received quota, so a target always keeps 127 slots of its own (`kernel/src/syscall/cap.rs`, ADR-0011)
- Initial capabilities — every registered process starts with a capability to itself and nothing else; init (pid 1, created once per boot) also gets the frame-allocation, endpoint-creation, debug-log and device roots from the constant `INIT_MANIFEST`. `registry::create` takes no capability argument, so all other authority is delegated. `sys_log` requires a `DebugLog` capability and prints one escaped line per call (`lib/cap/src/manifest.rs`, `kernel/src/task/registry.rs`, Phase 2.3.4, ADR-0012)
- `Capability` / `CapHandle` / `Rights` / `ObjectRef` — pure, host-tested capability types: a typed object reference plus rights, named by user space via a generation-tagged slot handle (`lib/cap`, ADR-0005)
- `Scheduler` — single-CPU strict FIFO round-robin with a fixed slice (`TIME_SLICE_TICKS = 10`). The policy is the pure, host-tested `ferrous_sched::RoundRobin`; the kernel owns a static task table (`TaskId` = slot) and switches only after releasing the scheduler lock (`kernel/src/sched/scheduler.rs`, Phase 2.2.2, ADR-0004)
- `RunQueue` — fixed-capacity (256) FIFO ring buffer of `TaskId` handles (never TCBs); enqueue / dequeue / remove / is_empty, duplicate enqueue rejected; the scheduler must also never enqueue the running task, since the queue cannot see it (`lib/sched`, Phase 2.2.1). Single global queue today; per-CPU queues with SMP
- `IrqSpinLock` — spinlock that masks interrupts while held; guards data shared with IRQ handlers, such as `SharedRunQueue`. A per-CPU nesting count (`ferrous_core::irq::IrqNesting`) restores IF only when the last guard drops, in any drop order (`kernel/src/sync`, Phase 2.2.1)
- `ResourceGroup` — CPU time accounting and limits (Phase 2+)

**Implementation status**: `TaskControlBlock` and `Process` defined (Phase 2.1.1 / PR #145). Run queue and `IrqSpinLock` implemented (Phase 2.2.1); context switch implemented (Phase 2.2.3, ADR-0008: `switch_to` with TSS.RSP0 and conditional CR3); round-robin scheduler implemented (Phase 2.2.2, ADR-0004: `sched::scheduler` with `schedule`, `yield_now`, `block_current` / `wake`, `exit_current`, and the `scheduler_tick` + `preempt_if_needed` timer hook); timer interrupts live (Phase 2.2.4, ADR-0009: 8259 PIC remapped to 32–47, 8254 PIT at 100 Hz, IRQ0 drives `scheduler_tick` then `preempt_if_needed`; ring-0 GS always holds `CpuLocal`; per-task interrupt intent saved by `switch_to`); idle task and timed sleep implemented (Phase 2.2.5, ADR-0004 §5: permanent HLT idle that the timer preempts, `sleep_ticks` woken by `scheduler_tick`, `idle_percent`).

**Scheduling Decisions**:
- All scheduling decisions generate observability events
- Context switches are traceable with causality chains
- CPU time accounting is always enabled

**Energy Considerations**:
- Schedule tasks on cores in appropriate power states
- NUMA-aware scheduling (prefer local memory access)
- Heterogeneous compute support (future: big.LITTLE)

**Related Documents**:
- Detailed design: `docs/SCHEDULER_ARCHITECTURE.md` (Phase 2)

---

### 3. IPC (Inter-Process Communication)

**Responsibility**: Message passing between isolated components, shared memory with capability control.

**Key Design Principles**:
- Message passing is the primary communication mechanism
- Zero-copy transfers where possible
- Synchronous and asynchronous messaging
- Causality tracking for observability

**Core Abstractions**:
- `Endpoint` — a FIFO of tasks blocked sending or receiving; senders block until a receiver takes the message, so it holds no messages. States Open, Waiting and Closed. The kernel keeps up to 128 in a generation-checked `ObjectTable` (`lib/ipc`, `kernel/src/ipc/`, Phase 2.4.1, ADR-0006)
- `Message` — fixed 128-byte `repr(C)` ABI type: label, kernel-set badge, six words, four capability slots and one buffer reference (`lib/ipc`, ADR-0006)
- Badges — a number that a server puts in the endpoint capability it gives a client. The kernel stamps it on every message sent with that capability, so the server knows which client it came from (`lib/cap`, Phase 2.4.4, ADR-0015)
- `Channel` — two endpoints, one per direction, that close together (`lib/ipc`, ADR-0006)
- `Exchange` — one message slot per task, how each wait ended, and which caller each task must answer. A server that receives again or ends without answering lets its caller go with `EPIPE` (`lib/ipc`, Phase 2.4.2, ADR-0013)
- Message buffers — up to 64 KiB, one owner at a time. Sending one unmaps it from the sender and maps it read-only in the receiver, at the same address, without copying. Under a page, the sender may ask for a copy and keep its own. Receivers opt in. 64 buffers in a reserved window with guard pages (`lib/ipc/src/buffer.rs`, `kernel/src/ipc/buffer.rs`, Phase 2.4.3, ADR-0014)
- `SharedMemory` - Deliberately shared memory regions (not implemented)

**Message Passing Model**:
- Send/receive operations require endpoint capabilities
- Messages can carry up to four capabilities, copied with the rights the sender chooses. Receivers opt in, and get all or none. The message holds them on the way, so they do not depend on the sender, and revocation reaches them
- Revoking an endpoint capability ends the wait of every task queued with it
- Send, receive and call block (implemented); a task queues and blocks in one interrupt-disabled scope, so its wake-up cannot be lost
- Each of them can have a time limit, and 0 means not to wait at all (flag `IPC_TIMEOUT`, [ADR-0019](adr/ADR-0019-services-and-timeouts.md)). Without one, they wait as long as it takes

**Safety Guarantees**:
- Message buffers are type-safe (Rust types)
- Endpoint capabilities cannot be forged
- Shared memory access controlled by capabilities

**Related Documents**:
- Detailed design: `docs/IPC_ARCHITECTURE.md` (Phase 0 deliverable), superseded in part by [ADR-0006](adr/ADR-0006-ipc-mechanism.md) and [ADR-0013](adr/ADR-0013-synchronous-send-receive-call.md)

---

### 4. Capability System

**Responsibility**: Access control, resource authorization, capability derivation and revocation.

**Key Design Principles**:
- **No ambient authority** - All access requires explicit capability
- Capabilities cannot be forged or guessed
- Capabilities can be derived with restrictions
- Revocation is always possible

**Core Abstractions**:
- `Capability` - Kernel-only value: typed object reference (`ObjectRef`) plus a `Rights` mask; never visible to user space
- `CapabilityTable` - Fixed 256-slot per-process table; slot 0 is the permanent null slot
- `CapHandle` - Opaque user-space handle: slot index plus slot generation, so stale handles are rejected
- `Resource` - Resource tagged with capability requirements

**Capability Types**:
- **Object Capabilities**: Grant access to specific resources (files, devices, endpoints)
- **Process Capabilities**: Control process lifecycle (kill, suspend, migrate)
- **System Capabilities**: System-wide operations (create resource groups, allocate memory)
- **Derived Capabilities**: Restricted subsets of parent capabilities

**Security Model**:
- Capability derivation rules are explicit and auditable
- Capability revocation invalidates all derived capabilities
- Capability transfer through IPC is explicit and logged

**Related Documents**:
- Detailed design: `docs/CAPABILITY_SYSTEM.md` (Phase 0 deliverable)
- Data structures: [ADR-0005](adr/ADR-0005-capability-data-structures.md) (capability value, per-process table, handles, generations)

---

### 5. Observability System

**Responsibility**: Structured event tracing, metrics collection, causality tracking, performance diagnostics.

**Key Design Principles**:
- **Observability is built-in, not bolted on**
- Zero overhead when disabled (compiled out)
- Structured events with typed payloads
- Causality tracking through message passing

**Core Abstractions**:
- `Event` - Structured event (syscall, scheduling, IPC, etc.)
- `Trace` - Causality-linked event chain
- `Metric` - Counter/gauge/histogram metrics
- `Observer` - Event sink (serial, in-memory buffer, network export)

**Event Categories**:
- **Syscall Events**: Entry/exit, parameters, return values
- **Scheduling Events**: Task switch, wakeup, blocking
- **IPC Events**: Send/receive, capability transfer
- **Memory Events**: Allocation, page faults, memory pressure
- **Security Events**: Capability grant/revoke, access denied

**Export Formats**:
- Structured binary format (zero-copy)
- OpenTelemetry compatibility (future)
- Human-readable logging (development)

**Performance**:
- Events are generated synchronously (no async overhead)
- Observers can be hot-swapped
- Full tracing overhead target: <5%

**Related Documents**:
- Detailed design: `docs/OBSERVABILITY_ARCHITECTURE.md` (Phase 4)

---

### 6. Boot and Initialization

**Responsibility**: Early boot sequence, hardware initialization, kernel startup, first user-space process.

**Key Design Principles**:
- UEFI boot (modern firmware interface)
- Minimal boot-time dependencies
- Clear initialization order
- Boot failures are explicit and traceable

**Boot Sequence** (high-level):
1. UEFI handoff to kernel entry point — **complete (v0.1.0)**
2. Early CPU initialization (GDT, IDT, exception handlers) — **complete (v0.1.0)**
3. Memory map parsing and physical memory setup — **complete (v0.1.0)**
4. Virtual memory initialization (page tables) — **complete (v0.1.0)**
5. Kernel heap allocation setup — **complete (v0.1.0)**
6. Serial console driver and structured logging — **complete (v0.1.0)**
7. Interrupt subsystem initialization — **complete (Phase 2.2.4)**
8. Core subsystems initialization (scheduler, IPC, capabilities) — **complete (Phases 2.2–2.4)**
9. Self-tests, in every build — **complete**
10. Load and execute init (`userspace/init`), which starts the other programs. The machine halts when it ends — **complete (Phase 2.5, ADR-0003)**

**Core Abstractions**:
- `BootInfo` - Boot-time information (memory map, firmware tables)
- `EarlyAllocator` - Bootstrap memory allocator
- `program::start_init` - Starts init in the process that holds the initial capabilities (`kernel/src/task/program.rs`)

**Related Documents**:
- Detailed design: `docs/BOOT_ARCHITECTURE.md` (Phase 0 deliverable)

---

## User-Space Interface

### System Call Interface

Ferrous provides a capability-based system call interface:

**Core System Calls**:
- `ipc_send(endpoint, message)` - Send message to endpoint (implemented)
- `ipc_receive(endpoint, buffer)` - Receive message from endpoint (implemented)
- `ipc_call(endpoint, message, reply)` - Send and wait for the answer (implemented)
- `ipc_reply(message)` - Answer the call received last (implemented)
- `grant(capability, process)` - Transfer capability to process
- `revoke(capability)` - Revoke capability
- `derive(capability, restrictions)` - Create restricted capability
- `endpoint_create(factory)` - Create new IPC endpoint (requires `EndpointFactory`; implemented)
- `endpoint_close(endpoint)` - Close an endpoint for everyone (requires `CONTROL`; implemented)
- `create_resource_group(caps)` - Create resource group (requires capability)
- `yield()` - Voluntary context switch (implemented)
- `exit(status)` - Terminate process (implemented)

**Memory System Calls**:
- `map(region, flags)` - Map memory region (requires capability)
- `unmap(region)` - Unmap memory region
- `share_memory(size, caps)` - Create shared memory region

**Process System Calls**:
- `spawn(frames, image, gift)` - Create new process with one capability (requires `FrameAllocator`; implemented)
- `wait(process)` - Wait for process termination (requires `READ`; implemented)
- `kill(process, signal)` - Send signal to process (requires capability)

**Design Philosophy**:
- System calls are capability-gated (no ambient authority)
- Return values are always explicit (`Result<T, Error>`)
- System calls generate observability events
- No "root" user - all access through capabilities

---

## Isolation and Fault Containment

### Process Isolation

**Address Space Isolation**:
- Each process has independent virtual address space
- Hardware MMU enforces isolation
- Kernel memory is inaccessible to user-space
- Shared memory is explicit and capability-controlled

**Capability Isolation**:
- Processes cannot access resources without capabilities
- Capabilities cannot be forged: they live only in kernel-held per-process tables, and user space holds only handles into its own table (ADR-0005)
- Cross-process capability transfer is explicit and audited

### Service Isolation

**User-Space Services** (drivers, filesystems, etc.):
- Run in separate address spaces
- Communicate only via IPC
- Cannot directly access hardware without kernel-granted capabilities
- Failures do not affect kernel or other services

**Fault Containment**:
- Service crash → process termination, no kernel panic (implemented, ADR-0003)
- Kernel can restart service (Phase 3)
- Dependent services receive error notifications via IPC
- State recovery mechanisms (Phase 3)

**Restart Infrastructure** (Phase 3):
- Service monitoring framework
- Automatic restart policies
- Dependency tracking
- State recovery protocols

---

## Security Architecture

### Capability-Based Security Model

**No Ambient Authority**:
- No process has default access to anything
- All access requires explicit capability
- No "root" user or superuser privileges
- Capabilities are the only authorization mechanism

**Capability Properties**:
- **Unforgeable**: Cryptographic tokens, cannot be guessed
- **Delegatable**: Can be transferred or derived
- **Revocable**: Can be invalidated by issuer
- **Auditable**: All operations are logged

**Capability Derivation**:
- Parent capabilities can be restricted to create child capabilities
- Example: Full filesystem capability → read-only capability for specific directory
- Derived capabilities are tracked (revocation cascades)

**Capability Revocation**:
- Issuer can revoke capability at any time
- All derived capabilities are invalidated
- In-use capabilities are marked for revocation (lazy cleanup)
- Observability events generated for all revocations

### Security Boundaries

**Kernel Boundary**:
- Kernel code runs in privileged mode (ring 0)
- User-space cannot execute privileged instructions
- System call interface is the only entry point
- All kernel entry points validate capabilities

**Process Boundary**:
- Processes cannot access each other's memory
- Process isolation enforced by hardware MMU
- IPC is the only cross-process communication mechanism

**Service Boundary**:
- Services run in user-space
- Services cannot access hardware directly
- Hardware access requires kernel-granted capabilities
- Service failures are contained

---

## Resource Management

### Resource Groups

**Concept**: Resource groups are first-class kernel primitives for container-like isolation (Phase 4).

**Resource Types**:
- **CPU**: Time limits, CPU affinity, scheduling priority
- **Memory**: Limits, accounting, pressure notifications
- **I/O**: Bandwidth limits, I/O priority
- **Network**: Bandwidth limits, network namespaces

**Capability Model**:
- Creating resource groups requires system capability
- Processes are assigned to resource groups
- Resource usage is attributed to groups
- Observability events track resource consumption

### Memory Management

**Physical Memory**:
- NUMA-aware allocation
- Frame allocator (buddy system or bitmap)
- Memory pressure detection and notification

**Virtual Memory**:
- Per-process address spaces
- Higher-half kernel mapping
- Memory mapping capabilities control access
- Page fault handling with observability

**Memory Safety**:
- Rust ownership prevents use-after-free
- All memory access validated by hardware
- Kernel heap allocator is safe (when used correctly)

---

## Concurrency and Synchronization

### Kernel Concurrency Model

**Multi-Core Support**:
- Per-CPU data structures (run queues, local allocators)
- Lock-free algorithms where possible
- Spinlocks for short critical sections
- No global kernel lock

**Synchronization Primitives**:
- `Mutex<T>` - Mutex with Rust ownership
- `SpinLock<T>` - Spinlock for interrupt contexts
- `Atomic<T>` - Atomic operations
- `Channel` - Async message passing

**Safety Guarantees**:
- Rust's type system prevents data races in safe code
- Unsafe synchronization code is isolated and audited
- Deadlock detection in debug builds (future)

### User-Space Concurrency

**Threads** (future):
- Threads share address space and capabilities
- Thread-local storage supported
- Synchronization via kernel-provided primitives

**Processes**:
- Processes are isolated (separate address spaces)
- Communication via IPC only
- No shared memory without explicit capabilities

---

## Hardware Abstraction

### Architecture Support

**Primary Target**: x86_64 (amd64)
- UEFI boot
- APIC (Advanced Programmable Interrupt Controller)
- HPET or APIC timer
- Modern CPU features (SMEP, SMAP, NX bit)

**Future Targets**:
- ARM64 (aarch64) - Planned
- RISC-V - Exploratory

### Device Access

**Registers** ([ADR-0016](adr/ADR-0016-driver-hardware-access.md), `kernel/src/io/`, Phase 3.1.1):
- A capability names a range of I/O ports or of device memory pages. `sys_cap_derive_part` (21) makes one for a part of it, never for more
- `sys_io_attach` (22) lets the calling process use it. After that, its program accesses the registers directly, and the CPU enforces the limits: ports with the I/O permission bitmap in the TSS, which follows the running task, and device memory with page tables, uncached and never executable
- Revoking a capability ends the access of everyone who attached it or a copy of it, before the system call returns. Removing one ends only the caller's own; copies that were passed on keep working. An access that no live attachment allows ends the program
- Every attachment and its end is logged (`io.attach`, `io.detach`). Single register accesses are not, because the kernel does not see them

**Which devices there are** ([ADR-0017](adr/ADR-0017-device-table.md), `kernel/src/io/devices.rs`, `lib/acpi`, Phase 3.1.2):
- At boot, the kernel fills a table from UEFI (the screen), ACPI's static tables (the keyboard controller) and its own use (the serial port). It refuses memory, and registers that control the whole machine. Firmware tables are checked like any outside input
- Init starts with the authority to open devices. `sys_device_open` (23) gives a capability to the registers, or the interrupt, of a given kind. It is a child of the authority, so revoking that takes back everything opened with it
- There is no other way: `mint_into` refuses hardware. No driver runs yet; the first is the serial driver (#112)

**DMA (Direct Memory Access)**:
- DMA buffers are capability-controlled
- Kernel manages DMA buffer allocation
- Safety guarantees: Rust ownership + capability checks

**Interrupts** ([ADR-0018](adr/ADR-0018-interrupts-for-drivers.md), `kernel/src/ipc/interrupts.rs`, Phase 3.1.3):
- The device table also lists the interrupts of the serial port and the keyboard. `sys_interrupt_bind` (24) sends one to an endpoint of the driver, as an empty message with a badge that the driver chose. So a driver waits for its device and its clients with the same `sys_ipc_receive`, and the device comes first
- When the interrupt comes, its line is masked, until the driver calls `sys_interrupt_acknowledge` (25). Neither a device that goes on asking nor a driver that does not answer can keep the CPU from anything else
- A binding ends, and the line is masked, together with either capability, the endpoint or the process
- The controllers are the two 8259s that the timer uses. The I/O APIC comes with PCI devices or a second CPU

**What drivers say** ([ADR-0019](adr/ADR-0019-services-and-timeouts.md), `lib/service`, `ferrous_userspace::service`, Phase 3.1.5):
- A driver is a service: a program that answers calls at one endpoint. What every service is asked (`Ping`, `ShutDown`, `Write`), what it answers, and how it says that it failed, is in one pure crate that both sides use. The rest is up to each service
- The badge says who is asking: the supervisor, the kernel with an interrupt, or a client. Only the supervisor can end a service
- Sending, receiving and calling can have a time limit, so nobody hangs together with a service that does

---

## Observability Integration

### Event Generation

**All Kernel Operations Generate Events**:
- System call entry/exit
- Scheduling decisions
- IPC operations
- Memory allocations
- Capability operations
- Hardware interrupts

**Event Structure**:
- Timestamp (high-resolution)
- Event type (typed enum)
- Process/thread context
- Causality chain (linked to previous events)
- Payload (typed, structured data)

### Causality Tracking

**Message Passing Enables Causality**:
- Each IPC message carries causality context
- Events linked through message chains
- Request tracing across service boundaries
- Distributed tracing support (future)

**Use Cases**:
- Debug performance issues across components
- Security audit trails
- Resource usage attribution
- Failure analysis

---

## Implementation Constraints

### Rust-Specific Considerations

**no_std Environment**:
- Kernel runs in `no_std` (no standard library)
- Custom allocator required
- Core library (`lib/core`) provides essential utilities

**Unsafe Code Guidelines**:
- Unsafe code <5% of codebase
- Every unsafe block requires safety comment
- Unsafe code isolated behind safe abstractions
- Public APIs are safe

**Memory Safety**:
- Safe Rust code has zero memory safety bugs
- Unsafe code is minimal and audited
- All unsafe invariants documented

### Performance Constraints

**Performance Targets** (later phases):
- Syscall latency: Competitive with Linux
- IPC throughput: Competitive with seL4
- Context switch overhead: <1μs
- Observability overhead: <5% when enabled

**Early Phases Priority**:
- Correctness first
- Performance follows
- Features last

---

## Design Evolution

### Phase 0: Foundation & Design — COMPLETE (Q1 2026)
- Architecture document (this document)
- Detailed subsystem designs
- ADR template and initial ADRs

### Phase 1: Proof of Life — COMPLETE (Q2-Q3 2026)
- Basic boot and memory management
- No user-space yet
- Foundation for all subsystems

**Completed milestones:**
- 1.1 Bare Metal Boot — UEFI entry, serial output, GDT, IDT, exception handlers
- 1.2 Runtime Setup — kernel stack, GDT, IDT, basic exception handling
- 1.3 Memory Management Foundation — Memory map parsing, physical frame allocator, virtual memory setup, page table management, and kernel heap allocator
- 1.4 Core Infrastructure — Structured logging, enhanced panic handler with stack traces, assertion/debug macros, and serial console driver

### Phase 2: Core Kernel
- Scheduler, IPC, capabilities
- First user-space process
- Basic isolation working

### Phase 3: Isolation
- User-space drivers
- Fault containment proven
- Service restart infrastructure

### Phase 4: Modern Workloads
- Resource groups as primitives
- Observability pipeline
- Container-like abstractions

### Phase 5: Validation
- Performance benchmarks
- Security audits
- Formal verification (exploratory)

---

## Related Documents

**Must Read Before Implementation**:
- [CHARTER.md](CHARTER.md) - Project goals and principles
- [ROADMAP.md](ROADMAP.md) - Development timeline

**Detailed Design Documents** (Phase 0 deliverables):
- `docs/MEMORY_ARCHITECTURE.md` - Memory management design
- `docs/CAPABILITY_SYSTEM.md` - Capability system design
- `docs/IPC_ARCHITECTURE.md` - IPC mechanism design
- `docs/BOOT_ARCHITECTURE.md` - Boot process design

**Future Documents**:
- `docs/SCHEDULER_ARCHITECTURE.md` - Scheduler design (Phase 2)
- `docs/OBSERVABILITY_ARCHITECTURE.md` - Observability design (Phase 4)

**Policy Documents**:
- `docs/UNSAFE_GUIDELINES.md` - Unsafe Rust policy
- `docs/adr/` - Architecture Decision Records

---

## Architecture Decision Records (ADRs)

Major architectural decisions are documented in ADRs:

- ADR location: `docs/adr/`
- ADR template: `docs/adr/template.md` (Phase 0 deliverable)
- All core subsystem designs require ADRs
- ADRs link to this architecture document

---

## Summary

Ferrous Kernel is designed as a **hybrid microkernel-inspired system** with:

- **Small trusted core** (<50k lines of Rust) handling memory, scheduling, IPC, and capabilities
- **User-space services** for drivers, filesystems, and system services
- **Capability-based security** with no ambient authority
- **Built-in observability** making every decision traceable
- **Fault isolation** preventing cascading failures
- **Modern workload primitives** for container-like isolation

This architecture prioritizes **correctness and safety** over features, enabling a research platform for exploring what modern kernel design can achieve.

---

**Next Steps**: 
1. Implement Phase 2 core services (scheduler, IPC, capabilities)
2. Transition from a single boot task to a multi-tasking environment
3. Develop the first user-space process and syscall interface
4. Iterate on architecture based on implementation experience

---

**Document Status**: This is a living document. As implementation progresses, the architecture will evolve. All changes should be reflected in ADRs and updated design documents.

