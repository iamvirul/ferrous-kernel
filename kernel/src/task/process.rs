//! Process structure and related types (Phase 2.1.1).

use core::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};

use ferrous_syscall::ExitStatus;

use super::TaskId;
use crate::cap::{CapError, CapabilitySpace, ObjectId, OutOfMemory};
use crate::memory::address_space::AddressSpace;
use crate::sync::IrqSpinLock;

/// Maximum number of tasks a single process may own simultaneously.
///
/// Sized to avoid heap allocation in the fixed array while covering all
/// practical kernel workloads in Phase 2. A slab allocator (Phase 2.2) will
/// relax this constraint.
pub const MAX_TASKS_PER_PROCESS: usize = 16;

// ---------------------------------------------------------------------------
// ProcessId
// ---------------------------------------------------------------------------

/// Opaque, unforgeable identifier for a [`Process`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct ProcessId(u64);

impl ProcessId {
    /// Construct a `ProcessId` from a raw value.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Return the underlying raw value.
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// The [`ObjectId`] that names this process in a capability.
    ///
    /// Pids are never reused (ADR-0011 §3), so the whole 64-bit value
    /// already names one incarnation: the low half goes in the index and
    /// the high half in the generation (ADR-0012 §2).
    pub const fn object_id(self) -> ObjectId {
        ObjectId::new(self.0 as u32, (self.0 >> 32) as u32)
    }

    /// The process a capability names: the inverse of
    /// [`object_id`](Self::object_id).
    pub const fn from_object_id(id: ObjectId) -> Self {
        Self((id.generation() as u64) << 32 | id.index() as u64)
    }
}

impl core::fmt::Display for ProcessId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "pid({})", self.0)
    }
}

// ---------------------------------------------------------------------------
// ProcessState
// ---------------------------------------------------------------------------

/// Lifecycle state of a [`Process`].
///
/// # State machine
///
/// ```text
///   Active ──(exits or crashes)──► Exiting ──(resources freed)──► Zombie
/// ```
///
/// A `Zombie` process keeps its pid and how it ended until its parent has
/// collected that, or has ended itself (ADR-0003 §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ProcessState {
    /// Normally running; may have one or more active tasks.
    Active = 0,
    /// Exit in progress; tasks being torn down, resources being freed.
    Exiting = 1,
    /// All resources freed; its status can be collected.
    Zombie = 2,
}

impl ProcessState {
    /// Returns `true` if the `self → next` transition is permitted.
    pub const fn can_transition_to(self, next: ProcessState) -> bool {
        matches!(
            (self, next),
            (ProcessState::Active, ProcessState::Exiting)
                | (ProcessState::Exiting, ProcessState::Zombie)
        )
    }

    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            0 => ProcessState::Active,
            1 => ProcessState::Exiting,
            2 => ProcessState::Zombie,
            _ => panic!("ProcessState: unrecognised discriminant {}", v),
        }
    }
}

// ---------------------------------------------------------------------------
// ProcessStateError
// ---------------------------------------------------------------------------

/// Error returned by [`Process::try_transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStateError {
    /// The requested transition is not permitted by the state machine.
    InvalidTransition {
        from: ProcessState,
        to: ProcessState,
    },
    /// CAS failed: actual state differed from expected.
    UnexpectedState {
        expected: ProcessState,
        actual: ProcessState,
    },
}

// ---------------------------------------------------------------------------
// ProcessTaskError
// ---------------------------------------------------------------------------

/// Error returned by [`Process::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessCreateError {
    /// The kernel heap could not provide the process's capability table.
    OutOfMemory,
    /// The process registry is full (`registry::MAX_PROCESSES`).
    TableFull,
    /// Init was already created; it is created once per boot (ADR-0012 §5).
    InitExists,
    /// An initial capability could not be granted.
    Capability(CapError),
}

impl From<CapError> for ProcessCreateError {
    fn from(error: CapError) -> Self {
        ProcessCreateError::Capability(error)
    }
}

