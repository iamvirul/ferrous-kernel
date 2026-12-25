//! Message buffers: memory that moves from process to process with a
//! message (Phase 2.4.3, ADR-0014).
//!
//! # Life of a buffer
//!
//! [`create`] makes one, zeroed, for the running process. Sending a message
//! that names it takes it away ([`take_for_sending`]): it is unmapped and the
//! kernel holds it. Then either [`give_back`] returns it, because nobody
//! received the message, or the receiver's own call to [`deliver`] maps it
//! there, read-only. It ends with [`release`], or when its owner is
//! unregistered.
//!
//! # Invariants
//!
//! - A frame belongs to exactly one buffer, and a buffer is mapped in at most
//!   one address space: its owner's, at an address fixed by its table slot.
//! - All capabilities to a buffer are in its owner's table, because none
//!   carries `GRANT`. Removing them there removes them all.
//!
//! # Lock order
//!
//! The buffer lock is taken with no other lock held, and released before a
//! capability space or the registry is used.

use ferrous_cap::{ObjectTable, ObjectTableFull};
use ferrous_ipc::{
    buffer_address, buffer_pages, BufferMode, BufferOwner, BufferRef, Custody, BUFFER_PAGE_SIZE,
    MAX_BUFFERS, MAX_BUFFER_PAGES,
};

use super::{IpcError, Message};
use crate::cap::{
    self, mint_into, CapHandle, CapabilitySpace, NodeId, ObjectId, ObjectRef, ObjectType, Rights,
};
use crate::memory::address_space::{
    active_pml4_phys, map_window_page, unmap_window_page, WindowAccess,
};
use crate::memory::frame_allocator::{self, PhysFrame};
use crate::memory::paging::VirtualAddress;
use crate::sync::IrqSpinLock;
use crate::task::{registry, ProcessId};

/// Why a buffer operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferError {
    /// The caller does not own the buffer, or it is on its way to someone.
    NotOwner,
    /// The length or range is not within the buffer, or beyond the maximum.
    BadRange,
    /// A copy needs memory, and the capability that allowed allocating the
    /// original is gone.
    NoAuthority,
    /// No frame, or no page table, could be allocated.
    OutOfMemory,
    /// [`MAX_BUFFERS`] exist already.
    TableFull,
    /// The receiver can no longer take the message.
    ReceiverGone,
}

impl From<ObjectTableFull> for BufferError {
    fn from(_: ObjectTableFull) -> Self {
        BufferError::TableFull
    }
}

struct Buffer {
    /// Frames in address order; only the first `pages` are valid.
    frames: [PhysFrame; MAX_BUFFER_PAGES],
    pages: usize,
    custody: Custody,
    /// The `FrameAllocator` capability it was created with. Copying from it
    /// needs that capability to be live still.
    authority: NodeId,
}

static BUFFERS: IrqSpinLock<ObjectTable<Buffer, MAX_BUFFERS>> =
    IrqSpinLock::new(ObjectTable::new());

/// A buffer taken from its sender, or a copy made for the receiver.
#[must_use = "a buffer in transit must be given back if it is not received"]
pub(super) struct InTransit(ObjectId);

/// Create a zeroed buffer of at least `len` bytes, mapped for the running
/// task and owned by `space`'s process. `authority` is the node of the
/// `FrameAllocator` capability that the caller has checked.
///
/// # Errors
///
/// [`IpcError::Buffer`], or [`IpcError::Capability`] if the capability
/// cannot be stored. Nothing is left behind.
pub fn create(space: &CapabilitySpace, authority: NodeId, len: u64) -> Result<CapHandle, IpcError> {
    let pages = buffer_pages(len).ok_or(BufferError::BadRange)?;
    let id = {
        let mut table = BUFFERS.lock();
        let owner = BufferOwner {
            pid: space.owner().as_u64(),
            root: active_pml4_phys(),
        };
        let id = insert_new(&mut table, pages, Custody::Owned(owner), authority)?;
        if let Err(error) = map(&table, id, owner, WindowAccess::ReadWrite) {
            free(&mut table, id);
            return Err(error.into());
        }
        id
    };
    let object = ObjectRef::MemoryRegion(id);
    mint_into(space, object, Rights::READ.union(Rights::WRITE)).map_err(|error| {
        free(&mut BUFFERS.lock(), id);
        IpcError::Capability(error)
    })
}

