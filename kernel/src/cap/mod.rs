//! Kernel capability layer (Phase 2.3, ADR-0005 and ADR-0010).
//!
//! The pure types live in `ferrous-cap`. This module adds what needs the
//! kernel:
//!
//! - [`CapabilitySpace`]: a process's table behind its own lock, built in
//!   place on the heap, with per-error denial counters and trace events.
//! - The global derivation tree: every capability instance has a node, and
//!   revocation frees a node's whole subtree (ADR-0010).
//! - [`mint_into`]: the single minting entry point (the audit list for new
//!   capabilities). Every other capability comes from
//!   [`CapabilitySpace::derive`], [`delegate`] or a message
//!   ([`CapabilitySpace::lend`]), so there are no untracked copies.
//! - [`CarriedCap`]: a capability on its way in a message (ADR-0015 §3).
//!
//! # Authorization path (ADR-0005 §7, ADR-0010 §4)
//!
//! [`CapabilitySpace::check`] locks the table, copies the entry out, and
//! releases the lock. It then checks the entry's node is still live under
//! the tree lock. A revoked entry fails with [`CapError::Revoked`] and its
//! slot is cleared lazily. The caller resolves the object afterwards, so no
//! capability lock is held while an object-table lock is taken.
//!
//! # Lock order
//!
//! A capability-table lock may be followed by the tree lock, never the
//! reverse, and no operation holds two table locks. Interrupt handlers never
//! touch either.

mod derivation_smoke;
mod smoke;

use alloc::alloc::{alloc, Layout};
use alloc::boxed::Box;
use core::num::NonZeroU64;
use core::sync::atomic::{AtomicU64, Ordering};

pub use derivation_smoke::smoke_test as derivation_smoke_test;
pub use ferrous_cap::{
    CapEntry, CapError, CapHandle, Capability, CapabilityTable, DerivationTree, Grant, NodeId,
    ObjectId, ObjectRef, ObjectType, Rights, Slot, CAP_TABLE_SLOTS, INIT_MANIFEST, RECEIVED_LIMIT,
    SELF_RIGHTS,
};
pub use smoke::smoke_test;

use crate::sync::IrqSpinLock;
use crate::task::ProcessId;

/// System-wide limit on live capability instances (ADR-0010 §1): 16 full
/// tables. About 64 KiB of static nodes.
pub const DERIVATION_NODES: usize = 4096;

/// The derivation tree shared by every capability space.
static DERIVATION_TREE: IrqSpinLock<DerivationTree<DERIVATION_NODES>> =
    IrqSpinLock::new(DerivationTree::new());

/// Number of live derivation nodes, for saturation monitoring. Every live
/// node is held by a table slot (ADR-0010 §1) or a message in transit
/// (ADR-0015 §3).
pub fn live_nodes() -> usize {
    DERIVATION_TREE.lock().live_nodes()
}

/// `true` while the capability that `node` belongs to is held and not
/// revoked. For an authority that was checked once and is used again later.
pub fn is_live(node: NodeId) -> bool {
    DERIVATION_TREE.lock().is_live(node)
}

/// The kernel heap could not provide a capability table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfMemory;

/// Build a capability value, asserting (debug) that the rights are valid
/// for the object type: anything else is a kernel bug.
fn new_capability(object: ObjectRef, rights: Rights) -> Result<Capability, CapError> {
    let result = Capability::new(object, rights);
    debug_assert!(
        result.is_ok(),
        "capability for {:?} with rights {:#x} outside its valid mask {:#x}",
        object.object_type(),
        rights.bits(),
        object.object_type().valid_rights().bits()
    );
    result
}

/// Mint a new root capability into `space`. Every capability that is not
/// derived or delegated comes from here, so the call sites of this function
/// are the minting audit list (ADR-0005 §3).
///
/// # Errors
///
/// - [`CapError::InvalidRights`] if `rights` has bits that mean nothing for
///   the object type (a kernel bug; debug builds panic).
/// - [`CapError::WrongType`] for hardware, which comes from the device table
///   only ([`CapabilitySpace::open_device`], ADR-0017 §3).
/// - [`CapError::TreeFull`] or [`CapError::TableFull`].
pub fn mint_into(
    space: &CapabilitySpace,
    object: ObjectRef,
    rights: Rights,
) -> Result<CapHandle, CapError> {
    if object.is_hardware() {
        space.deny("mint", CapHandle::NULL, CapError::WrongType);
        return Err(CapError::WrongType);
    }
    mint_anything_into(space, object, rights)
}

