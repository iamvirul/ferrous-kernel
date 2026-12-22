//! Boot self-test for IPC endpoints and channels (Phase 2.4.1, issue #80,
//! ADR-0006). Needs init (step 27) and live interrupts.
//!
//! The endpoint state machine and the message layout are covered by
//! `ferrous-ipc`'s host tests. This test checks the kernel side.
//!
//! Checks:
//! - 28.1 creating an endpoint needs init's `EndpointFactory`; the creator
//!   gets every right.
//! - 28.2 closing needs `CONTROL`. Afterwards every capability to the
//!   endpoint is `EPIPE`, even once its slot holds a new endpoint.
//! - 28.3 a creation that fails, because the caller's table or the endpoint
//!   table is full, leaves no endpoint behind. A channel is all or nothing.
//! - 28.4 closing one half of a channel wakes the tasks blocked on both.
//! - 28.5 unregistering a process closes its endpoints and no others.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use ferrous_syscall::{unpack_cap_info, SyscallError, INIT_ENDPOINTS_HANDLE, SELF_HANDLE};

use super::{
    close, create_channel, endpoint_count, Action, Channel, IpcError, KernelEndpoint, ENDPOINTS,
    MAX_ENDPOINTS,
};
use crate::cap::{mint_into, CapHandle, ObjectId, ObjectRef, ObjectType, Rights};
use crate::sched::scheduler::{
    block_current, current_task, exit_current, set_owner, spawn, task_state, yield_now,
    KernelStack, BOOT_TASK,
};
use crate::sync::IrqSpinLock;
use crate::syscall::cap::{sys_cap_delegate, sys_cap_info};
use crate::syscall::ipc::{sys_endpoint_close, sys_endpoint_create};
use crate::task::{registry, Process, ProcessId, TaskId, TaskState};

/// The kernel's own pid, which owns the boot task outside this test.
const KERNEL_PID: ProcessId = ProcessId::new(0);
/// `WRITE` alone: may send, but not receive, delegate or close.
const SEND_ONLY: u64 = Rights::WRITE.bits() as u64;

/// The channel the blocked tasks of 28.4 wait on.
static CHANNEL: IrqSpinLock<Option<Channel>> = IrqSpinLock::new(None);
/// How many of them ran again.
static RESUMED: AtomicUsize = AtomicUsize::new(0);

/// Run the Phase 2.4.1 IPC self-test.
///
/// # Panics
///
/// On any failed check.
pub fn smoke_test() {
    log::info!("IPC endpoint smoke test (Phase 2.4.1)");
    assert_eq!(endpoint_count(), 0, "no endpoint exists yet");
    let service = registry::create().expect("create service");
    let client = registry::create().expect("create client");

    // 28.1
    act_as(&service);
    assert_eq!(
        sys_endpoint_create(SELF_HANDLE),
        Err(SyscallError::Access),
        "another type of capability is not enough"
    );
    let no_write = give_factory(&service, Rights::GRANT);
    act_as(&service);
    assert_eq!(
        sys_endpoint_create(no_write),
        Err(SyscallError::Access),
        "the factory without WRITE is not enough"
    );
    let factory = give_factory(&service, Rights::WRITE);
    act_as(&service);
    let endpoint = sys_endpoint_create(factory).expect("create endpoint");
    let all = Rights::READ | Rights::WRITE | Rights::GRANT | Rights::CONTROL;
    assert_eq!(
        sys_cap_info(endpoint).map(unpack_cap_info),
        Ok((ObjectType::Endpoint.as_u8(), all.bits()))
    );
    assert_eq!(endpoint_count(), 1);
    log::info!("[OK] 28.1) creating an endpoint needs the factory; the creator gets every right");

    // 28.2
    let send_only =
        sys_cap_delegate(endpoint, client.id.as_u64(), SEND_ONLY).expect("give client send");
    act_as(&client);
    assert_eq!(sys_endpoint_close(send_only), Err(SyscallError::Access));
    act_as(&service);
    let old = endpoint_id(&service, endpoint);
    assert_eq!(sys_endpoint_close(endpoint), Ok(0));
    assert_eq!(endpoint_count(), 0);
    let successor = sys_endpoint_create(factory).expect("create in the freed slot");
    let new = endpoint_id(&service, successor);
    assert_eq!(new.index(), old.index(), "the slot is reused");
    assert_eq!(
        sys_endpoint_close(endpoint),
        Err(SyscallError::EndpointClosed),
        "a stale capability must not reach the new endpoint"
    );
    assert_eq!(endpoint_count(), 1);
    log::info!("[OK] 28.2) closing needs CONTROL; a stale capability is EPIPE after slot reuse");

    // 28.3
    let hoarder = registry::create().expect("create hoarder");
    let factory_copy = give_factory(&hoarder, Rights::WRITE);
    while mint_into(hoarder.capabilities(), ObjectRef::DebugLog, Rights::NONE).is_ok() {}
    act_as(&hoarder);
    assert_eq!(
        sys_endpoint_create(factory_copy),
        Err(SyscallError::TooManyCaps)
    );
    assert_eq!(endpoint_count(), 1, "the endpoint was removed again");
    registry::unregister(hoarder.id);
    let client_factory = give_factory(&client, Rights::WRITE);
    act_as(&client);
    sys_endpoint_create(client_factory).expect("the client's own endpoint");
    act_as(&service);
    while endpoint_count() < MAX_ENDPOINTS - 1 {
        sys_endpoint_create(factory).expect("fill the endpoint table");
    }
    assert_eq!(create_channel(service.id), Err(IpcError::TableFull));
    assert_eq!(
        endpoint_count(),
        MAX_ENDPOINTS - 1,
        "half a channel must not be left behind"
    );
    sys_endpoint_create(factory).expect("the last free slot");
    assert_eq!(
        sys_endpoint_create(factory),
        Err(SyscallError::SystemCapsFull)
    );
    log::info!(
        "[OK] 28.3) failed creations leave nothing: caller's table full, all {} endpoints in use",
        MAX_ENDPOINTS
    );

    // 28.4 needs two free slots, so 28.5's cleanup runs first and is
    // reported after it.
    registry::unregister(service.id);
    assert_eq!(endpoint_count(), 1, "only the client's endpoint is left");
    registry::unregister(client.id);
    assert_eq!(endpoint_count(), 0);
    set_owner(BOOT_TASK, KERNEL_PID).expect("boot task exists");

    closing_a_channel_wakes_both_sides();
    log::info!("[OK] 28.5) unregistering a process closes its endpoints and no others");
    log::info!("IPC endpoint smoke test complete");
}

