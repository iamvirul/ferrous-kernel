//! Safe functions for the system calls (ADR-0007 and its successors).
//!
//! They are safe because the kernel checks every argument, and writes only to
//! memory that is passed to it as `&mut`. Errors are the kernel's
//! [`SyscallError`].

use core::time::Duration;

use ferrous_cap::{DeviceKind, Rights};
use ferrous_ipc::{Message, MESSAGE_SIZE};
use ferrous_syscall::{
    decode_result, unpack_cap_info, ExitStatus, SyscallError, SyscallNumber, IPC_ACCEPT_BUFFER,
    IPC_ACCEPT_CAPS, IPC_TIMEOUT,
};

/// The result of a system call.
pub type Result<T> = core::result::Result<T, SyscallError>;

/// Names a capability of this process. Just a number: whether it means
/// anything is for the kernel to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct Handle(u64);

impl Handle {
    /// The handle with this raw value, for example from a message.
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The raw value, for example for a message.
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// What to take from a message besides its words. The rest is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Accept {
    /// A buffer (ADR-0014).
    pub buffer: bool,
    /// Capabilities (ADR-0015).
    pub caps: bool,
}

impl Accept {
    /// Only the words.
    pub const NOTHING: Accept = Accept {
        buffer: false,
        caps: false,
    };
    /// Capabilities, but no buffer.
    pub const CAPS: Accept = Accept {
        buffer: false,
        caps: true,
    };

    const fn flags(self) -> u64 {
        let buffer = if self.buffer { IPC_ACCEPT_BUFFER } else { 0 };
        let caps = if self.caps { IPC_ACCEPT_CAPS } else { 0 };
        buffer | caps
    }
}

// ---------------------------------------------------------------------------
// The process itself
// ---------------------------------------------------------------------------

/// End this process.
pub fn exit(code: i32) -> ! {
    loop {
        // Does not return. If it ever did, asking again is all there is.
        let _ = call(SyscallNumber::Exit, [code as u32 as u64, 0, 0, 0, 0]);
    }
}

/// Let another task run.
pub fn yield_now() {
    let _ = call(SyscallNumber::Yield, [0; 5]);
}

/// Write `text` to the kernel log as one line.
pub fn log(log: Handle, text: &str) -> Result<()> {
    let bytes = text.as_bytes();
    let args = [log.0, bytes.as_ptr() as u64, bytes.len() as u64, 0, 0];
    call(SyscallNumber::Log, args).map(drop)
}

// ---------------------------------------------------------------------------
// Capabilities
// ---------------------------------------------------------------------------

/// The object type and rights of a capability.
pub fn cap_info(handle: Handle) -> Result<(u8, u32)> {
    call(SyscallNumber::CapInfo, [handle.0, 0, 0, 0, 0]).map(unpack_cap_info)
}

/// A copy of `handle` with at most its rights.
pub fn cap_derive(handle: Handle, rights: Rights) -> Result<Handle> {
    let args = [handle.0, rights.bits().into(), 0, 0, 0];
    call(SyscallNumber::CapDerive, args).map(Handle)
}

/// A copy of an endpoint capability that marks what is sent with it.
pub fn cap_derive_endpoint(endpoint: Handle, rights: Rights, badge: u64) -> Result<Handle> {
    let args = [endpoint.0, rights.bits().into(), badge, 0, 0];
    call(SyscallNumber::CapDeriveEndpoint, args).map(Handle)
}

/// A copy of a capability to I/O ports or device memory for only `count` of its
/// ports or pages, leaving out the first `skip`.
pub fn cap_derive_part(handle: Handle, rights: Rights, skip: u64, count: u64) -> Result<Handle> {
    let args = [handle.0, rights.bits().into(), skip, count, 0];
    call(SyscallNumber::CapDerivePart, args).map(Handle)
}

/// Start using I/O ports or device memory. Returns the first port, or the
/// address of the first byte. Needs `READ` and `WRITE` for ports, and `READ`
/// for device memory, which can be written to only with `WRITE`.
///
/// It ends when this capability is removed, or it or one it was copied from is
/// revoked. After that, touching the hardware ends the program, unless another
/// capability that it has attached covers the same port.
pub fn io_attach(handle: Handle) -> Result<u64> {
    call(SyscallNumber::IoAttach, [handle.0, 0, 0, 0, 0])
}

