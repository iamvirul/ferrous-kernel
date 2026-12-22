//! Boot self-test for the initial capability space (Phase 2.3.4, issue #78,
//! ADR-0012). Creates the init process, which the ring-3 test program then
//! runs as.
//!
//! Checks:
//! - 27.1 a creation whose grants do not all fit fails, registers nothing
//!   and leaks nothing. For init that means a partly granted manifest is
//!   rolled back, and the next attempt succeeds.
//! - 27.2 init is pid 1 and holds exactly the manifest.
//! - 27.3 init is created once: a second one is refused, and pid 1 stays
//!   taken even after init is removed.
//! - 27.4 a child holds exactly the capability to itself, and can neither
//!   delegate it nor add rights to it.
//! - 27.5 `sys_log` authority: a child has none until it is delegated,
//!   cannot pass on what it got without `GRANT`, and loses it on revoke.

use alloc::sync::Arc;
use alloc::vec::Vec;

use ferrous_syscall::{unpack_cap_info, SyscallError, INIT_LOG_HANDLE, SELF_HANDLE};

use super::registry::{self, create, create_init, registered, Registry, INIT_PID};
use super::{Process, ProcessCreateError, ProcessId};
use crate::cap::{
    live_nodes, mint_into, CapError, CapHandle, ObjectId, ObjectRef, ObjectType, Rights,
    DERIVATION_NODES, INIT_MANIFEST, SELF_RIGHTS,
};
use crate::sched::scheduler::{set_owner, BOOT_TASK};
use crate::syscall::cap::{
    authorize_log, sys_cap_delegate, sys_cap_derive, sys_cap_info, sys_cap_revoke,
};

/// The kernel's own pid, which owns the boot task outside this test.
const KERNEL_PID: ProcessId = ProcessId::new(0);
/// Owner of the unregistered processes that fill the derivation pool.
const FILLER_PID: ProcessId = ProcessId::new(270);

const USE: u64 = Rights::WRITE.bits() as u64;
const GRANT: u64 = Rights::GRANT.bits() as u64;

/// Run the Phase 2.3.4 self-test and leave init registered.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("Initial capability space smoke test (Phase 2.3.4)");
    failed_creation_leaves_nothing();

    // 27.2
    assert_eq!(
        ProcessId::new(0x2_0000_0003).object_id(),
        ObjectId::new(3, 2),
        "both halves of a pid must reach its object id"
    );
    let init = create_init().expect("create init");
    assert_eq!(init.id, INIT_PID);
    assert!(registry::lookup(INIT_PID).is_some());
    assert_holds_itself(&init);
    assert_eq!(
        init.capabilities().occupied(),
        1 + INIT_MANIFEST.len(),
        "init must hold the manifest and nothing else"
    );
    log::info!(
        "[OK] 27.2) init is pid {} and holds exactly its {} manifest capabilities",
        init.id.as_u64(),
        init.capabilities().occupied()
    );

    // 27.3
    assert_eq!(
        create_init().map(|p| p.id),
        Err(ProcessCreateError::InitExists)
    );
    // The real init must stay registered, so removal is checked on a
    // registry of its own.
    let mut local = Registry::new();
    local.publish(&init).expect("first init");
    assert!(local.remove(INIT_PID).is_some());
    assert_eq!(
        local.publish(&init),
        Err(ProcessCreateError::InitExists),
        "pid 1 must never be reused"
    );
    log::info!("[OK] 27.3) init is created once: a second is refused, even after removal");

    // 27.4
    let service = create().expect("create child");
    let worker = create().expect("create child");
    for child in [&service, &worker] {
        assert_holds_itself(child);
        assert_eq!(
            child.capabilities().occupied(),
            1,
            "a child starts with itself"
        );
    }
    act_as(&service);
    assert_eq!(
        sys_cap_delegate(SELF_HANDLE, worker.id.as_u64(), 0),
        Err(SyscallError::Access),
        "a process must not hand out control of itself"
    );
    assert_eq!(
        sys_cap_derive(SELF_HANDLE, GRANT),
        Err(SyscallError::Access)
    );
    log::info!("[OK] 27.4) a child holds only itself, and cannot delegate it");

    // 27.5. Handles 2.. name init's roots in init's table only.
    assert_eq!(authorize_log(INIT_LOG_HANDLE), Err(SyscallError::BadHandle));
    assert_eq!(authorize_log(SELF_HANDLE), Err(SyscallError::Access));
    act_as(&init);
    let service_log = sys_cap_delegate(INIT_LOG_HANDLE, service.id.as_u64(), USE | GRANT)
        .expect("init delegates its log authority");
    act_as(&service);
    assert_eq!(authorize_log(service_log), Ok(()));
    let worker_log = sys_cap_delegate(service_log, worker.id.as_u64(), USE)
        .expect("the service passes on a subset");
    act_as(&worker);
    assert_eq!(authorize_log(worker_log), Ok(()));
    assert_eq!(
        sys_cap_delegate(worker_log, service.id.as_u64(), USE),
        Err(SyscallError::Access),
        "without GRANT it stops here"
    );
    act_as(&service);
    assert_eq!(sys_cap_revoke(service_log), Ok(2));
    act_as(&worker);
    assert_eq!(authorize_log(worker_log), Err(SyscallError::BadHandle));
    act_as(&init);
    assert_eq!(
        authorize_log(INIT_LOG_HANDLE),
        Ok(()),
        "init keeps its root"
    );
    log::info!(
        "[OK] 27.5) sys_log: refused until delegated, not passed on without GRANT, revocable"
    );

    set_owner(BOOT_TASK, KERNEL_PID).expect("boot task exists");
    registry::unregister(service.id);
    registry::unregister(worker.id);
    log::info!("Initial capability space smoke test complete");
}