/// [`mint_into`] without the rule about hardware. Apart from there, **only for
/// self-tests**, which need hardware that no machine has.
pub(crate) fn mint_anything_into(
    space: &CapabilitySpace,
    object: ObjectRef,
    rights: Rights,
) -> Result<CapHandle, CapError> {
    let result = new_capability(object, rights).and_then(|cap| {
        let node = DERIVATION_TREE.lock().create_root()?;
        space.insert_entry(CapEntry::new(cap, node))
    });
    match result {
        Ok(handle) => log::trace!(
            "cap.mint pid={} handle={:#x} type={:?} rights={:#x}",
            space.owner,
            handle.raw(),
            object.object_type(),
            rights.bits()
        ),
        Err(error) => space.deny("mint", CapHandle::NULL, error),
    }
    result
}

/// Copy the capability `handle` names in `src` into `dst` with `rights`, as
/// a child of the source (ADR-0010 §3). Revoking the source, or any of its
/// ancestors, revokes the copy too.
///
/// # Errors
///
/// - Any lookup error from `src`, including [`CapError::Revoked`].
/// - [`CapError::InsufficientRights`] if the source lacks
///   [`Rights::GRANT`] or `rights ⊄ source rights`.
/// - [`CapError::TreeFull`], [`CapError::TableFull`], or
///   [`CapError::ReceiveQuotaFull`] if another process's table already holds
///   its quota of received capabilities. Nothing is left half-created.
pub fn delegate(
    src: &CapabilitySpace,
    handle: CapHandle,
    dst: &CapabilitySpace,
    rights: Rights,
) -> Result<CapHandle, CapError> {
    let lent = src.lend(handle, rights)?;
    let result = dst.store(lent);
    match result {
        Ok(copy) => log::trace!(
            "cap.delegate from pid={} handle={:#x} to pid={} handle={:#x} rights={:#x}",
            src.owner,
            handle.raw(),
            dst.owner,
            copy.raw(),
            rights.bits()
        ),
        Err(error) => src.deny("delegate", handle, error),
    }
    result
}

/// A capability on its way from one process to another, held by a message
/// and by no table (ADR-0015 §3).
///
/// It is a child of the sender's capability, so revoking that kills it. It
/// does not depend on the sender in any other way.
///
/// Not `Copy`: whoever has it must [`store`](CapabilitySpace::store) or
/// [`release`](Self::release) it, once, or its derivation node is lost.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "dropping this leaks its derivation node"]
pub struct CarriedCap {
    capability: Capability,
    node: NodeId,
    sender: ProcessId,
}

impl CarriedCap {
    /// It did not arrive.
    pub fn release(self) {
        // A dead node needs no release.
        let _ = DERIVATION_TREE.lock().release(self.node);
    }
}

/// Build a fresh capability table directly in heap memory.
///
/// `Box::new` would build the 12 KiB table on the stack first in debug
/// builds, and `Box::new_uninit` aborts on allocation failure, so the table
/// is allocated by hand and each slot is written in place (ADR-0005 §4).
///
/// # Errors
///
/// [`OutOfMemory`] if the heap cannot satisfy the allocation.
fn new_table() -> Result<Box<CapabilityTable>, OutOfMemory> {
    let layout = Layout::new::<CapabilityTable>();
    // SAFETY: `layout` has non-zero size (the table is 12 KiB).
    let raw = unsafe { alloc(layout) };
    if raw.is_null() {
        return Err(OutOfMemory);
    }
    let first = raw.cast::<Slot>();
    for index in 0..CAP_TABLE_SLOTS {
        // SAFETY: `CapabilityTable` is `repr(transparent)` over
        // `[Slot; CAP_TABLE_SLOTS]`, so the allocation (made with the
        // table's layout, hence suitably sized and aligned for it) holds
        // exactly `CAP_TABLE_SLOTS` contiguous `Slot`s and `index` is in
        // bounds. `write` does not read or drop the uninitialised old value.
        unsafe { first.add(index).write(Slot::initial(index)) };
    }
    // SAFETY: every element now holds `Slot::initial(i)`, which
    // `CapabilityTable` documents as a valid fresh table, and the pointer
    // came from the global allocator with `Layout::new::<CapabilityTable>()`,
    // which is what `Box` uses to free it.
    let table = unsafe { Box::from_raw(raw.cast::<CapabilityTable>()) };
    debug_assert!(table.is_pristine(), "in-place table construction");
    Ok(table)
}

