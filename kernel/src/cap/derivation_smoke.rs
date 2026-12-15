//! Boot self-test for capability derivation, delegation and revocation
//! (Phase 2.3.2, issue #77, ADR-0010).
//!
//! The tree's invariants are covered by `ferrous-cap`'s host tests. This
//! test drives the kernel API across three real processes, where only the
//! global tree connects their tables.
//!
//! Checks:
//! - 25.1 derive: a same-table child with fewer rights works, including
//!   from a parent without `GRANT`; asking for a right the parent lacks is
//!   denied.
//! - 25.2 delegate: without `GRANT` it is denied; with it, A → B → C builds
//!   a three-process chain.
//! - 25.3 revoke from the middle: B's revoke kills B's and C's copies,
//!   while A's capabilities survive; C's dead slot is cleared lazily.
//! - 25.4 remove keeps descendants: B deletes its copy, C's grandchild still
//!   works, and revoking A's root then kills everything below it.
//! - 25.5 no leaks: after the processes are dropped, the tree is back to
//!   its starting node count.

use super::{delegate, live_nodes, mint_into, CapError, ObjectId, ObjectRef, ObjectType, Rights};
use crate::task::{Process, ProcessId};

/// Pids no other boot test uses.
const PID_A: u64 = 251;
const PID_B: u64 = 252;
const PID_C: u64 = 253;

/// Placeholder object: real minting arrives with 2.3.4's object tables.
const ENDPOINT: ObjectRef = ObjectRef::Endpoint(ObjectId::new(1, 1));

/// Run the Phase 2.3.2 derivation self-test.
///
/// # Panics
///
/// On any failed check, or if the heap cannot provide the test processes.
pub fn smoke_test() {
    log::info!("Capability derivation smoke test (Phase 2.3.2)");
    let baseline = live_nodes();
    run_checks();
    // 25.5: the processes (and their spaces) were dropped by `run_checks`.
    let after = live_nodes();
    assert_eq!(
        after, baseline,
        "derivation nodes leaked: {after} live, {baseline} before"
    );
    log::info!("[OK] 25.5) no leaked derivation nodes ({after} live after teardown)");
    log::info!("Capability derivation smoke test complete");
}

fn run_checks() {
    let process = |pid| Process::new(ProcessId::new(pid)).expect("process creation");
    let (proc_a, proc_b, proc_c) = (process(PID_A), process(PID_B), process(PID_C));
    let (a, b, c) = (
        proc_a.capabilities(),
        proc_b.capabilities(),
        proc_c.capabilities(),
    );
    let all = Rights::READ | Rights::WRITE | Rights::GRANT;
    let read_grant = Rights::READ | Rights::GRANT;

    // 25.1
    let a_root = mint_into(a, ENDPOINT, all).expect("mint root");
    let a_read = a.derive(a_root, Rights::READ).expect("derive read-only");
    assert_eq!(
        a.check(a_read, ObjectType::Endpoint, Rights::READ),
        Ok(ENDPOINT)
    );
    // Same-table derivation needs no GRANT: a_read has none.
    let a_read_copy = a
        .derive(a_read, Rights::READ)
        .expect("derive without GRANT");
    a.remove(a_read_copy).expect("drop the extra child");
    assert_eq!(
        a.derive(a_read, Rights::WRITE),
        Err(CapError::InsufficientRights),
        "rights must never grow"
    );
    log::info!("[OK] 25.1) derive: same-table child with fewer rights; escalation denied");

    // 25.2
    assert_eq!(
        delegate(a, a_read, b, Rights::READ),
        Err(CapError::InsufficientRights),
        "delegation needs GRANT"
    );
    let b_cap = delegate(a, a_root, b, read_grant).expect("A -> B");
    let c_cap = delegate(b, b_cap, c, Rights::READ).expect("B -> C");
    assert_eq!(
        c.check(c_cap, ObjectType::Endpoint, Rights::READ),
        Ok(ENDPOINT)
    );
    assert_eq!(
        delegate(c, c_cap, a, Rights::READ),
        Err(CapError::InsufficientRights),
        "C was not given GRANT"
    );
    log::info!("[OK] 25.2) delegate: denied without GRANT; chain A -> B -> C built");

    // 25.3
    assert_eq!(b.revoke(b_cap), Ok(2), "B's copy and C's grandchild");
    assert_eq!(c.occupied(), 1, "C's dead entry is still in its slot");
    assert_eq!(c.lookup(c_cap), Err(CapError::Revoked));
    assert_eq!(c.occupied(), 0, "and is cleared on first use");
    assert_eq!(c.lookup(c_cap), Err(CapError::StaleHandle));
    assert_eq!(b.occupied(), 0, "B's own slot is cleared by its revoke");
    assert!(a.lookup(a_root).is_ok() && a.lookup(a_read).is_ok());
    log::info!("[OK] 25.3) revoke from the middle: B and C lose access, A keeps its capabilities");

    // 25.4
    let b_cap = delegate(a, a_root, b, read_grant).expect("A -> B again");
    let c_cap = delegate(b, b_cap, c, Rights::READ).expect("B -> C again");
    b.remove(b_cap).expect("B deletes its copy");
    assert_eq!(
        c.check(c_cap, ObjectType::Endpoint, Rights::READ),
        Ok(ENDPOINT),
        "the delegate keeps its capability after the delegator deletes"
    );
    // a_root, a_read and C's copy. B's removed node was spliced out, so
    // it no longer uses the pool.
    assert_eq!(a.revoke(a_root), Ok(3));
    assert_eq!(c.lookup(c_cap), Err(CapError::Revoked));
    assert_eq!(a.lookup(a_read), Err(CapError::Revoked));
    log::info!(
        "[OK] 25.4) remove keeps delegated children; revoking the root reaches them (3 revoked)"
    );

    // Leave a live chain behind so 25.5 also checks Drop releases nodes.
    let a_root = mint_into(a, ENDPOINT, all).expect("mint for teardown");
    let b_cap = delegate(a, a_root, b, read_grant).expect("A -> B for teardown");
    delegate(b, b_cap, c, Rights::READ).expect("B -> C for teardown");
}