/// 27.1: fill the derivation pool, then create processes in what is left.
fn failed_creation_leaves_nothing() {
    let nodes_before = live_nodes();
    let registered_before = registered();

    let mut fillers: Vec<Process> = Vec::new();
    while live_nodes() < DERIVATION_NODES {
        let filler = Process::new(FILLER_PID).expect("filler process");
        while mint_into(filler.capabilities(), ObjectRef::DebugLog, Rights::NONE).is_ok() {}
        fillers.push(filler);
    }
    let full = Err(ProcessCreateError::Capability(CapError::TreeFull));
    assert_eq!(
        create().map(|p| p.id),
        full,
        "no node for the self capability"
    );

    // Two free nodes: init gets itself and one root, then runs out.
    let space = fillers[0].capabilities();
    for raw in [0x1_0001, 0x1_0002] {
        let handle = CapHandle::from_raw(raw).expect("well-formed handle");
        space.remove(handle).expect("free one node");
    }
    assert_eq!(live_nodes(), DERIVATION_NODES - 2);
    assert_eq!(create_init().map(|p| p.id), full);
    assert_eq!(
        live_nodes(),
        DERIVATION_NODES - 2,
        "the partly granted manifest must be released"
    );
    assert_eq!(registered(), registered_before);
    assert!(registry::lookup(INIT_PID).is_none());

    drop(fillers);
    assert_eq!(live_nodes(), nodes_before);
    log::info!("[OK] 27.1) a failed creation registers nothing and releases its partial grants");
}

fn act_as(process: &Arc<Process>) {
    set_owner(BOOT_TASK, process.id).expect("boot task exists");
}

/// `process` holds the capability to itself, and not to any other process,
/// at [`SELF_HANDLE`], which `sys_cap_info` reports to it.
fn assert_holds_itself(process: &Arc<Process>) {
    let handle = CapHandle::from_raw(SELF_HANDLE).expect("well-formed handle");
    let cap = process.capabilities().lookup(handle).expect("self held");
    // Spelled out rather than `object_id()`, which built the capability and
    // would agree with itself if it named the wrong process.
    let pid = u32::try_from(process.id.as_u64()).expect("boot pids are small");
    assert_eq!(cap.object(), ObjectRef::Process(ObjectId::new(pid, 0)));
    act_as(process);
    assert_eq!(
        sys_cap_info(SELF_HANDLE).map(unpack_cap_info),
        Ok((ObjectType::Process.as_u8(), SELF_RIGHTS.bits()))
    );
}