/// The address of the buffer `handle` names, in the process that owns it.
///
/// # Errors
///
/// [`IpcError::Capability`] or [`BufferError::NotOwner`].
pub fn address(space: &CapabilitySpace, handle: CapHandle) -> Result<u64, IpcError> {
    let id = owned(space, handle, Rights::READ)?;
    Ok(buffer_address(id.index()))
}

/// Unmap and free the buffer `handle` names, and remove every capability to
/// it.
///
/// # Errors
///
/// As [`address`].
pub fn release(space: &CapabilitySpace, handle: CapHandle) -> Result<(), IpcError> {
    let id = owned(space, handle, Rights::READ)?;
    free(&mut BUFFERS.lock(), id);
    space.remove_object(ObjectRef::MemoryRegion(id));
    Ok(())
}

/// Free every buffer that process `pid` owns. Called when it is
/// unregistered; its capabilities go with its table.
pub(crate) fn release_owned_by(pid: ProcessId) {
    let mut table = BUFFERS.lock();
    loop {
        let owned = table
            .iter()
            .find(|(_, b)| b.custody.owned_by(pid.as_u64()).is_some())
            .map(|(id, _)| id);
        let Some(id) = owned else { break };
        free(&mut table, id);
    }
}

/// Number of buffers that exist, for monitoring.
pub fn buffer_count() -> usize {
    BUFFERS.lock().len()
}

/// Take the buffer `message` names from the running process, or copy it, and
/// make `message` carry it. Until it is delivered, `message.buffer.handle` is
/// the kernel's own name for it. `None` if the message has no buffer.
///
/// # Errors
///
/// The buffer stays with the sender, and `message` is unchanged.
pub(super) fn take_for_sending(message: &mut Message) -> Result<Option<InTransit>, IpcError> {
    if message.buffer.is_null() {
        return Ok(None);
    }
    let process = registry::current().ok_or(BufferError::NotOwner)?;
    let space = process.capabilities();
    let handle = CapHandle::from_raw(message.buffer.handle).map_err(IpcError::Capability)?;
    let id = owned(space, handle, Rights::WRITE)?;

    let range = message.buffer;
    let mut table = BUFFERS.lock();
    let buffer = table.get_mut(id).map_err(|_| BufferError::NotOwner)?;
    if !range.is_within(buffer.pages * BUFFER_PAGE_SIZE) {
        return Err(BufferError::BadRange.into());
    }
    let (sent, offset) = if message.buffer_mode == BufferMode::COPY {
        let authority = buffer.authority;
        drop(table);
        if !cap::is_live(authority) {
            return Err(BufferError::NoAuthority.into());
        }
        (copy_range(id, range, authority)?, 0)
    } else {
        let owner = buffer
            .custody
            .send(space.owner().as_u64())
            .ok_or(BufferError::NotOwner)?;
        unmap(&table, id, owner);
        (id, range.offset)
    };
    message.buffer = BufferRef {
        handle: transit_name(sent),
        offset,
        len: range.len,
    };
    message.buffer_mode = BufferMode::MOVE;
    Ok(Some(InTransit(sent)))
}

/// The message was not received: return a moved buffer to its sender, the
/// running process, and free a copy. Does nothing if the buffer did arrive,
/// which is how a call that was received but never answered ends.
pub(super) fn give_back(InTransit(id): InTransit) {
    let sender_exists = registry::current().is_some();
    let mut table = BUFFERS.lock();
    let Ok(buffer) = table.get_mut(id) else {
        return; // received, and released since
    };
    if !buffer.custody.is_in_transit() {
        return; // received
    }
    match buffer.custody.give_back().filter(|_| sender_exists) {
        Some(owner) => map(&table, id, owner, WindowAccess::ReadWrite)
            .expect("the page tables from its first mapping are kept"),
        None => {
            // Not mapped, so `free` must not look for an owner.
            buffer.custody = Custody::InTransit { from: None };
            free(&mut table, id);
        }
    }
}

