//! `ferrous-ipc`: IPC data structures for Ferrous (ADR-0006, ADR-0013,
//! ADR-0014, ADR-0015, ADR-0018).
//!
//! Pure, `no_std`, `unsafe`-free, and host-testable. The kernel holds the
//! endpoints in an object table behind a lock, and turns the decisions made
//! here into copies, blocks and wake-ups.
//!
//! # Items
//!
//! | Item | Purpose |
//! |------|---------|
//! | [`Endpoint`] | FIFO of tasks blocked sending or receiving |
//! | [`Exchange`] | Messages in transit, and the replies tasks owe (ADR-0013) |
//! | [`Message`] / [`BufferRef`] | The fixed 128-byte message, an ABI type |
//! | [`Custody`] / [`BufferMode`] | Who has a message buffer, and how it is sent (ADR-0014) |
//! | [`InterruptLines`] | Who is told of a device's interrupt, and what is outstanding (ADR-0018) |
//! | [`Channel`] | Two endpoints, one per direction, that close together |
//!
//! # Rendezvous
//!
//! A sender blocks until a receiver takes its message, so an endpoint
//! queues *tasks*, never messages (ADR-0006 §1).

#![no_std]
#![warn(missing_docs)]

// `#[test]` needs the std harness on the host; the crate itself stays no_std.
#[cfg(test)]
extern crate std;

mod buffer;
mod channel;
mod endpoint;
mod exchange;
mod interrupts;
mod message;

pub use buffer::{
    buffer_address, buffer_pages, is_buffer_window, BufferMode, BufferOwner, Custody,
    BUFFER_PAGE_SIZE, BUFFER_WINDOW, MAX_BUFFERS, MAX_BUFFER_PAGES, MAX_BUFFER_SIZE,
};
pub use channel::{Channel, ChannelSide};
pub use endpoint::{Action, Endpoint, EndpointError, EndpointState, WaitQueue};
pub use exchange::{Ended, Exchange, Outcome, Received, Sent};
pub use interrupts::{InterruptLines, LineInUse};
pub use message::{
    BufferRef, Message, MessageError, MAX_MESSAGE_CAPS, MAX_MESSAGE_WORDS, MESSAGE_SIZE,
};
