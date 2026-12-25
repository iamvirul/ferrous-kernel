//! [`CapabilityTable`]: the fixed per-process capability table
//! (ADR-0005 §4; slots carry a derivation node, ADR-0010 §2).

use crate::{CapError, CapHandle, Capability, NodeId, ObjectRef};

/// What an occupied slot holds: the capability and its derivation-tree
/// node. The table stores the node but never interprets it; the kernel
/// checks it against the tree on every use (ADR-0010 §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapEntry {
    capability: Capability,
    node: NodeId,
    received: bool,
}

impl CapEntry {
    /// An entry the owner created (minted, derived, or delegated to itself).
    pub const fn new(capability: Capability, node: NodeId) -> Self {
        Self {
            capability,
            node,
            received: false,
        }
    }

    /// An entry delegated in by another process. Counts against
    /// [`RECEIVED_LIMIT`].
    pub const fn received(capability: Capability, node: NodeId) -> Self {
        Self {
            capability,
            node,
            received: true,
        }
    }

    /// `true` if another process delegated this entry in.
    pub const fn is_received(&self) -> bool {
        self.received
    }

    /// The capability.
    pub const fn capability(&self) -> Capability {
        self.capability
    }

    /// Its derivation-tree node.
    pub const fn node(&self) -> NodeId {
        self.node
    }
}

/// Slots per table. Slot 0 is the permanent null slot, so a process can
/// hold at most `CAP_TABLE_SLOTS - 1` capabilities.
pub const CAP_TABLE_SLOTS: usize = 256;

/// Most entries a table may hold that were delegated in by *another*
/// process (ADR-0011 §4). The other `CAP_TABLE_SLOTS - 1 - RECEIVED_LIMIT`
/// (127) slots can only be filled by the owner, so flooding a process with
/// delegations can never stop it deriving or receiving minted capabilities.
pub const RECEIVED_LIMIT: usize = 128;

const _: () = assert!(RECEIVED_LIMIT < CAP_TABLE_SLOTS - 1);

// Handles carry a 16-bit index.
const _: () = assert!(CAP_TABLE_SLOTS <= 1 << 16);

/// Generation of slot 0, and of a slot retired after its generation wrapped.
const NULL_OR_RETIRED_GENERATION: u32 = 0;
/// Generation every non-null slot starts at, so no live handle has
/// generation 0 and a zeroed handle can only be null.
const FIRST_GENERATION: u32 = 1;

/// One table slot: a generation plus an optional [`CapEntry`].
///
/// Opaque. It is public only so the kernel can build a table in place on
/// the heap (see [`CapabilityTable`]), writing [`Slot::initial`] for each
/// index without a multi-KiB stack temporary.
#[derive(Debug, Clone, Copy)]
pub struct Slot {
    generation: u32,
    entry: Option<CapEntry>,
}

impl Slot {
    /// The slot a fresh table has at `index`: null at 0, empty at
    /// generation 1 everywhere else.
    pub const fn initial(index: usize) -> Slot {
        Slot {
            generation: if index == 0 {
                NULL_OR_RETIRED_GENERATION
            } else {
                FIRST_GENERATION
            },
            entry: None,
        }
    }

    /// Bump the generation of a slot that was just emptied, staling every
    /// handle to it. Wrapping to 0 retires the slot (0 is never a live
    /// generation).
    fn vacate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// A non-null slot whose generation wrapped is never used again.
    const fn is_retired(&self, index: usize) -> bool {
        index != 0 && self.generation == NULL_OR_RETIRED_GENERATION
    }
}

/// A fixed table of [`CAP_TABLE_SLOTS`] capability slots.
///
/// # Invariants
///
/// - Slot 0 is never occupied and its generation is always 0.
/// - [`remove`](Self::remove) increments the slot's generation, so every
///   handle to the removed capability becomes stale. A slot whose
///   generation would wrap is retired instead and stays empty.
/// - Every operation is O(1) except [`insert`](Self::insert), which scans
///   for the lowest free slot (O(n), n = 256).
///
/// # Construction
///
/// The table is 12 KiB, too large to build on a kernel stack. It is
/// `#[repr(transparent)]` over `[Slot; CAP_TABLE_SLOTS]`: memory holding
/// `Slot::initial(i)` at every element `i` is a valid, fresh table. The
/// kernel builds it that way in heap memory and checks the result with
/// [`is_pristine`](Self::is_pristine).
#[derive(Debug)]
#[repr(transparent)]
pub struct CapabilityTable {
    slots: [Slot; CAP_TABLE_SLOTS],
}

