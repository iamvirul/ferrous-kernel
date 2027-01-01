//! Running programs: how a process starts, ends and is waited for (ADR-0003
//! §3–§5).
//!
//! # Starting
//!
//! [`prepare`] builds a process that nobody can see yet. [`Prepared::start`]
//! makes it visible and runnable, as the last step. Until then, everything
//! can still be undone.
//!
//! # Ending
//!
//! [`end_current`] is the only way out, for `sys_exit` and for a crash. It runs
//! as the task that ends, frees everything the process held except the stack
//! it is standing on, and never returns. When it is init that ends, so does
//! everything else: the machine halts (ADR-0003 §6).
//!
//! # Waiting
//!
//! A task that waits is recorded under a lock and blocks in the same
//! interrupt-disabled scope in which it found the process still running, so it
//! cannot miss the end (as in ADR-0013 §1; one CPU only).

use alloc::sync::Arc;

use ferrous_elf::ElfError;
use ferrous_syscall::{ExitStatus, BOOTSTRAP_HANDLE};

use super::elf::{self, LoadError};
use super::process::ProgramMemory;
use super::{registry, Process, ProcessCreateError, ProcessId, ProcessState, TaskId};
use crate::arch::x86_64::cpu::{disable_interrupts, halt_forever};
use crate::arch::x86_64::syscall::jump_to_user_mode;
use crate::cap::{mint_into, CapError, CapHandle, CarriedCap, ObjectRef, Rights, INIT_MANIFEST};
use crate::memory::address_space::{AddressSpace, RegionKind, VirtualRegion};
use crate::memory::paging::VirtualAddress;
use crate::sched::scheduler::{self, SchedError, MAX_TASKS};
use crate::sync::IrqSpinLock;

/// Largest image that can be started.
pub const MAX_IMAGE_SIZE: usize = 256 * 1024;

/// Where every program's stack is. Nothing is mapped on either side.
const STACK_BASE: u64 = 0x2000_0000_0000;
const STACK_SIZE: usize = 64 * 1024;
/// RSP at the entry point: what it is after a `call`, whose return address, 0,
/// is the cleared memory above.
const INITIAL_RSP: u64 = STACK_BASE + STACK_SIZE as u64 - 8;

/// The kernel as a parent: it starts programs and waits for them.
pub const KERNEL: ProcessId = ProcessId::new(0);

/// What a parent may do with its child: wait for it (`READ`), let others do
/// so, and in the future stop it (`CONTROL`).
const PARENT_RIGHTS: Rights = Rights::READ.union(Rights::GRANT).union(Rights::CONTROL);

/// Why a program could not be started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnError {
    /// The image is not a program that can be loaded.
    Image(ElfError),
    /// There is no memory.
    OutOfMemory,
    /// No process or task entry is free.
    TableFull,
    /// A capability could not be stored.
    Capability(CapError),
}

impl From<CapError> for SpawnError {
    fn from(error: CapError) -> Self {
        SpawnError::Capability(error)
    }
}

impl From<ProcessCreateError> for SpawnError {
    fn from(error: ProcessCreateError) -> Self {
        match error {
            ProcessCreateError::OutOfMemory => SpawnError::OutOfMemory,
            // Only `create_init` can find that init exists.
            ProcessCreateError::TableFull | ProcessCreateError::InitExists => SpawnError::TableFull,
            ProcessCreateError::Capability(error) => SpawnError::Capability(error),
        }
    }
}

impl From<LoadError> for SpawnError {
    fn from(error: LoadError) -> Self {
        match error {
            LoadError::Image(error) => SpawnError::Image(error),
            // The image was checked, so its regions are valid and few. What
            // is left is that there is no memory for them.
            LoadError::Map(_) => SpawnError::OutOfMemory,
        }
    }
}

impl From<SchedError> for SpawnError {
    fn from(error: SchedError) -> Self {
        match error {
            SchedError::OutOfMemory => SpawnError::OutOfMemory,
            _ => SpawnError::TableFull,
        }
    }
}

/// Why a process cannot be waited for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    /// Its status was already collected.
    Collected,
    /// A process that waits for itself waits forever.
    Itself,
}

// ---------------------------------------------------------------------------
// Starting
// ---------------------------------------------------------------------------

/// A process that is complete, but that nobody can find and that does not run.
#[must_use = "it must be started or discarded, or its memory is lost"]
pub struct Prepared(Arc<Process>);

