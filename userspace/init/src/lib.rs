//! How programs talk to init, which is at the other end of their
//! [`BOOTSTRAP`] endpoint.
//!
//! Every program starts with a send-only endpoint to init and nothing else. It
//! asks for what it needs with [`request_log`] and the like. Init knows who is
//! asking from the badge of the endpoint. Like every service, init answers in the
//! format of [`ferrous_userspace::service`] (ADR-0019).

#![no_std]

use ferrous_userspace::service::{read_answer, Request};
use ferrous_userspace::syscall::{self, Accept, Result};
use ferrous_userspace::{Handle, Message, SyscallError, BOOTSTRAP, MAX_MESSAGE_WORDS};

/// Labels of requests that only init knows.
pub mod request {
    use ferrous_userspace::service::PRIVATE;

    /// A call. The answer carries a capability to write to the kernel log.
    pub const LOG: u64 = PRIVATE;
    /// A call. The answer's word 0 is the sum of the first two words.
    pub const ADD: u64 = PRIVATE + 1;
    /// A plain message: this program is about to end.
    pub const LEAVING: u64 = PRIVATE + 2;
}

/// Ask for a log capability.
///
/// # Errors
///
/// Any error of the call, or [`SyscallError::Access`] if init refuses.
pub fn request_log() -> Result<Handle> {
    let answer = call(request::LOG, [0; 2], Accept::CAPS)?;
    match answer.cap_count {
        1 => Ok(Handle::from_raw(answer.caps[0])),
        _ => Err(SyscallError::Access),
    }
}

/// Let init add two numbers.
///
/// # Errors
///
/// As [`request_log`].
pub fn add(a: u64, b: u64) -> Result<u64> {
    call(request::ADD, [a, b], Accept::NOTHING).map(|answer| answer.words[0])
}

/// Tell init that this program is about to end.
///
/// # Errors
///
/// Any error of the send.
pub fn leaving() -> Result<()> {
    let message = Message {
        label: request::LEAVING,
        ..Message::default()
    };
    syscall::send(BOOTSTRAP, &message)
}

/// Make any request. Only for trying out what init does not know.
///
/// # Errors
///
/// As [`request_log`].
pub fn call(label: u64, first: [u64; 2], accept: Accept) -> Result<Message> {
    let mut words = [0; MAX_MESSAGE_WORDS];
    words[..2].copy_from_slice(&first);
    let request = Request::Private { label, words }.to_message();
    let answer = syscall::call_endpoint(BOOTSTRAP, &request, accept)?;
    match read_answer(&answer) {
        Ok(_) => Ok(answer),
        Err(_) => Err(SyscallError::Access),
    }
}
