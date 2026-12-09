//! Kernel capability layer (Phase 2.3.1, ADR-0005).
//!
//! The pure types live in `ferrous-cap`. This module adds what needs the
//! kernel:
//!
//! - [`CapabilitySpace`]: a process's table behind its own lock, built in
//!   place on the heap, with per-error denial counters and trace events.
//! - [`mint`]: the single minting entry point (the audit list for new
//!   capabilities).
//!
//! # Authorization path (ADR-0005 §7)
//!
//! [`CapabilitySpace::check`] locks the table, copies the capability out,
//! and releases the lock before the caller resolves the object in its own
//! object table. A capability-table lock is therefore never held while an
//! object-table lock is taken. Interrupt handlers never touch a capability
//! table.

mod smoke;

use alloc::alloc::{alloc, Layout};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicU64, Ordering};

pub use ferrous_cap::{
    CapError, CapHandle, Capability, CapabilityTable, ObjectId, ObjectRef, ObjectType, Rights,
    Slot, CAP_TABLE_SLOTS,
};
pub use smoke::smoke_test;

use crate::sync::IrqSpinLock;
use crate::task::ProcessId;

/// The kernel heap could not provide a capability table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfMemory;

/// Mint a capability. Every new capability in the kernel comes from here or
/// from derivation (2.3.2), so the call sites of this function are the
/// minting audit list (ADR-0005 §3).
///
/// # Errors
///
/// [`CapError::InvalidRights`] if `rights` has bits that mean nothing for
/// the object type. That is a kernel bug, so debug builds panic on it.
pub fn mint(object: ObjectRef, rights: Rights) -> Result<Capability, CapError> {
    let result = Capability::new(object, rights);
    debug_assert!(
        result.is_ok(),
        "minted {:?} with rights {:#x} outside its valid mask {:#x}",
        object.object_type(),
        rights.bits(),
        object.object_type().valid_rights().bits()
    );
    result
}

/// Build a fresh capability table directly in heap memory.
///
/// `Box::new` would build the ~5 KiB table on the stack first in debug
/// builds, and `Box::new_uninit` aborts on allocation failure, so the table
/// is allocated by hand and each slot is written in place (ADR-0005 §4).
///
/// # Errors
///
/// [`OutOfMemory`] if the heap cannot satisfy the allocation.
fn new_table() -> Result<Box<CapabilityTable>, OutOfMemory> {
    let layout = Layout::new::<CapabilityTable>();
    // SAFETY: `layout` has non-zero size (the table is 5 KiB).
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

    /// Store `cap` and return its handle.
    ///
    /// # Errors
    ///
    /// [`CapError::TableFull`].
    pub fn insert(&self, cap: Capability) -> Result<CapHandle, CapError> {
        let result = self.table.lock().insert(cap);
        match result {
            Ok(handle) => log::trace!(
                "cap.insert pid={} handle={:#x} type={:?} rights={:#x}",
                self.owner,
                handle.raw(),
                cap.object_type(),
                cap.rights().bits()
            ),
            Err(error) => self.deny("insert", CapHandle::NULL, error),
        }
        result
    }

    /// Copy out the capability `handle` names. The lock is released before
    /// this returns.
    ///
    /// # Errors
    ///
    /// See [`CapabilityTable::lookup`].
    pub fn lookup(&self, handle: CapHandle) -> Result<Capability, CapError> {
        let result = self.table.lock().lookup(handle).copied();
        if let Err(error) = result {
            self.deny("lookup", handle, error);
        }
        result
    }

    /// Remove the capability `handle` names; every handle to it goes stale.
    ///
    /// # Errors
    ///
    /// See [`CapabilityTable::remove`].
    pub fn remove(&self, handle: CapHandle) -> Result<Capability, CapError> {
        let result = self.table.lock().remove(handle);
        match result {
            Ok(cap) => log::trace!(
                "cap.remove pid={} handle={:#x} type={:?}",
                self.owner,
                handle.raw(),
                cap.object_type()
            ),
            Err(error) => self.deny("remove", handle, error),
        }
        result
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
        let cap = self.lookup(handle)?;
        let result = cap.require(expected, needed);
        if let Err(error) = result {
            self.deny("check", handle, error);
        }
        result
    }

    /// Number of occupied slots.
    pub fn occupied(&self) -> usize {
        self.table.lock().occupied()
    }

    /// How many operations on this space have failed with `error`.
    pub fn denials(&self, error: CapError) -> u64 {
        self.denials[error.index()].load(Ordering::Relaxed)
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

impl core::fmt::Debug for CapabilitySpace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CapabilitySpace")
            .field("owner", &self.owner)
            // try_lock: formatting must never deadlock on a held table lock.
            .field("occupied", &self.table.try_lock().map(|t| t.occupied()))
            .finish()
    }
}