/// Hand the buffer that `message` carries to the running process, which is
/// receiving it: map it read-only and put a `READ` capability to it in the
/// message. The sender loses every capability to a moved buffer.
///
/// If `accept` is false the buffer is freed and the message shows none.
///
/// # Errors
///
/// The buffer is freed and the message is lost.
pub(super) fn deliver(message: &mut Message, accept: bool) -> Result<(), IpcError> {
    let Some(id) = named_in_transit(message) else {
        return Ok(());
    };
    forget_sender(id);
    let receiver = registry::current().filter(|_| accept);
    let Some(receiver) = receiver else {
        free(&mut BUFFERS.lock(), id);
        message.buffer = BufferRef::NULL;
        return Ok(());
    };
    let space = receiver.capabilities();
    {
        let mut table = BUFFERS.lock();
        let owner = BufferOwner {
            pid: space.owner().as_u64(),
            root: active_pml4_phys(),
        };
        if let Err(error) = map(&table, id, owner, WindowAccess::ReadOnly) {
            free(&mut table, id);
            return Err(error.into());
        }
        table.get_mut(id).expect("held since it was sent").custody = Custody::Owned(owner);
    }
    let handle = mint_into(space, ObjectRef::MemoryRegion(id), Rights::READ).map_err(|error| {
        free(&mut BUFFERS.lock(), id);
        IpcError::Capability(error)
    })?;
    message.buffer.handle = handle.raw();
    Ok(())
}

/// Free the buffer that `message` carries: its receiver cannot take the
/// message any more.
pub(super) fn discard(message: &Message) {
    if let Some(id) = named_in_transit(message) {
        forget_sender(id);
        free(&mut BUFFERS.lock(), id);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The buffer `handle` names in `space`, if that process owns it and the
/// capability has `needed`.
fn owned(space: &CapabilitySpace, handle: CapHandle, needed: Rights) -> Result<ObjectId, IpcError> {
    let object = space
        .check(handle, ObjectType::MemoryRegion, needed)
        .map_err(IpcError::Capability)?;
    let ObjectRef::MemoryRegion(id) = object else {
        return Err(BufferError::NotOwner.into()); // `check` compared the type
    };
    let table = BUFFERS.lock();
    let buffer = table.get(id).map_err(|_| BufferError::NotOwner)?;
    buffer
        .custody
        .owned_by(space.owner().as_u64())
        .ok_or(BufferError::NotOwner)?;
    Ok(id)
}

/// A moved buffer has been received: remove every capability its sender
/// still has to it.
fn forget_sender(id: ObjectId) {
    let from = match BUFFERS.lock().get(id).map(|b| b.custody) {
        Ok(Custody::InTransit { from }) => from,
        _ => None,
    };
    if let Some(sender) = from.and_then(|o| registry::lookup(ProcessId::new(o.pid))) {
        sender
            .capabilities()
            .remove_object(ObjectRef::MemoryRegion(id));
    }
}

/// A buffer id as it travels in a message slot. Never 0, because
/// generations start at 1, and never seen by user space.
fn transit_name(id: ObjectId) -> u64 {
    u64::from(id.generation()) << 32 | u64::from(id.index())
}

fn named_in_transit(message: &Message) -> Option<ObjectId> {
    let name = message.buffer.handle;
    (name != 0).then(|| ObjectId::new(name as u32, (name >> 32) as u32))
}

/// Allocate `pages` zeroed frames and store a buffer made of them.
fn insert_new(
    table: &mut ObjectTable<Buffer, MAX_BUFFERS>,
    pages: usize,
    custody: Custody,
    authority: NodeId,
) -> Result<ObjectId, BufferError> {
    if table.len() == MAX_BUFFERS {
        return Err(BufferError::TableFull);
    }
    // Placeholders past `pages` are never used.
    let mut frames = [PhysFrame::from_pfn(0); MAX_BUFFER_PAGES];
    for n in 0..pages {
        // SAFETY: the allocator is initialised long before any process, and
        // the table lock keeps interrupts off on the only CPU.
        let Some(frame) = (unsafe { frame_allocator::allocate() }) else {
            for frame in &frames[..n] {
                // SAFETY: as above; allocated by this loop, used by no one.
                unsafe { frame_allocator::deallocate(*frame) };
            }
            return Err(BufferError::OutOfMemory);
        };
        // The allocator does not clear frames, and this one may hold another
        // process's data.
        // SAFETY: a frame just allocated is a whole page that nothing else
        // uses, identity-mapped like all frames.
        unsafe {
            core::ptr::write_bytes(frame.start_address() as *mut u8, 0, BUFFER_PAGE_SIZE);
        }
        frames[n] = frame;
    }
    let buffer = Buffer {
        frames,
        pages,
        custody,
        authority,
    };
    table.insert(buffer).map_err(BufferError::from)
}

/// Copy `range` of buffer `source` to the start of a new one-page buffer that
/// is in transit. The caller has checked that `range` lies within `source`.
///
/// # Errors
///
/// [`BufferError::BadRange`] for a page or more. System calls reject that
/// earlier, but kernel tasks send messages nothing has validated.
fn copy_range(
    source: ObjectId,
    range: BufferRef,
    authority: NodeId,
) -> Result<ObjectId, BufferError> {
    if range.len as usize >= BUFFER_PAGE_SIZE {
        return Err(BufferError::BadRange);
    }
    let mut table = BUFFERS.lock();
    let copy = insert_new(&mut table, 1, Custody::InTransit { from: None }, authority)?;
    let to = table.get(copy).expect("just inserted").frames[0].start_address();
    let from = table.get(source).map_err(|_| BufferError::NotOwner)?.frames;
    let mut done = 0;
    while done < range.len as usize {
        let at = range.offset as usize + done;
        let within = at % BUFFER_PAGE_SIZE;
        let count = (BUFFER_PAGE_SIZE - within).min(range.len as usize - done);
        let page = from[at / BUFFER_PAGE_SIZE].start_address();
        // SAFETY: the caller checked that the range lies within the source,
        // so `page + within .. + count` is inside one of its frames. The
        // total is less than a page, checked above, so the destination stays inside the
        // copy's only frame. The two frames belong to different buffers, and
        // both are identity-mapped.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (page as *const u8).add(within),
                (to as *mut u8).add(done),
                count,
            );
        }
        done += count;
    }
    Ok(copy)
}