/// A process's capabilities: its table behind the per-process lock
/// ("the owning process locked", #76), plus denial counters.
///
/// Dropping a space releases every derivation node it *holds*.
/// Capabilities it delegated survive: a released node with live descendants
/// is spliced out of the tree, so they stay valid and revocable from its
/// ancestors without the dead process using pool capacity (ADR-0010 §4).
pub struct CapabilitySpace {
    owner: ProcessId,
    table: IrqSpinLock<Box<CapabilityTable>>,
    denials: [AtomicU64; CapError::COUNT],
}

impl CapabilitySpace {
    /// An empty capability space for `owner`.
    ///
    /// # Errors
    ///
    /// [`OutOfMemory`] if the table cannot be allocated.
    pub fn new(owner: ProcessId) -> Result<Self, OutOfMemory> {
        Ok(Self {
            owner,
            table: IrqSpinLock::new(new_table()?),
            denials: [const { AtomicU64::new(0) }; CapError::COUNT],
        })
    }

    /// Copy out the capability `handle` names, if it is still live. The
    /// table lock is released before this returns.
    ///
    /// # Errors
    ///
    /// See [`CapabilityTable::lookup`], plus [`CapError::Revoked`].
    pub fn lookup(&self, handle: CapHandle) -> Result<Capability, CapError> {
        self.lookup_entry(handle).map(|entry| entry.capability())
    }

    /// Steps 2–3 of the authorization path: look up `handle` and require an
    /// object of type `expected` with at least `needed` rights. The caller
    /// then resolves the returned object (step 4).
    ///
    /// # Errors
    ///
    /// Any lookup error, [`CapError::WrongType`], or
    /// [`CapError::InsufficientRights`].
    pub fn check(
        &self,
        handle: CapHandle,
        expected: ObjectType,
        needed: Rights,
    ) -> Result<ObjectRef, CapError> {
        self.check_entry(handle, expected, needed)
            .map(|entry| entry.capability().object())
    }

    /// [`check`](Self::check), returning the whole entry: with its node,
    /// [`is_live`] can tell later whether the capability still stands.
    ///
    /// # Errors
    ///
    /// As [`check`](Self::check).
    pub fn check_entry(
        &self,
        handle: CapHandle,
        expected: ObjectType,
        needed: Rights,
    ) -> Result<CapEntry, CapError> {
        let entry = self.lookup_entry(handle)?;
        let result = entry.capability().require(expected, needed);
        if let Err(error) = result {
            self.deny("check", handle, error);
        }
        result.map(|_| entry)
    }

    /// Make the copy of the capability `handle` names that a message or a
    /// delegation takes to another process, with `rights`. Needs
    /// [`Rights::GRANT`], because authority leaves the process.
    ///
    /// # Errors
    ///
    /// Any lookup error, [`CapError::InsufficientRights`] without `GRANT` or
    /// if `rights ⊄` its own, or [`CapError::TreeFull`].
    pub fn lend(&self, handle: CapHandle, rights: Rights) -> Result<CarriedCap, CapError> {
        let source = self.lookup_entry(handle)?;
        let lent = source
            .capability()
            .require(source.capability().object_type(), Rights::GRANT)
            .and_then(|_| self.child_of(source, |cap| cap.child(rights)));
        if let Err(error) = lent {
            self.deny("lend", handle, error);
        }
        lent
    }

    /// Store a capability that has arrived. One from another process counts
    /// against the received quota (ADR-0011 §4).
    ///
    /// If it was revoked on the way it is stored all the same, and fails with
    /// [`CapError::Revoked`] when used, as it would if the revocation had
    /// come a moment later (ADR-0015 §3).
    ///
    /// # Errors
    ///
    /// [`CapError::TableFull`] or [`CapError::ReceiveQuotaFull`]; it is
    /// released.
    pub fn store(&self, arrived: CarriedCap) -> Result<CapHandle, CapError> {
        let CarriedCap {
            capability,
            node,
            sender,
        } = arrived;
        self.insert_entry(if sender == self.owner {
            CapEntry::new(capability, node)
        } else {
            CapEntry::received(capability, node)
        })
    }