impl From<OutOfMemory> for ProcessCreateError {
    fn from(_: OutOfMemory) -> Self {
        ProcessCreateError::OutOfMemory
    }
}

/// Error returned by [`Process::add_task`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessTaskError {
    /// The process's task list is full ([`MAX_TASKS_PER_PROCESS`] reached).
    TaskListFull,
}

// ---------------------------------------------------------------------------
// ProgramMemory
// ---------------------------------------------------------------------------

/// The address space of a process and where its program starts.
pub struct ProgramMemory {
    /// Everything the program can access.
    pub space: AddressSpace,
    /// Address of its first instruction.
    pub entry: u64,
}

// ---------------------------------------------------------------------------
// Process
// ---------------------------------------------------------------------------

/// "None" in the atomics below. Neither a pid nor an [`ExitStatus`].
const NONE: u64 = u64::MAX;

/// One address space, one capability space and the tasks that use them
/// (ADR-0003 §1).
///
/// A `Process` holds:
/// - A unique [`ProcessId`].
/// - An atomic [`ProcessState`].
/// - A fixed-capacity list of owned [`TaskId`]s.
/// - Who may collect how it ended, and that status once it has.
/// - Its [`CapabilitySpace`] (Phase 2.3.1, ADR-0005), which has its own lock.
/// - Its [`ProgramMemory`], while it runs a program.
///
/// # Synchronization
///
/// `state`, `parent` and `status` use atomic operations.  The `task_ids` array is
/// protected by `task_count` acting as a watermark: slots `0..task_count` are
/// written once and then only read, so concurrent reads are safe once a slot
/// is visible (ensured by the `Release` store on `task_count`).  Concurrent
/// writes to the task list require an external lock (to be added with the
/// scheduler in Phase 2.2).
pub struct Process {
    /// Unique process identifier.
    pub id: ProcessId,

    /// Current lifecycle state.
    state: AtomicU8,

    /// Flat list of tasks owned by this process.
    ///
    /// Slots `0..task_count` are valid.  Slots `task_count..MAX_TASKS_PER_PROCESS`
    /// are uninitialised and must not be read.
    task_ids: [TaskId; MAX_TASKS_PER_PROCESS],

    /// Number of valid entries in `task_ids`.
    task_count: AtomicUsize,

    /// The process that started this one, or [`NONE`].
    parent: AtomicU64,

    /// How it ended ([`ExitStatus::to_raw`]), or [`NONE`].
    status: AtomicU64,

    /// The capabilities this process holds (ADR-0005).
    capability_space: CapabilitySpace,

    /// Its program. `None` before it is started, after it has ended, and for
    /// the processes that self-tests act as.
    memory: IrqSpinLock<Option<ProgramMemory>>,
}

impl Process {
    /// Construct a new `Process` in the `Active` state with no tasks and an
    /// empty capability space.
    ///
    /// The process is unregistered and holds nothing, not even itself. Use
    /// `registry::create` for a process that can run (ADR-0012 §5).
    ///
    /// # Errors
    ///
    /// [`ProcessCreateError::OutOfMemory`] if the capability table cannot be
    /// allocated.
    pub fn new(id: ProcessId) -> Result<Self, ProcessCreateError> {
        Ok(Self {
            id,
            state: AtomicU8::new(ProcessState::Active as u8),
            task_ids: [TaskId::new(0); MAX_TASKS_PER_PROCESS],
            task_count: AtomicUsize::new(0),
            parent: AtomicU64::new(NONE),
            status: AtomicU64::new(NONE),
            capability_space: CapabilitySpace::new(id)?,
            memory: IrqSpinLock::new(None),
        })
    }

    /// The capabilities this process holds.
    pub fn capabilities(&self) -> &CapabilitySpace {
        &self.capability_space
    }

    /// The program and its memory.
    pub fn memory(&self) -> &IrqSpinLock<Option<ProgramMemory>> {
        &self.memory
    }