/// Build a process for the program in `image`, as a child of `parent`, with
/// `gift` at [`BOOTSTRAP_HANDLE`].
///
/// # Errors
///
/// [`SpawnError`]. Nothing is left behind, and the gift is released.
pub fn prepare(
    image: &[u8],
    parent: ProcessId,
    gift: Option<CarriedCap>,
) -> Result<Prepared, SpawnError> {
    let process = match registry::prepare() {
        Ok(process) => process,
        Err(error) => {
            if let Some(gift) = gift {
                gift.release();
            }
            return Err(error.into());
        }
    };
    process.set_parent(Some(parent));
    if let Some(gift) = gift {
        let handle = process.capabilities().store(gift)?;
        assert_eq!(handle.raw(), BOOTSTRAP_HANDLE, "the gift's handle is ABI");
    }
    let _interrupts_off = disable_interrupts();
    // SAFETY: interrupts are off on the only CPU, and the frame allocator was
    // initialised long before any process.
    let mut space = unsafe { AddressSpace::new() }.map_err(|_| SpawnError::OutOfMemory)?;
    // SAFETY: as above.
    match unsafe { elf::load(image, &mut space) } {
        Ok(entry) => Ok(Prepared::with_memory(
            process,
            ProgramMemory { space, entry },
        )),
        Err(error) => {
            // SAFETY: as above; nothing has ever used the space.
            unsafe { space.destroy() };
            Err(error.into())
        }
    }
}

impl Prepared {
    /// A process whose memory the caller has set up, except for the stack. For
    /// init, and for the self-test program that is not an ELF file.
    ///
    /// `process` may be registered already.
    pub fn with_memory(process: Arc<Process>, memory: ProgramMemory) -> Self {
        *process.memory().lock() = Some(memory);
        Self(process)
    }

    /// The process.
    pub fn process(&self) -> &Arc<Process> {
        &self.0
    }

    /// Undo everything.
    pub fn discard(self) {
        let _interrupts_off = disable_interrupts();
        let memory = self.0.memory().lock().take();
        if let Some(mut memory) = memory {
            // SAFETY: interrupts are off, and the process never ran, so
            // nothing uses its memory and it has no buffers.
            unsafe { memory.space.destroy() };
        }
        registry::forget(self.0.id);
    }

    /// Give the program its stack, register the process and let it run.
    ///
    /// # Errors
    ///
    /// [`SpawnError::OutOfMemory`] or [`SpawnError::TableFull`]; everything is
    /// undone.
    pub fn start(self) -> Result<Arc<Process>, SpawnError> {
        // Until this returns, the new task cannot run.
        let _interrupts_off = disable_interrupts();
        match try_start(&self.0) {
            Ok(()) => Ok(self.0),
            Err(error) => {
                self.discard();
                Err(error)
            }
        }
    }
}

/// See [`Prepared::start`]. Interrupts are off. Does not undo anything.
fn try_start(process: &Arc<Process>) -> Result<(), SpawnError> {
    let stack = VirtualRegion {
        base: VirtualAddress::try_new(STACK_BASE).expect("in the user half"),
        size: STACK_SIZE,
        kind: RegionKind::Stack,
    };
    let root = {
        let mut memory = process.memory().lock();
        let memory = memory.as_mut().expect("a prepared process has memory");
        // SAFETY: interrupts are off on the only CPU.
        unsafe { memory.space.map_region(stack) }.map_err(|_| SpawnError::OutOfMemory)?;
        memory.space.pml4_phys()
    };
    if registry::lookup(process.id).is_none() {
        registry::register(process)?;
    }
    // SAFETY: the space maps the kernel like every other, and is only freed by
    // `end`, after its only task has left it.
    unsafe { scheduler::spawn_user(process.id, root, enter_program) }?;
    Ok(())
}

/// Start the program in `image` as a child of `parent`, and give `parent` a
/// capability to it.
///
/// # Errors
///
/// [`SpawnError`]; nothing is left behind.
pub fn spawn(
    parent: &Process,
    image: &[u8],
    gift: Option<CarriedCap>,
) -> Result<CapHandle, SpawnError> {
    let prepared = prepare(image, parent.id, gift)?;
    let child = ObjectRef::Process(prepared.process().id.object_id());
    let handle = match mint_into(parent.capabilities(), child, PARENT_RIGHTS) {
        Ok(handle) => handle,
        Err(error) => {
            prepared.discard();
            return Err(error.into());
        }
    };
    match prepared.start() {
        Ok(process) => {
            log::debug!("process.spawn pid={} parent={}", process.id, parent.id);
            Ok(handle)
        }
        Err(error) => {
            let _ = parent.capabilities().remove(handle);
            Err(error)
        }
    }
}

/// First code of a program's task, on its kernel stack.
fn enter_program() -> ! {
    let entry = {
        let process = registry::current().expect("started as part of its process");
        let memory = process.memory().lock();
        memory.as_ref().expect("set before it was started").entry
    };
    // SAFETY: the loader checked that `entry` is in the program, the stack was
    // mapped by `try_start`, and the scheduler has made the space active.
    unsafe { jump_to_user_mode(entry, INITIAL_RSP) }
}

/// The init program (`userspace/init`).
static INIT: &[u8] = include_bytes!(env!("FERROUS_INIT_ELF"));

/// Start init, in the process that was created for it (ADR-0012).
///
/// # Panics
///
/// If that process does not exist, holds anything but the manifest, or cannot
/// be started. The system is of no use without init.
pub fn start_init() {
    let process = registry::lookup(registry::INIT_PID).expect("init was created");
    assert_eq!(
        process.capabilities().occupied(),
        1 + INIT_MANIFEST.len(),
        "init holds itself and the manifest"
    );
    let memory = {
        let _interrupts_off = disable_interrupts();
        // SAFETY: interrupts are off on the only CPU, and the frame allocator
        // was initialised long ago.
        let mut space = unsafe { AddressSpace::new() }.expect("memory for init");
        // SAFETY: as above.
        let entry = unsafe { elf::load(INIT, &mut space) }.expect("init can be loaded");
        ProgramMemory { space, entry }
    };
    log::info!("starting init ({} bytes)", INIT.len());
    let started = Prepared::with_memory(process, memory).start();
    started.expect("init can be started");
}

