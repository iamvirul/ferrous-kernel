# ADR-0010: Capability Derivation, Delegation and Revocation

**Status:** Accepted  
**Date:** 2026-12-09  
**Deciders:** iamvirul  
**Tags:** phase-2, capabilities, security, revocation

---

## Context

ADR-0005 (2.3.1, #76) fixed the capability value, the 256-slot per-process
`CapabilityTable` and the generation-tagged `CapHandle`. It deliberately left three things
to 2.3.2 (#77): the derivation-link layout, the revocation traversal and delegation. It
also committed to one rule this ADR must keep: *there are no untracked copies*. Every
capability other than a freshly minted one is created by derivation or delegation, so
revocation can always find it.

#77 asks for:
- `derive(parent, rights)`, where the new rights are a subset of the parent's;
- `delegate(cap, target_process)`, which copies a capability into another process's table
  and requires `GRANT`;
- `revoke(cap)`, which invalidates the capability *and all its descendants* (children of
  children too) in bounded time with no unbounded recursion. Revocation must be atomic with
  respect to lookup.

The hard part is that **delegation puts descendants in other processes' tables.** Revoking
a capability that init delegated to a driver must reach the driver's table. That raises
three questions:

- How does revocation find capabilities across tables?
- Which locks does it take?
- How does it stay bounded?

The current state of the kernel:
- There is no process registry yet. `Process` values are created standalone, and looking
  up a pid comes with 2.3.3/2.3.4.
- `CapabilitySpace` (2.3.1) is a per-process `IrqSpinLock<Box<CapabilityTable>>`. Lookups
  copy the capability out and release the lock before the object is resolved.
- The kernel is single-CPU; SMP is Phase 3.

**Related GitHub Issues:**
- Implements design for: #77 (2.3.2 Capability Derivation and Delegation)
- Depends on: #76 / ADR-0005 (capability data structures)
- Blocks: #78 (2.3.3 capability syscalls), #79 (2.3.4 initial capability space),
  #83 (2.4.4 IPC capability transfer)

---

## Decision

**Decision:**
> The derivation tree lives in **one global, fixed-size `DerivationTree`** of nodes, not
> in the per-process tables. Each occupied table slot records the `NodeId` (index plus
> generation) of its node. **Revocation runs only on the tree.** It frees the node and its
> whole subtree in one iterative, O(subtree) pass, bumping each node's generation.
> Capabilities held in any table become invalid **at that moment**, because every
> lookup checks that its node is still live. Their slots are cleared lazily, the next time
> they are touched. No operation ever holds two capability-table locks.

The tree is a pure, host-tested type in `ferrous-cap`. The kernel keeps one instance
behind an `IrqSpinLock`.

### 1. The derivation tree

```rust
pub const DERIVATION_NODES: usize = 4096;      // system-wide capability limit

pub struct NodeId { index: u16, generation: u32 }

struct Node {
    generation: u32,
    state: NodeState,        // Free | Live { held: bool }
    parent: u16,             // NIL = u16::MAX for a root
    first_child: u16,
    next_sibling: u16,       // also the free-list link while Free
    prev_sibling: u16,       // O(1) unlink
}
pub struct DerivationTree<const N: usize> { nodes: [Node; N], free_head: u16, live: usize }
```

- **One node per capability instance.**
  - Minting creates a *root* node.
  - `derive` and `delegate` create a *child* of the source capability's node.
  - A node is identified by `NodeId`. Its generation is bumped when the node is freed, so
    a stale `NodeId` is never live again. A node whose generation would wrap is retired,
    the same rule ADR-0005 uses for slots.
- **Children** form an intrusive, doubly linked sibling list, so unlinking is O(1).
  Free nodes are threaded through `next_sibling` as a free list, so allocation is O(1).
- **About 16 bytes per node, 64 KiB in total**, in a statically initialized table. 4096
  nodes is a system-wide bound: 16 full 256-slot tables. Exhaustion is the error
  `TreeFull`, never a panic.
- **Liveness** is `is_live(node)`: the slot is `Live` and the generations are equal. It
  costs O(1).

#### The `held` flag and deleting a parent

A live node is *held* while a table slot contains it. Two operations end that.

**`release(node)`** is the plain delete (`remove`) of one capability. The node is freed.
- If the node has no children, that is all.
- If the node still has children, it is **spliced out**: its children take its place in
  its parent's child list, or become roots if it was a root. Its descendants stay valid,
  and revoking any of its ancestors still reaches them. The cost is O(its children).
- This is the "hand off and forget" case: init delegates a capability to a service and
  then deletes its own copy, and the service keeps working.

**`revoke(node)`** frees the node and its entire subtree.

The invariant is that **every live node is held**: by a table slot or, since
[ADR-0015](ADR-0015-ipc-capabilities.md), by a message in transit. The pool therefore never
holds more nodes than there are capabilities in tables and in messages. A table has 255 slots,
and messages carry at most 256 capabilities in total (64 tasks × 4). One process can take 255
nodes from the pool with its table, plus those its messages carry until they are received.

*Amended in Phase 2.3.3 (PR #181).* `release` first kept a node with children as an
**unheld interior node**. Nothing could name such a node: only its holder could revoke it,
and the holder had let go. It only used pool capacity. A process could derive from its
newest capability, remove the previous one, and repeat, building an unbounded chain of
interior nodes while holding three slots, until the shared pool was full and every
process got `TreeFull`. Splicing keeps every observable behaviour except that count. The
revoke count now covers held nodes only.

#### Revocation traversal (bounded, iterative)

```text
cur = r
loop:
    while cur has a first_child: cur = first_child      # descend to a leaf
    parent = cur.parent
    unlink cur from parent's child list; free cur (bump generation); count += 1
    if cur == r: break
    cur = parent                                         # climb one edge and descend again
cascade-free r's former parent chain while unheld and childless
```

Each edge is walked down once and up once, and the cascade then frees at most one
ancestor per level. The cost is therefore **O(subtree size + reclaimed ancestors) ≤ 4096
steps**, because the two sets are disjoint nodes of one pool. There is no recursion and
no allocation, and it never touches a capability table. The returned count covers the
subtree only.

### 2. Slots carry their node

`Slot { generation: u32, entry: Option<(Capability, NodeId)> }` is 28 bytes, so a
256-slot table is 7 KiB, within ADR-0005's estimate. `CapabilityTable` stays pure: it
stores and returns the `NodeId` but never interprets it.

### 3. Operations (kernel `CapabilitySpace` and free functions)

| Operation | Authority | Effect |
|-----------|-----------|--------|
| `mint_into(space, object, rights)` | kernel only (audit list) | Root node and new slot |
| `space.derive(h, rights)` | holding `h`; `rights ⊆ h.rights` | Child node and new slot in the **same** table |
| `delegate(src, h, dst, rights)` | holding `h`, `GRANT ∈ h.rights`; `rights ⊆ h.rights` | Child node and new slot in **`dst`** |
| `space.remove(h)` | holding `h` | Clears the slot and calls `release(node)`; children survive |
| `space.revoke(h)` | holding `h` | `revoke(node)` (self and all descendants), then clears the slot; returns the count |

- **Rights may stay equal (`⊆`, not a strict `⊂`).** #77 drafts a strict subset. But an
  equal-rights derivation gives a *revocable copy*: hand it out, then cut it off without
  touching your own capability. Rights still can never grow, which is the security
  property that matters. A strict subset would forbid this pattern and add no safety.
- **Same-table derivation does not need `GRANT`**, because authority does not leave the
  process. Delegating to any table, even the same one, needs `GRANT`. Whether the copy
  keeps `GRANT` is the delegator's choice, made through `rights`.
- **Who may revoke.** Any holder can revoke its own capability and everything below it,
  and nothing else. A delegated child cannot revoke its parent or its siblings, so
  authority to revoke comes only from ancestry (ADR-0005 §2, "no `REVOKE` right").
- **No slot hint.** #77's `slot_hint` is dropped: insertion uses the lowest free slot.
  2.3.3 can add hints if a real use appears.
- **Rollback.** `delegate` and `derive` allocate the child node first and then insert the
  slot. If the insert fails (`TableFull`), the child node is released and the call
  returns the error, so nothing is left half-created.

### 4. Lookup, lazy clearing and atomicity

A capability check becomes:
1. Lock the space, copy out `(Capability, NodeId)`, and unlock (ADR-0005 §7).
2. Lock the tree, check `is_live(node)`, and unlock. If the node is dead, fail with
   `Revoked`, and the space clears that slot (bumping its slot generation).
3. Run `require(type, rights)`, then resolve the object (ADR-0005 §7, steps 3–5).

- **Atomic with respect to revocation.** A revocation bumps node generations while
  holding the tree lock. A check that reaches step 2 after the revocation sees the dead
  node; one that reached it before is linearized before the revocation. That meets #77's
  "revocation is atomic with respect to lookup" without locking every table during the
  revocation.
- **Lazy slot clearing.** Revoked slots in other processes are cleared when they are next
  looked up or removed. When `insert` finds the table full, it first sweeps the table,
  dropping every slot whose node is dead (`retain`, O(256)). Revoked slots therefore never
  cause a false `TableFull`. *Authority* ends at revocation; clearing only reclaims space.
- **Lock order:** capability-table lock → tree lock. The tree lock is never held while a
  table lock is taken, and no operation holds two table locks. This **replaces**
  ADR-0005 §7's rule of locking two tables in ascending `ProcessId` order for delegation.
  Delegation now locks src, then the tree, then dst, one at a time.
- **Process teardown.** Dropping a `CapabilitySpace` releases every node it *holds*.
  A node whose capability was delegated onward is spliced out, so the surviving
  descendants stay revocable from its ancestors. A dead process leaks nothing, and none
  of its nodes outlive it.

### 5. Errors

`CapError` gains two variants:
- **`Revoked`**: the capability's node is dead (revoked, or its slot was reused).
- **`TreeFull`**: no free derivation node.

Rights escalation in `derive`/`delegate` is `InsufficientRights`, and a missing `GRANT` is
`InsufficientRights` too. As before, no variant carries an object identity.

### 6. Observability

The kernel emits trace events `cap.derive`, `cap.delegate` and `cap.revoke`.
- Every event carries the pids, the handles and the rights.
- `cap.revoke` also carries the subtree size.

Denials go through the existing per-error counters and `cap.denied`. The tree exposes
`live_nodes()` for saturation monitoring.

---

## Rationale

**Key Factors:**
- **Revocation without a process registry or multi-table locks.** The tree is the only
  structure that knows about relationships between tables, so revoking never needs to find
  or lock another process's table. The same design also works once there is a process
  table, and under SMP.
- **Bounded and non-recursive.** One pass of at most 4096 steps, plus a cascade bounded by
  depth. #77's "no unbounded recursion" is met by construction.
- **Generations again.** ADR-0005 already uses generations for slots and objects. Node
  generations make revocation an O(1) invalidation for every holder, which is the "lazy
  generation numbers" option `CAPABILITY_SYSTEM.md` chose for Phase 2.
- **Pure core.** The tree is a fixed array with index links and no `unsafe`. All its
  invariants can be host-tested and mutation-tested like `CapabilityTable`.

**Alignment with Charter Principles:**
- *No ambient authority*: rights only shrink, delegation requires `GRANT`, and revocation
  authority comes only from ancestry.
- *Revocation is always possible*: every non-minted capability is in some minter's
  subtree.
- *Simplicity*: one global tree and one lock order. Tables stay dumb storage.
- *Fail fast, fail visibly*: exhaustion and stale references are typed errors, and generation
  wrap retires a node.

---

## Alternatives Considered

### Alternative 1: Parent link in each slot, revocation by scanning tables (#77's draft)

**Description:** Each slot stores its parent as (pid, slot, generation). Revocation
linearly scans every table in the system for descendants, repeating until no new ones are
found.

**Pros:**
- No global structure.
- Small per-slot metadata.

**Cons:**
- It needs a process registry that does not exist yet, and it must lock every table.
- Descendants of descendants need repeated passes: O(tables × 256 × depth).
- Deleting a parent orphans its children's links, so they become unrevocable unless the
  links are rewritten across tables.

**Why Not Chosen:** It is unbounded in practice, needs cross-table locking, and makes
"delete the parent" either break revocation or require cross-process writes.

---

### Alternative 2: seL4-style CDT (sibling list in derivation order, with depth)

**Description:** All capabilities are in one doubly linked list in derivation order, each
tagged with its depth. Revocation removes the run of later entries that are deeper than
the revoked one.

**Pros:**
- Proven design, and revocation is one linear walk.

**Cons:**
- The list nodes *are* the slots, so revoking writes into every affected table, which
  brings back multi-table locking.
- Insertion order must be maintained carefully on every copy and move.

**Why Not Chosen:** Our nodes are separate from slots on purpose, so revocation touches
only the tree. With an explicit tree, the "parent outlives slot" case is also easier to
reason about.

---

### Alternative 3: Eager slot clearing during revocation

**Description:** Revocation also clears every affected slot immediately, using a
back-pointer from each node to its table slot.

**Pros:**
- Tables never hold dead entries, and `occupied()` is exact.

**Cons:**
- Each back-pointer needs a reference to a table that may be locked, moved or dropped.
- Revocation would lock every holder's table while holding the tree lock, inverting the
  lock order.

**Why Not Chosen:** Authority already ends at revocation through the node generation. The
only difference eager clearing makes is when space is reclaimed, and the sweep-on-full
step in `insert` covers that.

---

### Alternative 4: `remove` revokes descendants too

**Description:** Deleting a capability always kills its subtree.

**Pros:**
- No unheld interior nodes.

**Cons:**
- "Delegate, then drop my copy" would silently destroy the delegate's capability, which
  is a surprising action at a distance.

**Why Not Chosen:** `revoke` already provides explicit subtree removal. `remove` should
only affect the caller's own slot.

---

## Consequences

### Positive

- The three #77 operations, with bounded revocation that never locks another process.
- 2.3.3 syscalls map directly: `derive`, `delegate`, `revoke`, `remove` and `info`.
- IPC capability transfer (2.4.4) is `delegate` with an endpoint as the carrier.

### Negative

- A 64 KiB static tree, and a system-wide limit of 4096 live capabilities. Tables now hold
  7 KiB each instead of 5 KiB.
- Every capability check takes a second, global lock (the tree). That is fine on a single
  CPU, and SMP revisits it, for example with atomic generations for lock-free liveness
  reads.
- `occupied()` can count revoked slots until they are touched or swept.

### Risks

- **Tree exhaustion is shared between processes.** One process deriving 4000 capabilities
  could starve the others. *Mitigation:* each table already caps a process at 255, and
  since every live node is held (the 2.3.3 amendment), that cap bounds its share of the
  pool, apart from the few that messages carry (ADR-0015). A per-process node quota or a larger tree can follow when there are untrusted
  workloads (Phase 4 resource groups).

### Implementation Notes

- `ferrous-cap`:
  - `DerivationTree<N>` and `NodeId`;
  - `CapabilityTable` stores `(Capability, NodeId)` and gains a `retain` sweep;
  - `CapError::{Revoked, TreeFull}`.
- `kernel/src/cap/`:
  - a global `IrqSpinLock<DerivationTree<4096>>`;
  - `mint_into`, `CapabilitySpace::{derive, revoke}`, `delegate`, and a revocation-aware
    `remove`/`lookup`/`check`;
  - `Drop` for `CapabilitySpace`.
- Boot self-test step 25: a three-level chain across three processes is revoked from the
  middle, and the grandchild dies too. A delegator's `remove` keeps its children alive.
  Delegation without `GRANT` and rights escalation are both denied. The tree returns to
  its baseline node count afterwards.

---

## Safety and Security Considerations

**Unsafe Code:**
- None. The tree is index-linked and fixed-size, and links are validated with
  generation-checked `NodeId`s.

**Security Implications:**
- **Rights monotonicity:** `child.rights ⊆ parent.rights` is checked on every creation,
  so no path amplifies authority.
- **Confinement:** without `GRANT`, a capability cannot leave its table.
- **Revocation completeness:** every non-root node descends from a root minted by the
  kernel, and the traversal visits the whole subtree. Lazy clearing is safe because every
  use checks liveness first.
- **ABA:** both node and slot generations are retired on wrap. A stale `NodeId` therefore
  cannot become live again, even after its index is reused.

---

## Performance Considerations

- Check path: one extra lock plus an O(1) generation compare.
- `derive`/`delegate`: O(1) node allocation plus the O(256) slot scan from ADR-0005.
- `revoke`: O(subtree + reclaimed ancestors), at most 4096 steps in total.
- `remove`: O(1) plus a cascade bounded by tree depth.
- Sweeping when a table is full: O(256) tree checks.

---

## Dependencies

**Depends on:**
- ADR-0005: capability data structures (this ADR amends §4's slot layout and §7's lock
  order).

**Blocks:**
- #78 (2.3.3): capability syscalls
- #79 (2.3.4): initial capability space (minting roots)
- #83 (2.4.4): capability transfer over IPC

---

## Implementation Plan

- [x] `ferrous-cap`:
  - `DerivationTree` and `NodeId`, host-tested: allocation and the free list, the
    O(subtree) revocation, the release cascade, unheld interior nodes, generation
    retirement and exhaustion;
  - table slots carry `NodeId`;
  - a `retain` sweep;
  - the new errors.
- [x] `kernel/src/cap/`:
  - the global tree;
  - `mint_into`, `derive`, `delegate`, `revoke`, and a liveness-checked
    `lookup`/`check`;
  - `remove` as cleanup: it clears the slot and returns the capability even if
    the entry was already revoked, ignoring the dead node's release error;
  - `Drop`;
  - trace events.
- [x] Boot self-test step 25, wired into `scripts/verify-boot.sh`.
- [x] Docs: mark this ADR Accepted, and update the ROADMAP and the CHANGELOG.

---

## References

**Project Documents:**
- [ADR-0005](ADR-0005-capability-data-structures.md) - Capability data structures
- [CAPABILITY_SYSTEM.md](../CAPABILITY_SYSTEM.md) - Phase 0 capability design
- [CHARTER.md](../CHARTER.md) - Design principles

**GitHub Issues:**
- Implementation: [#77](https://github.com/iamvirul/ferrous-kernel/issues/77)
- Follow-ups: [#78](https://github.com/iamvirul/ferrous-kernel/issues/78),
  [#79](https://github.com/iamvirul/ferrous-kernel/issues/79),
  [#83](https://github.com/iamvirul/ferrous-kernel/issues/83)

**External References:**
- seL4 Reference Manual, "Capability Derivation Tree"
- Redell, "Naming and Protection in Extendable Operating Systems" (1974), the original
  indirection-based revocation
- Fuchsia Zircon handle duplication and rights reduction

---

## Notes

- **Out of scope:**
  - moving a capability between tables while keeping its node (no caller yet);
  - per-process node quotas;
  - SMP-friendly lock-free liveness checks.
- **The tree size of 4096** can be tuned. It is one `const` in the kernel.

---

## Status History

- 2026-12-09: Created (Status: Proposed)
- 2026-12-09: Accepted (PR #178). Implemented in PR #179:
  - `ferrous-cap`: `DerivationTree<N>` and `NodeId`; table slots carry a `CapEntry`
    (capability plus node); a `retain` sweep; `CapError::{Revoked, TreeFull}`. 58 host
    tests.
  - `kernel/src/cap/`: a global 4096-node tree; `mint_into`, `derive`, `delegate`,
    `revoke`; liveness-checked `lookup`/`check` with lazy clearing; `remove`
    clears the slot even if the entry was revoked (a dead node needs no
    release);
    sweep-on-full; node rollback on failure; `Drop` for `CapabilitySpace`.

  Validated in QEMU in debug and release builds:
  - boot checks 25.1–25.5 cover a three-process A → B → C chain and the node count
    returning to baseline;
  - 24.5 now checks one node per capability.

  Mutation tests caught every mutant tried: 12 in the tree and table, 7 in the kernel
  layer.
- 2026-12-13: Amended in PR #181 (Phase 2.3.3): `release` splices a node with children
  out of the tree instead of keeping an unheld interior node, so one process cannot fill
  the shared pool with a chain of released nodes. Boot check 25.4 now revokes 3 nodes,
  and boot check 26.6 runs 4096 derive-and-remove rounds with the pool unchanged.

---

## Supersedes / Superseded By

- **Amends:** ADR-0005 §4 (slots carry a `NodeId`) and §7 (no operation holds two table
  locks; the tree lock comes after a table lock).

---

## Approval

- **Proposed by:** iamvirul on 2026-12-09
- **Accepted by:** iamvirul on 2026-12-09 (PR #178)
- **Reviewed by:** —
