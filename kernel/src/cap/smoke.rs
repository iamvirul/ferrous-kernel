//! Boot self-test for the capability data structures (Phase 2.3.1, issue
//! #76, ADR-0005).
//!
//! The pure table logic is covered by `ferrous-cap`'s host tests. This test
//! checks what only the kernel can: the in-place heap construction, the
//! per-process lock wrapper, and the denial counters, all through a real
//! `Process`.
//!
//! Checks:
//! - 24.1 a table built in place on the heap is pristine; a new process has
//!   an empty capability space.
//! - 24.2 insert → check round trip; wrong type and missing rights denied.
//! - 24.3 the null handle and slot 0 are inert.
//! - 24.4 a removed capability's handle is stale even after its slot is
//!   reused.
//! - 24.5 the table holds 255 capabilities and then reports full; reserved
//!   handle bits are rejected; every denial was counted.

use super::CAP_TABLE_SLOTS;
use super::{
    live_nodes, mint_into, new_table, CapError, CapHandle, ObjectId, ObjectRef, ObjectType, Rights,
};
use crate::task::{Process, ProcessId};

/// A pid no other boot test uses.
const TEST_PID: u64 = 24;

/// Placeholder object: real minting arrives with 2.3.4's object tables.
const ENDPOINT: ObjectRef = ObjectRef::Endpoint(ObjectId::new(0, 1));

/// Run the Phase 2.3.1 capability self-test.
///
/// # Panics
///
/// On any failed check, or if the heap cannot provide a table.
pub fn smoke_test() {
    log::info!("Capability data structure smoke test (Phase 2.3.1)");

    let nodes_before = live_nodes();

    // 24.1
    let table = new_table().expect("heap must provide a capability table");
    assert!(table.is_pristine(), "in-place table is not fresh");
    assert_eq!(table.occupied(), 0);
    drop(table);
    let process = Process::new(ProcessId::new(TEST_PID)).expect("process creation");
    let caps = process.capabilities();
    assert_eq!(caps.occupied(), 0);
    log::info!(
        "[OK] 24.1) table built in place on the heap ({} slots, {} bytes); new process has 0 capabilities",
        CAP_TABLE_SLOTS,
        core::mem::size_of::<super::CapabilityTable>()
    );

    // 24.2
    let send_recv = Rights::READ | Rights::WRITE;
    let handle = mint_into(caps, ENDPOINT, send_recv).expect("mint into an empty table");
    assert_eq!(
        caps.check(handle, ObjectType::Endpoint, Rights::WRITE),
        Ok(ENDPOINT)
    );
    assert_eq!(
        caps.check(handle, ObjectType::Task, Rights::NONE),
        Err(CapError::WrongType)
    );
    assert_eq!(
        caps.check(handle, ObjectType::Endpoint, Rights::GRANT),
        Err(CapError::InsufficientRights)
    );
    log::info!("[OK] 24.2) insert/check round trip; wrong type and missing rights denied");

    // 24.3
    assert_eq!(caps.lookup(CapHandle::NULL), Err(CapError::Null));
    assert_eq!(caps.remove(CapHandle::NULL), Err(CapError::NullSlot));
    assert_ne!(handle.index(), 0, "insert must never use slot 0");
    log::info!("[OK] 24.3) null handle and slot 0 are inert");

    // 24.4
    caps.remove(handle).expect("remove a live capability");
    let reused = mint_into(caps, ENDPOINT, send_recv).expect("mint again");
    assert_eq!(reused.index(), handle.index(), "lowest free slot is reused");
    assert_ne!(reused, handle);
    assert_eq!(caps.lookup(handle), Err(CapError::StaleHandle));
    assert_eq!(caps.lookup(reused).map(|c| c.rights()), Ok(send_recv));
    log::info!(
        "[OK] 24.4) stale handle rejected after slot reuse (slot {}: generation {} -> {})",
        handle.index(),
        handle.generation(),
        reused.generation()
    );

    // 24.5
    while mint_into(caps, ENDPOINT, send_recv).is_ok() {}
    assert_eq!(caps.occupied(), CAP_TABLE_SLOTS - 1);
    assert_eq!(
        live_nodes() - nodes_before,
        caps.occupied(),
        "one derivation node per capability: the failed mint must not leak one"
    );
    assert_eq!(
        CapHandle::from_raw(1 << 48),
        Err(CapError::InvalidHandle),
        "reserved handle bits must be rejected"
    );
    for (error, expected) in [
        (CapError::WrongType, 1),
        (CapError::InsufficientRights, 1),
        (CapError::Null, 1),
        (CapError::NullSlot, 1),
        (CapError::StaleHandle, 1),
        (CapError::TableFull, 1),
    ] {
        assert_eq!(caps.denials(error), expected, "{error:?} denials");
    }
    log::info!(
        "[OK] 24.5) table full at {} capabilities; reserved handle bits rejected; all denials counted",
        caps.occupied()
    );

    log::info!("Capability data structure smoke test complete");
}