// ---------------------------------------------------------------------------
// Ending
// ---------------------------------------------------------------------------

/// End the running task's process, which has exited or crashed. If it is init,
/// halt the machine.
///
/// # Panics
///
/// If the running task belongs to no process.
pub fn end_current(status: ExitStatus) -> ! {
    {
        // One scope: nobody sees a process that is half gone.
        let _interrupts_off = disable_interrupts();
        let process = registry::current().expect("only a process can end");
        end(&process, status);
        if process.id == registry::INIT_PID {
            halt_without_init(status);
        }
    }
    scheduler::exit_current()
}

/// Init has ended with `status`. That is how the system is shut down, or it
/// is a failure that nothing can recover from.
fn halt_without_init(status: ExitStatus) -> ! {
    match status {
        ExitStatus::Exited(0) => log::info!("init has shut the system down"),
        ExitStatus::Exited(code) => log::error!("init failed: it exited with code {code}"),
        ExitStatus::Crashed(vector) => {
            log::error!("init failed: it crashed with exception {vector}");
        }
    }
    log::info!("system halted");
    halt_forever()
}

fn end(process: &Process, status: ExitStatus) {
    let pid = process.id;
    process
        .try_transition(ProcessState::Active, ProcessState::Exiting)
        .expect("a process ends once");
    crate::ipc::close_owned_by(pid);
    crate::ipc::buffer::release_owned_by(pid);
    crate::io::detach_all_of(pid);
    let memory = process.memory().lock().take();
    if let Some(mut memory) = memory {
        scheduler::leave_address_space();
        // SAFETY: interrupts are off. The process has one task, the running
        // one, which has just left the space. Its buffers and device memory
        // are gone.
        unsafe { memory.space.destroy() };
    }
    process.capabilities().remove_all();
    process.finish(status).expect("it is exiting");
    registry::orphan_children_of(pid);
    let told = tell_waiters(pid, status);
    if told || process.parent().is_none() {
        registry::forget(pid);
    }
    log::debug!("process.end pid={pid} status={status:?}");
}

/// The running program caused CPU exception `vector` at `rip`. For a page
/// fault, `address` is what it tried to access. Ends its process.
pub fn crash_current(vector: u8, name: &str, rip: u64, address: Option<u64>) -> ! {
    let pid = scheduler::current_owner().unwrap_or(KERNEL);
    match address {
        Some(address) => {
            log::error!("process {pid} crashed: {name} at {rip:#x}, accessing address {address:#x}")
        }
        None => log::error!("process {pid} crashed: {name} at {rip:#x}"),
    }
    end_current(ExitStatus::Crashed(vector))
}

// ---------------------------------------------------------------------------
// Waiting
// ---------------------------------------------------------------------------

/// What a task waits for, by task slot.
#[derive(Clone, Copy)]
enum Wait {
    Nothing,
    For(ProcessId),
    Done(ExitStatus),
}

static WAITS: IrqSpinLock<[Wait; MAX_TASKS]> = IrqSpinLock::new([Wait::Nothing; MAX_TASKS]);

/// Block until process `pid` has ended, and collect how.
///
/// # Errors
///
/// [`WaitError`].
pub fn wait(pid: ProcessId) -> Result<ExitStatus, WaitError> {
    let task = scheduler::current_task().expect("processes need the scheduler");
    if scheduler::current_owner() == Some(pid) {
        return Err(WaitError::Itself);
    }
    let scope = disable_interrupts();
    {
        let process = registry::lookup_ended_too(pid).ok_or(WaitError::Collected)?;
        if let Some(status) = process.status() {
            registry::forget(pid);
            return Ok(status);
        }
    }
    WAITS.lock()[slot(task)] = Wait::For(pid);
    scheduler::block_current_with(scope);
    let outcome = core::mem::replace(&mut WAITS.lock()[slot(task)], Wait::Nothing);
    match outcome {
        Wait::Done(status) => Ok(status),
        _ => unreachable!("a task was woken before the process it waits for ended"),
    }
}

/// Give everyone who waits for `pid` its status. Returns whether anyone did.
fn tell_waiters(pid: ProcessId, status: ExitStatus) -> bool {
    let mut told = false;
    for n in 0..MAX_TASKS {
        let waits = matches!(WAITS.lock()[n], Wait::For(other) if other == pid);
        if waits {
            WAITS.lock()[n] = Wait::Done(status);
            scheduler::wake(TaskId::new(n as u64)).expect("a waiting task is blocked");
            told = true;
        }
    }
    told
}

fn slot(task: TaskId) -> usize {
    task.as_u64() as usize // < MAX_TASKS: ids are slots
}