impl CapabilityTable {
    /// Store `entry` in the lowest free slot and return its handle.
    ///
    /// # Errors
    ///
    /// - [`CapError::ReceiveQuotaFull`] if `entry` is received and the table
    ///   already holds [`RECEIVED_LIMIT`] received entries.
    /// - [`CapError::TableFull`] if every non-null, non-retired slot is
    ///   occupied.
    pub fn insert(&mut self, entry: CapEntry) -> Result<CapHandle, CapError> {
        if entry.received && self.received_count() >= RECEIVED_LIMIT {
            return Err(CapError::ReceiveQuotaFull);
        }
        let (index, slot) = self
            .slots
            .iter_mut()
            .enumerate()
            .skip(1)
            .find(|(i, s)| s.entry.is_none() && !s.is_retired(*i))
            .ok_or(CapError::TableFull)?;
        slot.entry = Some(entry);
        // `index < CAP_TABLE_SLOTS <= 2^16` (asserted above).
        Ok(CapHandle::new(index as u16, slot.generation))
    }

    /// A copy of the entry `handle` names.
    ///
    /// # Errors
    ///
    /// - [`CapError::Null`] for the null handle or any handle naming slot 0.
    /// - [`CapError::InvalidHandle`] if the index is outside the table.
    /// - [`CapError::StaleHandle`] if the slot's generation has moved on.
    /// - [`CapError::EmptySlot`] if the slot holds nothing.
    pub fn lookup(&self, handle: CapHandle) -> Result<CapEntry, CapError> {
        if handle.index() == 0 {
            return Err(CapError::Null);
        }
        let slot = self.live_slot(handle)?;
        slot.entry.ok_or(CapError::EmptySlot)
    }

    /// Remove and return the entry `handle` names, invalidating every handle
    /// to it.
    ///
    /// # Errors
    ///
    /// - [`CapError::NullSlot`] for any handle naming slot 0.
    /// - Otherwise the same errors as [`lookup`](Self::lookup).
    pub fn remove(&mut self, handle: CapHandle) -> Result<CapEntry, CapError> {
        if handle.index() == 0 {
            return Err(CapError::NullSlot);
        }
        let slot = self.live_slot_mut(handle)?;
        let entry = slot.entry.take().ok_or(CapError::EmptySlot)?;
        slot.vacate();
        Ok(entry)
    }

    /// Keep only the entries whose node satisfies `keep`; clear the rest as
    /// [`remove`](Self::remove) would. Returns the number cleared. O(n).
    ///
    /// The kernel sweeps revoked entries with this before reporting
    /// [`CapError::TableFull`] (ADR-0010 §4).
    pub fn retain(&mut self, mut keep: impl FnMut(NodeId) -> bool) -> usize {
        let mut cleared = 0;
        for slot in self.slots.iter_mut().skip(1) {
            if slot.entry.is_some_and(|e| !keep(e.node)) {
                slot.entry = None;
                slot.vacate();
                cleared += 1;
            }
        }
        cleared
    }

    /// Clear every entry that names `object`, as [`remove`](Self::remove)
    /// would, and pass each one's node to `removed` for the kernel to
    /// release. O(n).
    ///
    /// Used when an object leaves the only process that can hold
    /// capabilities to it (ADR-0014 §1).
    pub fn remove_object(&mut self, object: ObjectRef, mut removed: impl FnMut(NodeId)) {
        for slot in self.slots.iter_mut().skip(1) {
            if slot.entry.is_some_and(|e| e.capability.object() == object) {
                if let Some(entry) = slot.entry.take() {
                    slot.vacate();
                    removed(entry.node);
                }
            }
        }
    }