/// 28.4: one task blocks on each half; closing one half must wake both.
fn closing_a_channel_wakes_both_sides() {
    let channel = create_channel(KERNEL_PID).expect("create channel");
    *CHANNEL.lock() = Some(channel);
    // Leaked on purpose: exited tasks are never reaped, so their stacks
    // must stay valid.
    let stack = || Box::leak(Box::new(KernelStack::new()));
    let tasks = [
        spawn(blocked_sender, stack()).expect("spawn sender"),
        spawn(blocked_receiver, stack()).expect("spawn receiver"),
    ];
    wait_for(&tasks, TaskState::Blocked);
    assert_eq!(RESUMED.load(Ordering::Acquire), 0);

    // Side A closes the half it sends on, where the sender is blocked.
    assert_eq!(close(channel.side_a().send), Ok(2), "both tasks are woken");
    wait_for(&tasks, TaskState::Exiting);
    assert_eq!(RESUMED.load(Ordering::Acquire), 2);
    assert_eq!(endpoint_count(), 0, "both halves are gone");
    assert_eq!(close(channel.side_a().receive), Err(IpcError::Closed));

    // The link works from the other half too.
    let channel = create_channel(KERNEL_PID).expect("create channel");
    assert_eq!(close(channel.side_b().send), Ok(0));
    assert_eq!(endpoint_count(), 0);
    log::info!("[OK] 28.4) closing one half of a channel wakes the tasks blocked on both");
}

fn blocked_sender() -> ! {
    block_on(|c| c.side_a().send, KernelEndpoint::send)
}

fn blocked_receiver() -> ! {
    block_on(|c| c.side_a().receive, KernelEndpoint::receive)
}

/// Queue the running task on one half of [`CHANNEL`], block, and record
/// that it ran again. The test waits until it has blocked, so the wake-up
/// cannot come too early.
fn block_on(
    half: fn(&Channel) -> ObjectId,
    queue: fn(&mut KernelEndpoint, u16) -> Result<Action<u16>, super::EndpointError>,
) -> ! {
    let id = half(CHANNEL.lock().as_ref().expect("channel is set"));
    let task = current_task().expect("scheduler is running").as_u64() as u16;
    let action = queue(ENDPOINTS.lock().get_mut(id).expect("still open"), task);
    assert_eq!(action, Ok(Action::Block));
    block_current();
    RESUMED.fetch_add(1, Ordering::AcqRel);
    exit_current()
}

fn wait_for(tasks: &[TaskId], state: TaskState) {
    while !tasks.iter().all(|&t| task_state(t) == Some(state)) {
        yield_now();
    }
}

/// Init delegates its endpoint factory to `process` with `rights`.
fn give_factory(process: &Arc<Process>, rights: Rights) -> u64 {
    act_as(&registry::lookup(registry::INIT_PID).expect("init exists"));
    sys_cap_delegate(
        INIT_ENDPOINTS_HANDLE,
        process.id.as_u64(),
        rights.bits().into(),
    )
    .expect("init delegates the factory")
}

fn endpoint_id(process: &Arc<Process>, handle: u64) -> ObjectId {
    let handle = CapHandle::from_raw(handle).expect("well-formed handle");
    match process.capabilities().lookup(handle).map(|c| c.object()) {
        Ok(ObjectRef::Endpoint(id)) => id,
        other => panic!("not an endpoint: {other:?}"),
    }
}

fn act_as(process: &Arc<Process>) {
    set_owner(BOOT_TASK, process.id).expect("boot task exists");
}