    /// The process that may collect how this one ended. `None` for init, and
    /// once the parent has ended.
    pub fn parent(&self) -> Option<ProcessId> {
        let raw = self.parent.load(Ordering::Acquire);
        (raw != NONE).then_some(ProcessId(raw))
    }

    /// Set or clear the parent.
    pub fn set_parent(&self, parent: Option<ProcessId>) {
        let raw = parent.map_or(NONE, ProcessId::as_u64);
        self.parent.store(raw, Ordering::Release);
    }

    // -----------------------------------------------------------------------
    // State accessors
    // -----------------------------------------------------------------------

    /// Load the current [`ProcessState`] with `Acquire` ordering.
    pub fn state(&self) -> ProcessState {
        ProcessState::from_u8(self.state.load(Ordering::Acquire))
    }

    /// Atomically transition from `from` to `to`.
    ///
    /// Returns `Ok(())` on success, or a [`ProcessStateError`] if the
    /// transition is invalid or the CAS fails.
    pub fn try_transition(
        &self,
        from: ProcessState,
        to: ProcessState,
    ) -> Result<(), ProcessStateError> {
        if !from.can_transition_to(to) {
            return Err(ProcessStateError::InvalidTransition { from, to });
        }
        self.state
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|actual| ProcessStateError::UnexpectedState {
                expected: from,
                actual: ProcessState::from_u8(actual),
            })
    }

    // -----------------------------------------------------------------------
    // Task list
    // -----------------------------------------------------------------------

    /// Register a task as owned by this process.
    ///
    /// Returns `Err(ProcessTaskError::TaskListFull)` if the process already
    /// owns [`MAX_TASKS_PER_PROCESS`] tasks.
    ///
    /// # Concurrency
    ///
    /// Safe for single-threaded use.  Concurrent calls require an external
    /// lock (to be added with the scheduler in Phase 2.2).
    pub fn add_task(&mut self, id: TaskId) -> Result<(), ProcessTaskError> {
        let count = self.task_count.load(Ordering::Relaxed);
        if count >= MAX_TASKS_PER_PROCESS {
            return Err(ProcessTaskError::TaskListFull);
        }
        self.task_ids[count] = id;
        // Release so the written slot is visible before count is bumped.
        self.task_count.store(count + 1, Ordering::Release);
        Ok(())
    }

    /// Return the number of tasks currently registered with this process.
    pub fn task_count(&self) -> usize {
        self.task_count.load(Ordering::Acquire)
    }

    /// Return `true` if `id` is in this process's task list.
    pub fn has_task(&self, id: TaskId) -> bool {
        let count = self.task_count.load(Ordering::Acquire);
        self.task_ids[..count].contains(&id)
    }

    /// Return a slice of the registered task IDs.
    pub fn tasks(&self) -> &[TaskId] {
        let count = self.task_count.load(Ordering::Acquire);
        &self.task_ids[..count]
    }

    // -----------------------------------------------------------------------
    // Status
    // -----------------------------------------------------------------------

    /// Everything the process held has been freed: record how it ended.
    ///
    /// # Errors
    ///
    /// [`ProcessStateError`] unless it is `Exiting`. Nothing changes.
    pub fn finish(&self, status: ExitStatus) -> Result<(), ProcessStateError> {
        // First, so that whoever sees a `Zombie` finds its status.
        if self.state() == ProcessState::Exiting {
            self.status.store(status.to_raw(), Ordering::Release);
        }
        self.try_transition(ProcessState::Exiting, ProcessState::Zombie)
    }

    /// How it ended, or `None` if it has not.
    pub fn status(&self) -> Option<ExitStatus> {
        ExitStatus::from_raw(self.status.load(Ordering::Acquire))
    }
}

impl core::fmt::Debug for Process {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Process")
            .field("id", &self.id)
            .field("state", &self.state())
            .field("task_count", &self.task_count())
            .field("status", &self.status())
            .field("capabilities", &self.capability_space)
            .finish()
    }
}