/// A capability to the registers or the interrupt of a device. Needs the authority to open
/// devices, which init starts with. [`SyscallError::NoDevice`] if the machine has
/// none of this kind.
pub fn device_open(devices: Handle, kind: DeviceKind) -> Result<Handle> {
    call(SyscallNumber::DeviceOpen, [devices.0, kind as u64, 0, 0, 0]).map(Handle)
}

/// Have the kernel send a message to `endpoint` whenever the device interrupts. The
/// message is empty, but has the badge of `endpoint`: a copy that
/// [`cap_derive_endpoint`] made, with `WRITE` and a badge that no client has.
///
/// After each message, get the device to stop asking, and then
/// [`interrupt_acknowledge`]. Only then the next one can come.
///
/// It ends when one of the two capabilities is removed or revoked, or the endpoint
/// closed. [`SyscallError::Busy`] if the interrupt is bound already.
pub fn interrupt_bind(interrupt: Handle, endpoint: Handle) -> Result<()> {
    let args = [interrupt.0, endpoint.0, 0, 0, 0];
    call(SyscallNumber::InterruptBind, args).map(drop)
}

/// Let the next interrupt come. `interrupt` must be the handle that was bound.
/// [`SyscallError::NoProcess`] if no message about it was received since the last
/// time.
pub fn interrupt_acknowledge(interrupt: Handle) -> Result<()> {
    let args = [interrupt.0, 0, 0, 0, 0];
    call(SyscallNumber::InterruptAcknowledge, args).map(drop)
}

/// Take a capability, and every copy made of it, away from everyone. Returns
/// how many there were.
pub fn cap_revoke(handle: Handle) -> Result<u64> {
    call(SyscallNumber::CapRevoke, [handle.0, 0, 0, 0, 0])
}

