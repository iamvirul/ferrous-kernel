# Architecture Decision Records (ADRs)

This directory contains Architecture Decision Records (ADRs) for Ferrous Kernel. ADRs document important architectural decisions, their context, and consequences.

---

## What is an ADR?

An Architecture Decision Record is a document that captures an important architectural decision made along with its context and consequences. ADRs help:

- **Document decisions** for future reference
- **Understand rationale** behind design choices
- **Track alternatives** that were considered
- **Communicate decisions** to the team
- **Learn from the past** when revisiting decisions

---

## When to Create an ADR?

Create an ADR for:

- **Changes to core abstractions** (memory, scheduling, IPC, capabilities)
- **New subsystems or major components**
- **Performance vs. safety tradeoffs**
- **Security-critical designs**
- **Public API changes**
- **Major design choices** that affect the architecture

**Don't create an ADR for:**
- Minor implementation details
- Bug fixes
- Simple feature additions that don't change architecture
- Decisions that are clearly documented elsewhere

---

## ADR Process

1. **Propose**: Create a GitHub issue using the [ADR Proposal template](../../.github/ISSUE_TEMPLATE/adr-proposal.md) OR write ADR proposal using the [template](template.md)
2. **Discuss**: Review in GitHub issue or pull request, align with [CHARTER.md](../CHARTER.md) principles
3. **Decide**: Accept, reject, or modify the ADR (update issue/ADR status)
4. **Document**: Create ADR document from template, link from GitHub issue
5. **Update**: Update ADR status as implementation progresses, link implementation issues/PRs

---

## ADR Naming Convention

ADRs are numbered sequentially and given descriptive titles:

- **Format**: `ADR-XXXX-short-title.md`
- **Numbering**: Sequential (0001, 0002, 0003, ...)
- **Title**: Short, descriptive title (kebab-case)
- **Example**: `ADR-0001-physical-memory-allocator-choice.md`

---

## ADR Status

ADRs have the following statuses:

- **Proposed**: Under discussion, not yet accepted
- **Accepted**: Decision made, ready for implementation
- **Rejected**: Decision was not accepted (alternative chosen)
- **Deprecated**: Decision is no longer relevant or was replaced
- **Superseded**: Replaced by a newer ADR

---

## Using the Template

1. Copy `template.md` to `ADR-XXXX-short-title.md`
2. Fill in all sections (remove "Example:" placeholders)
3. Set initial status to "Proposed"
4. Submit for review
5. Update status as decision progresses

---

## Index of ADRs

| Number | Title | Status | Date |
|--------|-------|--------|------|
| ADR-0001 | [Kernel Entry Point Handoff and UEFI Boot Services Exit Strategy](ADR-0001-kernel-entry-point-handoff.md) | Approved | 2026-03-01 |
| ADR-0002 | [Kernel and User Mode Transition Mechanism](ADR-0002-kernel-user-mode-transition.md) | Accepted | 2026-05-27 |
| ADR-0003 | [Process Model and User Programs](ADR-0003-process-model.md) | Accepted | 2026-12-25 |
| ADR-0004 | [Scheduler Algorithm and Run Queue](ADR-0004-scheduler-algorithm.md) | Accepted | 2026-11-24 |
| ADR-0005 | [Capability Data Structures](ADR-0005-capability-data-structures.md) | Accepted | 2026-12-09 |
| ADR-0006 | [IPC Mechanism: Endpoints, Channels and Messages](ADR-0006-ipc-mechanism.md) | Accepted | 2026-12-22 |
| ADR-0007 | [System Call ABI and Dispatch](ADR-0007-system-call-abi-and-dispatch.md) | Accepted | 2026-11-24 |
| ADR-0008 | [Context Switch Mechanism](ADR-0008-context-switch-mechanism.md) | Accepted | 2026-11-24 |
| ADR-0009 | [Timer Interrupts and Preemption (PIC + PIT)](ADR-0009-timer-interrupts.md) | Accepted | 2026-11-24 |
| ADR-0010 | [Capability Derivation, Delegation and Revocation](ADR-0010-capability-derivation-delegation-revocation.md) | Accepted | 2026-12-09 |
| ADR-0011 | [Capability System Calls and the Process Registry](ADR-0011-capability-syscalls-and-process-registry.md) | Accepted | 2026-12-09 |
| ADR-0012 | [Initial Capability Space for Processes](ADR-0012-initial-capability-space.md) | Accepted | 2026-12-22 |
| ADR-0013 | [Synchronous Send, Receive and Call](ADR-0013-synchronous-send-receive-call.md) | Accepted | 2026-12-22 |
| ADR-0014 | [Message Buffers](ADR-0014-message-buffers.md) | Accepted | 2026-12-23 |
| ADR-0015 | [Capabilities in Messages and Endpoint Badges](ADR-0015-ipc-capabilities.md) | Accepted | 2026-12-25 |
| ADR-0016 | [Hardware Access for Drivers](ADR-0016-driver-hardware-access.md) | Accepted | 2027-01-01 |
| ADR-0017 | [The Device Table, and Who Gets Hardware First](ADR-0017-device-table.md) | Accepted | 2027-01-01 |
| ADR-0018 | [Device Interrupts as Messages to Drivers](ADR-0018-interrupts-for-drivers.md) | Accepted | 2027-01-02 |
| ADR-0019 | [What Services Are Asked, and Waiting With a Limit](ADR-0019-services-and-timeouts.md) | Proposed | 2027-01-02 |

---

## Related Documents

- [CHARTER.md](../CHARTER.md) - Design principles and project goals
- [ARCHITECTURE.md](../ARCHITECTURE.md) - System architecture overview

---

## References

- [ADR GitHub Repository](https://github.com/joelparkerhenderson/architecture-decision-record) - ADR format and best practices
- [Documenting Architecture Decisions](https://cognitect.com/blog/2011/11/15/documenting-architecture-decisions) - Michael Nygard's original ADR blog post

---

**Last Updated:** 2027-01-01