    /// Remove every capability to `object` from this table. Descendants in
    /// other tables would survive, as with [`remove`](Self::remove).
    pub fn remove_object(&self, object: ObjectRef) {
        self.table.lock().remove_object(object, |node| {
            // Dead nodes need no release.
            let _ = DERIVATION_TREE.lock().release(node);
        });
    }

    /// Derive a child of the capability `handle` names, with `rights ⊆` its
    /// rights, into this same table (ADR-0010 §3). No `GRANT` is needed:
    /// authority does not leave the process.
    ///
    /// # Errors
    ///
    /// Any lookup error, [`CapError::InsufficientRights`] on escalation,
    /// [`CapError::TreeFull`] or [`CapError::TableFull`].
    pub fn derive(&self, handle: CapHandle, rights: Rights) -> Result<CapHandle, CapError> {
        self.derive_as(handle, |cap| cap.child(rights))
    }

    /// [`derive`](Self::derive) from an endpoint capability, giving the child
    /// `badge` (ADR-0015 §1).
    ///
    /// # Errors
    ///
    /// As [`derive`](Self::derive), plus those of
    /// [`Capability::badged_child`].
    pub fn derive_badged(
        &self,
        handle: CapHandle,
        rights: Rights,
        badge: NonZeroU64,
    ) -> Result<CapHandle, CapError> {
        self.derive_as(handle, |cap| cap.badged_child(rights, badge))
    }

    /// [`derive`](Self::derive) from a capability to I/O ports or device
    /// memory, for only `count` of them, leaving out the first `skip`
    /// (ADR-0016 §2).
    ///
    /// # Errors
    ///
    /// As [`derive`](Self::derive), plus those of
    /// [`Capability::partial_child`].
    pub fn derive_part(
        &self,
        handle: CapHandle,
        rights: Rights,
        skip: u64,
        count: u64,
    ) -> Result<CapHandle, CapError> {
        self.derive_as(handle, |cap| cap.partial_child(rights, skip, count))
    }

    /// Check that `handle` names the authority to open devices, and allows it.
    ///
    /// # Errors
    ///
    /// As [`check`](Self::check).
    pub fn check_devices_authority(&self, handle: CapHandle) -> Result<(), CapError> {
        self.check(handle, ObjectType::Devices, Rights::WRITE)
            .map(drop)
    }

    /// Derive from the authority to open devices a capability to `device`,
    /// which the caller has taken from the device table (ADR-0017 §3).
    ///
    /// # Errors
    ///
    /// As [`derive`](Self::derive), plus those of
    /// [`Capability::opened_device`].
    pub fn open_device(&self, handle: CapHandle, device: ObjectRef) -> Result<CapHandle, CapError> {
        self.derive_as(handle, |cap| cap.opened_device(device))
    }

    fn derive_as(
        &self,
        handle: CapHandle,
        child: impl FnOnce(Capability) -> Result<Capability, CapError>,
    ) -> Result<CapHandle, CapError> {
        let parent = self.lookup_entry(handle)?;
        let result = self
            .child_of(parent, child)
            .and_then(|child| self.store(child));
        match result {
            Ok(child) => log::trace!(
                "cap.derive pid={} handle={:#x} -> {:#x}",
                self.owner,
                handle.raw(),
                child.raw()
            ),
            Err(error) => self.deny("derive", handle, error),
        }
        result
    }

    /// Delete this process's copy of the capability `handle` names. Its
    /// descendants, including copies delegated to other processes, stay
    /// valid and revocable (ADR-0010 §1).
    ///
    /// # Errors
    ///
    /// See [`CapabilityTable::remove`]. Removing an already revoked
    /// capability succeeds: the slot is simply cleared.
    pub fn remove(&self, handle: CapHandle) -> Result<Capability, CapError> {
        let result = self.table.lock().remove(handle);
        match result {
            Ok(entry) => {
                // A dead node needs no release; the slot is cleared either way.
                let _ = DERIVATION_TREE.lock().release(entry.node());
                log::trace!(
                    "cap.remove pid={} handle={:#x} type={:?}",
                    self.owner,
                    handle.raw(),
                    entry.capability().object_type()
                );
            }
            Err(error) => self.deny("remove", handle, error),
        }
        result.map(|entry| entry.capability())
    }