/// Map all of buffer `id` for `owner`, or nothing.
fn map(
    table: &ObjectTable<Buffer, MAX_BUFFERS>,
    id: ObjectId,
    owner: BufferOwner,
    access: WindowAccess,
) -> Result<(), BufferError> {
    let buffer = table.get(id).map_err(|_| BufferError::NotOwner)?;
    for n in 0..buffer.pages {
        let frame = buffer.frames[n].start_address();
        // SAFETY: `owner.root` is the running task's page tables, or those
        // the buffer was mapped under before. The address is this buffer's
        // own part of the window, and the frame is this buffer's.
        let mapped = unsafe { map_window_page(owner.root, page_address(id, n), frame, access) };
        if mapped.is_err() {
            unmap_pages(id, n, owner);
            return Err(BufferError::OutOfMemory);
        }
    }
    Ok(())
}

fn unmap(table: &ObjectTable<Buffer, MAX_BUFFERS>, id: ObjectId, owner: BufferOwner) {
    let pages = table.get(id).map_or(0, |b| b.pages);
    unmap_pages(id, pages, owner);
}

fn unmap_pages(id: ObjectId, pages: usize, owner: BufferOwner) {
    for n in 0..pages {
        // SAFETY: as in `map`. The address space outlives its buffers: they
        // are freed when the process is unregistered.
        unsafe { unmap_window_page(owner.root, page_address(id, n)) };
    }
}

/// Unmap buffer `id` if it is mapped, free its frames and remove it.
fn free(table: &mut ObjectTable<Buffer, MAX_BUFFERS>, id: ObjectId) {
    if let Ok(Custody::Owned(owner)) = table.get(id).map(|b| b.custody) {
        unmap(table, id, owner);
    }
    let Ok(buffer) = table.remove(id) else { return };
    for frame in &buffer.frames[..buffer.pages] {
        // SAFETY: allocated by `insert_new` for this buffer only, which is
        // unmapped and gone from the table. The lock keeps interrupts off.
        unsafe { frame_allocator::deallocate(*frame) };
    }
}

fn page_address(id: ObjectId, page: usize) -> VirtualAddress {
    let address = buffer_address(id.index()) + (page * BUFFER_PAGE_SIZE) as u64;
    VirtualAddress::try_new(address).expect("the window is in the user half")
}
