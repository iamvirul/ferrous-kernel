//! Boot self-test for capability syscalls and the process registry
//! (Phase 2.3.3, issue #79, ADR-0011).
//!
//! Runs in kernel mode before the ring-3 test program, which then exercises
//! the same handlers through real `syscall` instructions.
//!
//! Checks:
//! - 26.1 registry: pids are monotonic from 2 (1 is init's) and never
//!   reused; lookup and unregister work.
//! - 26.2 the caller comes from the scheduler: a kernel-owned task has no
//!   process (`EBADF`), and `set_owner` makes the boot task act as a
//!   registered process.
//! - 26.3 received quota: a flooded target refuses delegation #129 with
//!   `EMFILE`, can still derive from its own capability, and regains quota
//!   once the flood is revoked (dead received entries are swept).
//! - 26.4 every `CapError` maps to its ADR-0011 errno.
//! - 26.5 the handlers validate arguments and apply the uniform
//!   revoked-handle rule (`remove` of a revoked handle is `EBADF`, and so is
//!   `delegate` of one, even to an unknown pid, which reclaims its slot).
//! - 26.6 node pool: deriving from the newest leaf and removing the previous
//!   one, more times than the pool has nodes, leaves the live node count
//!   unchanged.
//! - 26.7 no ambient authority: back as the kernel, a live capability of a
//!   registered process is `EBADF`.

use ferrous_syscall::{unpack_cap_info, SyscallError};

use super::cap::{
    errno, sys_cap_delegate, sys_cap_derive, sys_cap_info, sys_cap_remove, sys_cap_revoke,
};
use crate::cap::{
    delegate, live_nodes, mint_into, CapError, ObjectId, ObjectRef, ObjectType, Rights,
    DERIVATION_NODES, RECEIVED_LIMIT,
};
use crate::sched::scheduler::{current_owner, set_owner, BOOT_TASK};
use crate::task::{registry, ProcessId};

/// The kernel's own pid: kernel tasks belong to no registered process.
const KERNEL_PID: ProcessId = ProcessId::new(0);

/// Placeholder object: real object tables arrive with later phases.
const ENDPOINT: ObjectRef = ObjectRef::Endpoint(ObjectId::new(2, 1));

/// A pid the registry has not handed out yet at this point in boot.
const UNKNOWN_PID: u64 = u32::MAX as u64;