    /// The node of every occupied slot, for releasing them all when the
    /// table's owner goes away.
    pub fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.slots.iter().filter_map(|s| s.entry.map(|e| e.node))
    }

    /// Number of occupied slots holding received entries. O(n).
    pub fn received_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.entry.is_some_and(|e| e.received))
            .count()
    }

    /// Number of occupied slots.
    pub fn occupied(&self) -> usize {
        self.slots.iter().filter(|s| s.entry.is_some()).count()
    }

    /// `true` if the table is exactly as freshly built: slot 0 null at
    /// generation 0, every other slot empty at generation 1.
    pub fn is_pristine(&self) -> bool {
        self.slots.iter().enumerate().all(|(i, s)| {
            let fresh = Slot::initial(i);
            s.entry.is_none() && s.generation == fresh.generation
        })
    }

    /// Bounds and generation check, shared by lookup and remove. The caller
    /// has already handled index 0.
    fn live_slot(&self, handle: CapHandle) -> Result<&Slot, CapError> {
        let slot = self
            .slots
            .get(usize::from(handle.index()))
            .ok_or(CapError::InvalidHandle)?;
        if slot.generation != handle.generation() {
            return Err(CapError::StaleHandle);
        }
        Ok(slot)
    }

    fn live_slot_mut(&mut self, handle: CapHandle) -> Result<&mut Slot, CapError> {
        let slot = self
            .slots
            .get_mut(usize::from(handle.index()))
            .ok_or(CapError::InvalidHandle)?;
        if slot.generation != handle.generation() {
            return Err(CapError::StaleHandle);
        }
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::{CapEntry, CapabilityTable, Slot, CAP_TABLE_SLOTS, RECEIVED_LIMIT};
    use crate::{CapError, CapHandle, Capability, NodeId, ObjectId, ObjectRef, Rights};
    use std::boxed::Box;
    use std::vec::Vec;

    fn fresh() -> Box<CapabilityTable> {
        let mut slots = [Slot::initial(1); CAP_TABLE_SLOTS];
        for (i, s) in slots.iter_mut().enumerate() {
            *s = Slot::initial(i);
        }
        Box::new(CapabilityTable { slots })
    }

    fn endpoint(n: u32) -> CapEntry {
        let cap = Capability::new(ObjectRef::Endpoint(ObjectId::new(n, 1)), Rights::READ).unwrap();
        CapEntry::new(cap, NodeId::new(n as u16, 0))
    }

    fn fill(t: &mut CapabilityTable) -> Vec<CapHandle> {
        (1..CAP_TABLE_SLOTS)
            .map(|i| t.insert(endpoint(i as u32)).unwrap())
            .collect()
    }

    #[test]
    fn fresh_table_is_pristine_and_empty() {
        let t = fresh();
        assert!(t.is_pristine());
        assert_eq!(t.occupied(), 0);
    }

    #[test]
    fn size_is_twelve_kib() {
        assert_eq!(core::mem::size_of::<Slot>(), 48);
        assert_eq!(
            core::mem::size_of::<CapabilityTable>(),
            48 * CAP_TABLE_SLOTS
        );
    }

    #[test]
    fn insert_uses_the_lowest_free_slot_at_generation_one() {
        let mut t = fresh();
        let a = t.insert(endpoint(1)).unwrap();
        let b = t.insert(endpoint(2)).unwrap();
        assert_eq!((a.index(), a.generation()), (1, 1));
        assert_eq!((b.index(), b.generation()), (2, 1));
        assert_eq!(t.occupied(), 2);
        assert!(!t.is_pristine());
    }

    #[test]
    fn lookup_returns_the_inserted_capability() {
        let mut t = fresh();
        let h = t.insert(endpoint(42)).unwrap();
        assert_eq!(t.lookup(h), Ok(endpoint(42)));
    }

    #[test]
    fn insert_never_returns_slot_zero_or_the_null_handle() {
        let mut t = fresh();
        for h in fill(&mut t) {
            assert_ne!(h.index(), 0);
            assert!(!h.is_null());
        }
    }

    #[test]
    fn full_table_reports_table_full_and_holds_255() {
        let mut t = fresh();
        let handles = fill(&mut t);
        assert_eq!(handles.len(), CAP_TABLE_SLOTS - 1);
        assert_eq!(t.occupied(), CAP_TABLE_SLOTS - 1);
        assert_eq!(t.insert(endpoint(0)), Err(CapError::TableFull));
    }

    #[test]
    fn null_handle_and_slot_zero_are_inert() {
        let mut t = fresh();
        assert_eq!(t.lookup(CapHandle::NULL), Err(CapError::Null));
        assert_eq!(t.remove(CapHandle::NULL), Err(CapError::NullSlot));
        // A non-null handle naming slot 0 is just as inert.
        let slot0 = CapHandle::new(0, 7);
        assert_eq!(t.lookup(slot0), Err(CapError::Null));
        assert_eq!(t.remove(slot0), Err(CapError::NullSlot));
        assert!(t.is_pristine(), "slot 0 untouched");
    }

    #[test]
    fn remove_returns_the_capability_and_frees_the_slot() {
        let mut t = fresh();
        let h = t.insert(endpoint(9)).unwrap();
        assert_eq!(t.remove(h), Ok(endpoint(9)));
        assert_eq!(t.occupied(), 0);
    }

    #[test]
    fn removed_handle_is_stale_for_lookup_and_remove() {
        let mut t = fresh();
        let h = t.insert(endpoint(1)).unwrap();
        t.remove(h).unwrap();
        assert_eq!(t.lookup(h), Err(CapError::StaleHandle));
        assert_eq!(t.remove(h), Err(CapError::StaleHandle));
    }

    #[test]
    fn reused_slot_gets_a_new_handle_and_the_old_one_stays_stale() {
        let mut t = fresh();
        let old = t.insert(endpoint(1)).unwrap();
        t.remove(old).unwrap();
        let new = t.insert(endpoint(2)).unwrap();
        assert_eq!(new.index(), old.index(), "lowest free slot is reused");
        assert_eq!(new.generation(), old.generation() + 1);
        assert_ne!(new, old);
        // The ABA case: the stale handle must not reach the new occupant.
        assert_eq!(t.lookup(old), Err(CapError::StaleHandle));
        assert_eq!(t.lookup(new), Ok(endpoint(2)));
    }

    #[test]
    fn removing_frees_exactly_that_slot_in_a_full_table() {
        let mut t = fresh();
        let handles = fill(&mut t);
        let victim = handles[99];
        t.remove(victim).unwrap();
        let h = t.insert(endpoint(7)).unwrap();
        assert_eq!(h.index(), victim.index());
        assert_eq!(t.insert(endpoint(8)), Err(CapError::TableFull));
    }

    #[test]
    fn empty_slot_with_matching_generation_is_empty_slot() {
        let t = fresh();
        assert_eq!(t.lookup(CapHandle::new(3, 1)), Err(CapError::EmptySlot));
    }

    #[test]
    fn wrong_generation_on_an_unused_slot_is_stale() {
        let t = fresh();
        assert_eq!(t.lookup(CapHandle::new(3, 2)), Err(CapError::StaleHandle));
        assert_eq!(t.lookup(CapHandle::new(3, 0)), Err(CapError::StaleHandle));
    }

    #[test]
    fn out_of_range_index_is_invalid() {
        let mut t = fresh();
        let h = CapHandle::new(CAP_TABLE_SLOTS as u16, 1);
        assert_eq!(t.lookup(h), Err(CapError::InvalidHandle));
        assert_eq!(t.remove(h), Err(CapError::InvalidHandle));
        let max = CapHandle::new(u16::MAX, 1);
        assert_eq!(t.lookup(max), Err(CapError::InvalidHandle));
    }

    #[test]
    fn generation_wrap_retires_the_slot() {
        let mut t = fresh();
        t.slots[1].generation = u32::MAX;
        let last = t.insert(endpoint(1)).unwrap();
        assert_eq!((last.index(), last.generation()), (1, u32::MAX));
        t.remove(last).unwrap();

        // Slot 1 is retired: the next insert skips it.
        let next = t.insert(endpoint(2)).unwrap();
        assert_eq!(next.index(), 2);
        assert_eq!(t.lookup(last), Err(CapError::StaleHandle));
        // A handle forged with generation 0 still finds nothing there.
        assert_eq!(t.lookup(CapHandle::new(1, 0)), Err(CapError::EmptySlot));
        assert_eq!(t.remove(CapHandle::new(1, 0)), Err(CapError::EmptySlot));
    }

    #[test]
    fn retired_slots_shrink_capacity() {
        let mut t = fresh();
        t.slots[5].generation = 0; // retired
        let handles = fill_until_full(&mut t);
        assert_eq!(handles.len(), CAP_TABLE_SLOTS - 2);
        assert!(handles.iter().all(|h| h.index() != 5));
    }

    fn fill_until_full(t: &mut CapabilityTable) -> Vec<CapHandle> {
        let mut out = Vec::new();
        while let Ok(h) = t.insert(endpoint(0)) {
            out.push(h);
        }
        out
    }

    #[test]
    fn is_pristine_detects_a_bumped_generation() {
        let mut t = fresh();
        let h = t.insert(endpoint(1)).unwrap();
        t.remove(h).unwrap();
        assert_eq!(t.occupied(), 0);
        assert!(!t.is_pristine(), "generation 2 is not a fresh slot");
    }

    #[test]
    fn initial_slots_match_the_invariants() {
        let s0 = Slot::initial(0);
        let s1 = Slot::initial(1);
        assert_eq!((s0.generation, s0.entry), (0, None));
        assert_eq!((s1.generation, s1.entry), (1, None));
        assert!(!s0.is_retired(0), "slot 0 is null, not retired");
    }

    #[test]
    fn lookup_returns_the_node_with_the_capability() {
        let mut t = fresh();
        let h = t.insert(endpoint(5)).unwrap();
        assert_eq!(t.lookup(h).unwrap().node(), NodeId::new(5, 0));
        assert_eq!(t.remove(h).unwrap().node(), NodeId::new(5, 0));
    }

    #[test]
    fn retain_clears_rejected_entries_and_stales_their_handles() {
        let mut t = fresh();
        let handles: Vec<_> = (1..=6).map(|n| t.insert(endpoint(n)).unwrap()).collect();
        let cleared = t.retain(|node| node.index() % 2 == 0);
        assert_eq!(cleared, 3);
        assert_eq!(t.occupied(), 3);
        for (h, n) in handles.iter().zip(1..=6u32) {
            if n % 2 == 0 {
                assert_eq!(t.lookup(*h), Ok(endpoint(n)));
            } else {
                assert_eq!(t.lookup(*h), Err(CapError::StaleHandle), "slot {n}");
            }
        }
        // The freed slots are reusable, lowest first.
        assert_eq!(t.insert(endpoint(9)).unwrap().index(), 1);
    }

    #[test]
    fn retain_never_touches_slot_zero_or_empty_slots() {
        let mut t = fresh();
        assert_eq!(t.retain(|_| false), 0);
        assert!(t.is_pristine());
    }

    #[test]
    fn nodes_lists_every_occupied_slot() {
        let mut t = fresh();
        for n in [3, 1, 2] {
            t.insert(endpoint(n)).unwrap();
        }
        let mut nodes: Vec<_> = t.nodes().map(|n| n.index()).collect();
        nodes.sort_unstable();
        assert_eq!(nodes, std::vec![1, 2, 3]);
    }

    fn received(n: u32) -> CapEntry {
        let own = endpoint(n);
        CapEntry::received(own.capability(), own.node())
    }

    #[test]
    fn received_entries_are_counted() {
        let mut t = fresh();
        t.insert(endpoint(1)).unwrap();
        let r = t.insert(received(2)).unwrap();
        assert!(t.lookup(r).unwrap().is_received());
        assert_eq!(t.received_count(), 1);
        t.remove(r).unwrap();
        assert_eq!(t.received_count(), 0, "removal stops the count");
    }

    #[test]
    fn received_quota_is_enforced_and_leaves_owner_slots() {
        let mut t = fresh();
        for n in 0..RECEIVED_LIMIT as u32 {
            t.insert(received(n)).unwrap();
        }
        assert_eq!(t.insert(received(999)), Err(CapError::ReceiveQuotaFull));
        // The owner still has every remaining slot.
        let own = (1..CAP_TABLE_SLOTS - RECEIVED_LIMIT)
            .map(|n| t.insert(endpoint(n as u32)))
            .filter(Result::is_ok)
            .count();
        assert_eq!(own, CAP_TABLE_SLOTS - 1 - RECEIVED_LIMIT);
        assert_eq!(t.insert(endpoint(0)), Err(CapError::TableFull));
    }

    #[test]
    fn freeing_a_received_slot_reopens_the_quota() {
        let mut t = fresh();
        let handles: Vec<_> = (0..RECEIVED_LIMIT as u32)
            .map(|n| t.insert(received(n)).unwrap())
            .collect();
        assert_eq!(t.retain(|node| node.index() != 5), 1);
        assert!(t.insert(received(7)).is_ok(), "one received slot reopened");
        assert_eq!(t.insert(received(8)), Err(CapError::ReceiveQuotaFull));
        t.remove(handles[0]).unwrap();
        assert!(t.insert(received(9)).is_ok());
    }

    #[test]
    fn quota_failure_leaves_the_table_unchanged() {
        let mut t = fresh();
        for n in 0..RECEIVED_LIMIT as u32 {
            t.insert(received(n)).unwrap();
        }
        let before = t.occupied();
        assert!(t.insert(received(1)).is_err());
        assert_eq!(t.occupied(), before);
    }

    #[test]
    fn remove_object_clears_every_entry_that_names_it() {
        let mut t = fresh();
        let twin = CapEntry::new(endpoint(1).capability(), NodeId::new(50, 0));
        let a = t.insert(endpoint(1)).unwrap();
        let other = t.insert(endpoint(2)).unwrap();
        let b = t.insert(twin).unwrap();
        let mut nodes = Vec::new();
        t.remove_object(endpoint(1).capability().object(), |n| nodes.push(n.index()));
        assert_eq!(nodes, [1, 50]);
        for h in [a, b] {
            assert_eq!(t.lookup(h), Err(CapError::StaleHandle));
        }
        assert_eq!(t.lookup(other), Ok(endpoint(2)));
        assert_eq!(
            t.insert(endpoint(3)).unwrap().index(),
            a.index(),
            "reusable"
        );
    }
}
