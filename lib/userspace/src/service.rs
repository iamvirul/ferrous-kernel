//! Services and their clients (ADR-0019).
//!
//! A service, such as a driver, receives at one endpoint and answers what it is
//! asked there, and hears its device's interrupts there too. [`serve`] does that,
//! and takes care of what is the same for all of them. What a service has to do
//! itself is a [`Service`]. Others use a [`Client`].

use core::time::Duration;

use ferrous_ipc::{BufferRef, Message, MAX_MESSAGE_WORDS};
pub use ferrous_service::{
    done, is_ready, read_answer, Bytes, Failure, Inline, Request, Sender, MAX_INLINE, PRIVATE,
    VERSION,
};

use crate::syscall::{self, Accept, Handle};
use crate::{SyscallError, BOOTSTRAP};

/// What a service does. By default, it knows no request.
pub trait Service {
    /// Interrupt `which` has come. It must be acknowledged before the next one can
    /// (see [`syscall::interrupt_acknowledge`]).
    fn interrupt(&mut self, which: u8) {
        let _ = which;
    }

    /// Write `bytes` to the device. Returns how many were taken.
    fn write(&mut self, bytes: &[u8]) -> Result<usize, Failure> {
        let _ = bytes;
        Err(Failure::UnknownRequest)
    }

    /// A request of its own, with a label from [`PRIVATE`] on. Returns the answer:
    /// see [`done`].
    fn private(
        &mut self,
        sender: Sender,
        label: u64,
        words: &[u64; MAX_MESSAGE_WORDS],
    ) -> Result<Message, Failure> {
        let _ = (sender, label, words);
        Err(Failure::UnknownRequest)
    }
}

/// Tell whoever started this program that it takes requests now.
pub fn announce() -> syscall::Result<()> {
    syscall::send(BOOTSTRAP, &ferrous_service::ready())
}

/// Receive at `inbox` and answer, until the supervisor says to end.
///
/// Whoever makes the capabilities to `inbox` decides with their badges who is who:
/// see [`Sender`].
///
/// # Errors
///
/// When it cannot receive there any more, for example because the endpoint was
/// closed.
pub fn serve(inbox: Handle, service: &mut impl Service) -> syscall::Result<()> {
    const ACCEPT: Accept = Accept {
        buffer: true,
        caps: false,
    };
    loop {
        let message = match syscall::receive(inbox, ACCEPT) {
            Ok(message) => message,
            // No room for the buffer that came along. The message is lost, and its
            // sender is let go with the next one.
            Err(
                SyscallError::TooManyCaps | SyscallError::SystemCapsFull | SyscallError::NoMemory,
            ) => continue,
            Err(error) => return Err(error),
        };
        let sender = Sender::from_badge(message.badge);
        if let Sender::Interrupt(which) = sender {
            service.interrupt(which);
            continue;
        }
        let request = Request::from_message(&message);
        let may_end = request == Ok(Request::ShutDown) && sender == Sender::Supervisor;
        let answer = request.and_then(|request| carry_out(service, sender, request));
        // Whatever it was for, and even if it was not for anything.
        if !message.buffer.is_null() {
            let _ = syscall::buffer_release(Handle::from_raw(message.buffer.handle));
        }
        // Fails if nobody waits for it: it was a plain message, or took too long.
        let _ = syscall::reply(&answer.unwrap_or_else(Failure::to_message));
        if may_end {
            return Ok(());
        }
    }
}

fn carry_out(
    service: &mut impl Service,
    sender: Sender,
    request: Request,
) -> Result<Message, Failure> {
    let taken = |count: usize| done(&[count as u64]);
    match request {
        Request::Ping => Ok(done(&[VERSION])),
        Request::ShutDown if sender == Sender::Supervisor => Ok(done(&[])),
        Request::ShutDown => Err(Failure::NotAllowed),
        Request::Write(Bytes::Inline(inline)) => service.write(inline.as_slice()).map(taken),
        Request::Write(Bytes::Buffer(buffer)) => write_buffer(service, buffer).map(taken),
        Request::Private { label, words } => service.private(sender, label, &words),
    }
}

fn write_buffer(service: &mut impl Service, buffer: BufferRef) -> Result<usize, Failure> {
    let handle = Handle::from_raw(buffer.handle);
    let address = syscall::buffer_address(handle).map_err(|_| Failure::Malformed)?;
    let first = address + u64::from(buffer.offset);
    // SAFETY: the kernel has checked that the range is in the buffer. That is this
    // program's until `serve` releases it, and nobody can write to it.
    let bytes = unsafe { core::slice::from_raw_parts(first as *const u8, buffer.len as usize) };
    service.write(bytes)
}

/// Why a [`Client`] did not get what it asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    /// There was no answer. [`SyscallError::TimedOut`] if it took too long.
    NoAnswer(SyscallError),
    /// The service did not do it.
    Failed(Failure),
}

/// The way to a service.
#[derive(Debug, Clone, Copy)]
pub struct Client {
    endpoint: Handle,
    timeout: Option<Duration>,
}

impl Client {
    /// Ask the service at `endpoint`, and wait for each answer at most `timeout`,
    /// or for ever.
    pub const fn new(endpoint: Handle, timeout: Option<Duration>) -> Self {
        Self { endpoint, timeout }
    }

    /// Ask for something. Returns the words of the answer, and 0 for those that it
    /// does not have.
    ///
    /// # Errors
    ///
    /// [`CallError`].
    pub fn ask(&self, request: &Request) -> Result<[u64; MAX_MESSAGE_WORDS], CallError> {
        let message = request.to_message();
        let answer = syscall::call_within(self.endpoint, &message, Accept::NOTHING, self.timeout);
        let answer = answer.map_err(CallError::NoAnswer)?;
        read_answer(&answer).map_err(CallError::Failed)?;
        Ok(answer.words)
    }

    /// Write all `bytes`, in as many requests as that takes.
    ///
    /// # Errors
    ///
    /// [`CallError`]; some of them may have been written. [`Failure::Malformed`] if
    /// the service says that it took none, or more than there were.
    pub fn write_all(&self, mut bytes: &[u8]) -> Result<(), CallError> {
        while !bytes.is_empty() {
            let part = Inline::first_of(bytes);
            let [taken, ..] = self.ask(&Request::Write(Bytes::Inline(part)))?;
            let taken = usize::try_from(taken).unwrap_or(usize::MAX);
            if taken == 0 || taken > part.as_slice().len() {
                return Err(CallError::Failed(Failure::Malformed));
            }
            bytes = &bytes[taken..];
        }
        Ok(())
    }
}