/// Give up a capability. Copies of it stay.
pub fn cap_remove(handle: Handle) -> Result<()> {
    call(SyscallNumber::CapRemove, [handle.0, 0, 0, 0, 0]).map(drop)
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// A new endpoint. Needs an endpoint factory.
pub fn endpoint_create(factory: Handle) -> Result<Handle> {
    call(SyscallNumber::EndpointCreate, [factory.0, 0, 0, 0, 0]).map(Handle)
}

/// Close an endpoint for everyone.
pub fn endpoint_close(endpoint: Handle) -> Result<()> {
    call(SyscallNumber::EndpointClose, [endpoint.0, 0, 0, 0, 0]).map(drop)
}

// The functions that take a `timeout` give up after it with
// [`SyscallError::TimedOut`]. Zero means not to wait at all, and `None` for ever.

/// Send `message`. Returns once it has been received.
pub fn send(endpoint: Handle, message: &Message) -> Result<()> {
    send_within(endpoint, message, None)
}

/// [`send`], but only if somebody receives it in time. Otherwise it was not sent.
pub fn send_within(endpoint: Handle, message: &Message, timeout: Option<Duration>) -> Result<()> {
    let (flag, millis) = timeout_args(timeout);
    let args = [endpoint.0, address(message), flag, millis, 0];
    call(SyscallNumber::IpcSend, args).map(drop)
}

/// Wait for a message.
pub fn receive(endpoint: Handle, accept: Accept) -> Result<Message> {
    receive_within(endpoint, accept, None)
}

/// [`receive`], if a message comes in time.
pub fn receive_within(
    endpoint: Handle,
    accept: Accept,
    timeout: Option<Duration>,
) -> Result<Message> {
    let (flag, millis) = timeout_args(timeout);
    let mut message = Message::default();
    let args = [
        endpoint.0,
        address_mut(&mut message),
        accept.flags() | flag,
        millis,
        0,
    ];
    call(SyscallNumber::IpcReceive, args)?;
    Ok(message)
}

/// Send `message` and wait for the answer.
pub fn call_endpoint(endpoint: Handle, message: &Message, accept: Accept) -> Result<Message> {
    call_within(endpoint, message, accept, None)
}

/// [`call_endpoint`], if the answer comes in time. If it does not, the other side
/// may or may not have received `message`.
pub fn call_within(
    endpoint: Handle,
    message: &Message,
    accept: Accept,
    timeout: Option<Duration>,
) -> Result<Message> {
    let (flag, millis) = timeout_args(timeout);
    let mut answer = Message::default();
    let args = [
        endpoint.0,
        address(message),
        address_mut(&mut answer),
        accept.flags() | flag,
        millis,
    ];
    call(SyscallNumber::IpcCall, args)?;
    Ok(answer)
}

/// Answer the call that was received last.
pub fn reply(message: &Message) -> Result<()> {
    call(SyscallNumber::IpcReply, [address(message), 0, 0, 0, 0]).map(drop)
}

// ---------------------------------------------------------------------------
// Message buffers
// ---------------------------------------------------------------------------

/// A zeroed message buffer of at least `len` bytes. Needs the authority to
/// allocate memory.
pub fn buffer_create(frames: Handle, len: usize) -> Result<Handle> {
    call(SyscallNumber::BufferCreate, [frames.0, len as u64, 0, 0, 0]).map(Handle)
}

/// Where a buffer is mapped. The memory is gone once the buffer has been sent
/// or released, which is why using the address is `unsafe`.
pub fn buffer_address(buffer: Handle) -> Result<u64> {
    call(SyscallNumber::BufferAddress, [buffer.0, 0, 0, 0, 0])
}

/// Free a buffer.
pub fn buffer_release(buffer: Handle) -> Result<()> {
    call(SyscallNumber::BufferRelease, [buffer.0, 0, 0, 0, 0]).map(drop)
}

// ---------------------------------------------------------------------------
// Other processes
// ---------------------------------------------------------------------------

/// Start the program in the ELF file `image`. It gets a copy of `gift` with
/// the given rights as its [`BOOTSTRAP`](crate::BOOTSTRAP). Needs the
/// authority to allocate memory.
pub fn process_spawn(
    frames: Handle,
    image: &[u8],
    gift: Option<(Handle, Rights)>,
) -> Result<Handle> {
    let (gift, rights) = gift.map_or((0, 0), |(handle, rights)| (handle.0, rights.bits()));
    let args = [
        frames.0,
        image.as_ptr() as u64,
        image.len() as u64,
        gift,
        rights.into(),
    ];
    call(SyscallNumber::ProcessSpawn, args).map(Handle)
}

/// Wait until a process has ended, and collect how.
pub fn process_wait(process: Handle) -> Result<ExitStatus> {
    let raw = call(SyscallNumber::ProcessWait, [process.0, 0, 0, 0, 0])?;
    ExitStatus::from_raw(raw).ok_or(SyscallError::NoSys)
}

// ---------------------------------------------------------------------------
// The instruction
// ---------------------------------------------------------------------------

const _: () = assert!(core::mem::size_of::<Message>() == MESSAGE_SIZE);

/// The flag and the last argument of a call that may take this long.
fn timeout_args(timeout: Option<Duration>) -> (u64, u64) {
    let Some(timeout) = timeout else {
        return (0, 0);
    };
    let millis = timeout.as_micros().div_ceil(1000);
    (IPC_TIMEOUT, u64::try_from(millis).unwrap_or(u64::MAX))
}

fn address(message: &Message) -> u64 {
    core::ptr::from_ref(message) as u64
}

fn address_mut(message: &mut Message) -> u64 {
    core::ptr::from_mut(message) as u64
}

fn call(number: SyscallNumber, args: [u64; 5]) -> Result<u64> {
    let result: u64;
    // SAFETY: the kernel preserves every register except RAX, RCX and R11
    // (ADR-0007), and does not touch the user stack. It reads and writes
    // only memory that the arguments name. The functions above pass pointers
    // to live references, `&mut` where the kernel writes.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number.as_u64() => result,
            in("rdi") args[0],
            in("rsi") args[1],
            in("rdx") args[2],
            in("r10") args[3],
            in("r8") args[4],
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    decode_result(result)
}
