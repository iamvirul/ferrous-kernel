//! `ferrous-ipc`: IPC data structures for Ferrous (ADR-0006, ADR-0013).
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

mod channel;
mod endpoint;
mod exchange;
mod message;

pub use channel::{Channel, ChannelSide};
pub use endpoint::{Action, Endpoint, EndpointError, EndpointState, WaitQueue};
pub use exchange::{Exchange, NoCaller, Outcome, Received, Sent};
pub use message::{
    BufferRef, Message, MessageError, MAX_MESSAGE_CAPS, MAX_MESSAGE_WORDS, MESSAGE_SIZE,
};