    /// Revoke the capability `handle` names and every capability derived
    /// from it, in any process, then clear this slot. Returns the number of
    /// capability instances revoked (the subtree's held nodes).
    ///
    /// Holders elsewhere lose access immediately: their next use fails with
    /// [`CapError::Revoked`] and clears their slot.
    ///
    /// # Errors
    ///
    /// Any lookup error, including [`CapError::Revoked`] if an ancestor was
    /// revoked first.
    pub fn revoke(&self, handle: CapHandle) -> Result<usize, CapError> {
        let entry = self.lookup_entry(handle)?;
        let result = DERIVATION_TREE.lock().revoke(entry.node());
        // Our own slot goes either way; a racing revoke already killed it.
        let _ = self.table.lock().remove(handle);
        match result {
            Ok(count) => log::debug!(
                "cap.revoke pid={} handle={:#x} type={:?} subtree={count}",
                self.owner,
                handle.raw(),
                entry.capability().object_type()
            ),
            Err(error) => self.deny("revoke", handle, error),
        }
        result
    }

    /// Give up every capability, as [`remove`](Self::remove) does with one.
    /// For a process that has ended, which may stay known for a while.
    pub fn remove_all(&self) {
        let mut table = self.table.lock();
        let mut tree = DERIVATION_TREE.lock();
        table.retain(|node| {
            // Revoked entries have dead nodes; nothing to release.
            let _ = tree.release(node);
            false
        });
    }

    /// The process this space belongs to.
    pub fn owner(&self) -> ProcessId {
        self.owner
    }

    /// Number of occupied slots holding capabilities delegated in by other
    /// processes (ADR-0011 §4).
    pub fn received(&self) -> usize {
        self.table.lock().received_count()
    }

    /// Number of occupied slots. Revoked entries count until they are
    /// touched or swept (ADR-0010 §4).
    pub fn occupied(&self) -> usize {
        self.table.lock().occupied()
    }

    /// How many operations on this space have failed with `error`.
    pub fn denials(&self, error: CapError) -> u64 {
        self.denials[error.index()].load(Ordering::Relaxed)
    }

    /// Copy out the live entry `handle` names. A revoked entry is cleared
    /// from the table and reported as [`CapError::Revoked`].
    fn lookup_entry(&self, handle: CapHandle) -> Result<CapEntry, CapError> {
        let entry = self.table.lock().lookup(handle);
        let result = entry.and_then(|entry| {
            if DERIVATION_TREE.lock().is_live(entry.node()) {
                Ok(entry)
            } else {
                // Lazy clearing. The generation check makes this a no-op if
                // the slot changed since the lookup.
                let _ = self.table.lock().remove(handle);
                Err(CapError::Revoked)
            }
        });
        if let Err(error) = result {
            self.deny("lookup", handle, error);
        }
        result
    }

    /// The capability that `child` makes of `parent`, with a node below it.
    fn child_of(
        &self,
        parent: CapEntry,
        child: impl FnOnce(Capability) -> Result<Capability, CapError>,
    ) -> Result<CarriedCap, CapError> {
        let capability = child(parent.capability())?;
        let node = DERIVATION_TREE.lock().create_child(parent.node())?;
        Ok(CarriedCap {
            capability,
            node,
            sender: self.owner,
        })
    }

    /// Store `entry`, sweeping revoked entries before giving up on a full
    /// table or received quota. On failure the entry's node is released, so
    /// nothing leaks.
    fn insert_entry(&self, entry: CapEntry) -> Result<CapHandle, CapError> {
        let mut table = self.table.lock();
        let mut result = table.insert(entry);
        if matches!(
            result,
            Err(CapError::TableFull | CapError::ReceiveQuotaFull)
        ) {
            let tree = DERIVATION_TREE.lock();
            let swept = table.retain(|node| tree.is_live(node));
            drop(tree);
            if swept > 0 {
                result = table.insert(entry);
            }
        }
        drop(table);
        if result.is_err() {
            let _ = DERIVATION_TREE.lock().release(entry.node());
        }
        result
    }

    fn deny(&self, op: &str, handle: CapHandle, error: CapError) {
        self.denials[error.index()].fetch_add(1, Ordering::Relaxed);
        log::debug!(
            "cap.denied pid={} op={op} handle={:#x} error={error:?}",
            self.owner,
            handle.raw()
        );
    }
}

impl Drop for CapabilitySpace {
    fn drop(&mut self) {
        self.remove_all();
    }
}

impl core::fmt::Debug for CapabilitySpace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CapabilitySpace")
            .field("owner", &self.owner)
            // try_lock: formatting must never deadlock on a held table lock.
            .field("occupied", &self.table.try_lock().map(|t| t.occupied()))
            .finish()
    }
}