/// Run the Phase 2.3.3 capability syscall self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("Capability syscall smoke test (Phase 2.3.3)");
    assert_eq!(current_owner(), Some(KERNEL_PID), "boot runs as the kernel");

    // 26.1
    let a = registry::create().expect("create process A");
    let b = registry::create().expect("create process B");
    assert!(
        a.id > registry::INIT_PID && b.id > a.id,
        "pids are monotonic, after init's reserved pid"
    );
    assert!(registry::lookup(a.id).is_some_and(|p| p.id == a.id));
    let gone = registry::create().expect("create process C");
    let gone_pid = gone.id;
    drop(gone);
    assert!(registry::unregister(gone_pid).is_some());
    assert!(registry::lookup(gone_pid).is_none());
    let next = registry::create().expect("create process D");
    assert!(next.id > gone_pid, "pids are never reused");
    registry::unregister(next.id);
    log::info!("[OK] 26.1) registry: monotonic pids, lookup, unregister, no reuse");

    // 26.2
    assert!(registry::current().is_none(), "the kernel has no process");
    assert_eq!(sys_cap_info(0x1_0001), Err(SyscallError::BadHandle));
    set_owner(BOOT_TASK, a.id).expect("boot task exists");
    assert!(registry::current().is_some_and(|p| p.id == a.id));
    log::info!(
        "[OK] 26.2) caller from the scheduler: kernel task has no capabilities; set_owner works"
    );

    // 26.3
    let grant = Rights::READ | Rights::GRANT;
    let a_root = mint_into(a.capabilities(), ENDPOINT, grant).expect("mint into A");
    let b_root = mint_into(b.capabilities(), ENDPOINT, grant).expect("mint into B");
    for _ in 0..RECEIVED_LIMIT {
        delegate(a.capabilities(), a_root, b.capabilities(), Rights::READ)
            .expect("delegation within quota");
    }
    assert_eq!(
        delegate(a.capabilities(), a_root, b.capabilities(), Rights::READ),
        Err(CapError::ReceiveQuotaFull)
    );
    assert_eq!(b.capabilities().received(), RECEIVED_LIMIT);
    b.capabilities()
        .derive(b_root, Rights::READ)
        .expect("a flooded target can still derive");
    // Revoking the flood leaves 128 dead received entries in B. The next
    // delegation sweeps them, reopening the quota.
    a.capabilities().revoke(a_root).expect("revoke the flood");
    let a_root = mint_into(a.capabilities(), ENDPOINT, grant).expect("mint into A again");
    delegate(a.capabilities(), a_root, b.capabilities(), Rights::READ)
        .expect("revoked received entries are swept");
    assert_eq!(b.capabilities().received(), 1);
    log::info!(
        "[OK] 26.3) received quota: delegation {} refused (EMFILE); target still derives; revoking reopens it",
        RECEIVED_LIMIT + 1
    );

    // 26.4
    for error in CapError::ALL {
        let expected = match error {
            CapError::InvalidHandle
            | CapError::Null
            | CapError::NullSlot
            | CapError::EmptySlot
            | CapError::StaleHandle
            | CapError::Revoked => SyscallError::BadHandle,
            CapError::WrongType | CapError::InsufficientRights | CapError::AlreadyBadged => {
                SyscallError::Access
            }
            CapError::InvalidRights | CapError::OutOfRange => SyscallError::Invalid,
            CapError::TableFull | CapError::ReceiveQuotaFull => SyscallError::TooManyCaps,
            CapError::TreeFull => SyscallError::SystemCapsFull,
            CapError::ObjectGone => SyscallError::NoProcess,
        };
        assert_eq!(errno(error), expected, "{error:?}");
    }
    log::info!(
        "[OK] 26.4) all {} capability errors map to their errnos",
        CapError::COUNT
    );

    // 26.5 (boot task still acts as A)
    let root = a_root.raw();
    assert_eq!(
        sys_cap_info(root).map(unpack_cap_info),
        Ok((ObjectType::Endpoint.as_u8(), grant.bits()))
    );
    assert_eq!(sys_cap_derive(root, 1 << 32), Err(SyscallError::Invalid));
    assert_eq!(sys_cap_derive(root, 1 << 5), Err(SyscallError::Invalid));
    assert_eq!(sys_cap_info(1 << 48), Err(SyscallError::BadHandle));
    assert_eq!(
        sys_cap_delegate(root, UNKNOWN_PID, Rights::READ.bits().into()),
        Err(SyscallError::NoProcess)
    );
    let child = sys_cap_derive(root, Rights::READ.bits().into()).expect("derive");
    let other = sys_cap_derive(root, grant.bits().into()).expect("derive");
    assert!(sys_cap_revoke(root).is_ok_and(|n| n >= 3));
    assert_eq!(
        sys_cap_remove(child),
        Err(SyscallError::BadHandle),
        "remove of a revoked handle is EBADF"
    );
    let occupied = a.capabilities().occupied();
    assert_eq!(
        sys_cap_delegate(other, UNKNOWN_PID, Rights::READ.bits().into()),
        Err(SyscallError::BadHandle),
        "a revoked source is EBADF before the target is resolved"
    );
    assert_eq!(
        a.capabilities().occupied(),
        occupied - 1,
        "and its slot is reclaimed"
    );
    log::info!(
        "[OK] 26.5) handlers validate arguments; a revoked handle is EBADF for remove and delegate"
    );

    // 26.6 (still as A). Before ADR-0010's release splice, each removed
    // parent stayed as an unheld interior node, so this loop filled the
    // shared pool (ENFILE) while A held only three slots.
    let root = mint_into(a.capabilities(), ENDPOINT, grant).expect("mint into A");
    let baseline = live_nodes();
    let mut leaf = sys_cap_derive(root.raw(), Rights::READ.bits().into()).expect("derive");
    for _ in 0..DERIVATION_NODES {
        let next = sys_cap_derive(leaf, Rights::READ.bits().into()).expect("derive from leaf");
        assert_eq!(sys_cap_remove(leaf), Ok(0));
        leaf = next;
    }
    assert_eq!(live_nodes(), baseline + 1, "only the held leaf was added");
    assert_eq!(
        sys_cap_revoke(root.raw()),
        Ok(2),
        "the root still reaches it"
    );
    log::info!(
        "[OK] 26.6) node pool: {} derive-and-remove rounds leave it unchanged",
        DERIVATION_NODES
    );

    // Back as the kernel, A's live capability must be out of reach: there
    // is no fallback to any registered process (no ambient authority).
    let probe = mint_into(a.capabilities(), ENDPOINT, Rights::READ).expect("mint probe");
    set_owner(BOOT_TASK, KERNEL_PID).expect("boot task exists");
    assert_eq!(
        sys_cap_info(probe.raw()),
        Err(SyscallError::BadHandle),
        "a kernel task must not act as any process"
    );
    log::info!("[OK] 26.7) a kernel task cannot use a registered process's live capability");
    registry::unregister(a.id);
    registry::unregister(b.id);
    log::info!("Capability syscall smoke test complete");
}
