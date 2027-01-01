//! [`Envelope`]: a message in the kernel, with what it carries (ADR-0014,
//! ADR-0015 §3).

use ferrous_ipc::MAX_MESSAGE_CAPS;

use super::{buffer, BufferError, IpcError, Message};
use crate::cap::{CapError, CapHandle, CapabilitySpace, CarriedCap, Rights};
use crate::task::registry;

/// What a receiver takes from a message besides its words. Anything else that
/// arrives is dropped, and the message shows none of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Accept {
    /// A buffer (ADR-0014 §4).
    pub buffer: bool,
    /// Capabilities (ADR-0015 §4).
    pub caps: bool,
}

impl Accept {
    /// Only the words.
    pub const NOTHING: Accept = Accept {
        buffer: false,
        caps: false,
    };
    /// Whatever a message can carry.
    pub const EVERYTHING: Accept = Accept {
        buffer: true,
        caps: true,
    };
}

/// A message on its way. It holds its capabilities and its buffer, so it is
/// not `Copy`: it is either opened by its receiver or given back.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "dropping this loses what the message carries"]
pub(super) struct Envelope {
    /// `caps` is zero in transit, and `buffer` holds the kernel's own name.
    message: Message,
    caps: [Option<CarriedCap>; MAX_MESSAGE_CAPS],
}

impl Envelope {
    /// Take what `message` carries from the running process, and stamp it
    /// with `badge`.
    ///
    /// # Errors
    ///
    /// [`IpcError::Capability`] or [`IpcError::Buffer`]; the process keeps
    /// everything.
    pub(super) fn seal(message: &Message, badge: u64) -> Result<Self, IpcError> {
        let mut envelope = Self {
            message: Message {
                badge,
                caps: [0; MAX_MESSAGE_CAPS],
                ..*message
            },
            caps: [const { None }; MAX_MESSAGE_CAPS],
        };
        let sealed = envelope
            .take_caps(message)
            .and_then(|()| buffer::take_for_sending(&mut envelope.message));
        if let Err(error) = sealed {
            release_all(envelope.caps);
            return Err(error);
        }
        Ok(envelope)
    }

    /// The kernel's own message for `badge`. It carries nothing.
    pub(super) fn from_kernel(badge: u64) -> Self {
        Self {
            message: Message {
                badge,
                ..Message::default()
            },
            caps: [const { None }; MAX_MESSAGE_CAPS],
        }
    }

    /// Copy the capabilities that `message` names. Those taken before one
    /// fails stay in `self`.
    fn take_caps(&mut self, message: &Message) -> Result<(), IpcError> {
        let count = usize::from(message.cap_count);
        if count == 0 {
            return Ok(());
        }
        // A kernel task without a process has none to send.
        let process = registry::current().ok_or(CapError::EmptySlot)?;
        let named = message.caps.iter().zip(message.cap_rights).take(count);
        for (slot, (handle, rights)) in self.caps.iter_mut().zip(named) {
            let handle = CapHandle::from_raw(*handle)?;
            let rights = Rights::from_bits(rights.into())?;
            *slot = Some(process.capabilities().lend(handle, rights)?);
        }
        Ok(())
    }

    /// The running task has received this: put what `accept` allows into its
    /// process, all or nothing, and return the message with the handles.
    ///
    /// `ready` is asked before anything is stored. Otherwise the process
    /// could hold something whose handle it is never told.
    ///
    /// # Errors
    ///
    /// The message is lost, with what it carried.
    pub(super) fn open(
        self,
        accept: Accept,
        ready: impl FnOnce() -> bool,
    ) -> Result<Message, IpcError> {
        let Self { mut message, caps } = self;
        if !ready() {
            release_all(caps);
            buffer::discard(&message);
            return Err(BufferError::ReceiverGone.into());
        }
        // A kernel task without a process has nowhere to put them.
        let receiver = registry::current().filter(|_| accept.caps);
        let space = receiver.as_ref().map(|process| process.capabilities());
        let stored = match space {
            Some(space) => store_all(space, caps).map(|handles| message.caps = handles),
            None => {
                release_all(caps);
                message.cap_count = 0;
                message.cap_rights = [0; MAX_MESSAGE_CAPS];
                Ok(())
            }
        };
        if let Err(error) = stored {
            buffer::discard(&message);
            return Err(error.into());
        }
        if let Err(error) = buffer::deliver(&mut message, accept.buffer) {
            if let Some(space) = space {
                remove_all(space, &message.caps);
            }
            return Err(error);
        }
        Ok(message)
    }

    /// Nobody received this: return everything to the running process, which
    /// sent it. Its own capabilities never left, so the copies just go.
    pub(super) fn give_back(self) {
        release_all(self.caps);
        buffer::give_back(&self.message);
    }
}

/// Store `caps` in `space` and return their handles, 0 where there is none.
/// Stores all of them or none.
///
/// One that was revoked on the way needs no room: in a full table, storing
/// the next may clear it again. Its handle is `EBADF` either way, and the
/// slot's new generation keeps it from naming the next one (ADR-0015 §4).
fn store_all(
    space: &CapabilitySpace,
    caps: [Option<CarriedCap>; MAX_MESSAGE_CAPS],
) -> Result<[u64; MAX_MESSAGE_CAPS], CapError> {
    let mut handles = [0; MAX_MESSAGE_CAPS];
    let mut failed = None;
    for (handle, cap) in handles.iter_mut().zip(caps) {
        let Some(cap) = cap else { continue };
        if failed.is_some() {
            cap.release();
            continue;
        }
        match space.store(cap) {
            Ok(stored) => *handle = stored.raw(),
            Err(error) => failed = Some(error),
        }
    }
    match failed {
        None => Ok(handles),
        Some(error) => {
            remove_all(space, &handles);
            Err(error)
        }
    }
}

/// Remove what [`store_all`] stored.
fn remove_all(space: &CapabilitySpace, handles: &[u64; MAX_MESSAGE_CAPS]) {
    for raw in handles.iter().filter(|raw| **raw != 0) {
        // It may have been revoked and swept since; then it is gone already.
        let _ = CapHandle::from_raw(*raw).and_then(|handle| space.remove(handle));
    }
}

fn release_all(caps: [Option<CarriedCap>; MAX_MESSAGE_CAPS]) {
    caps.into_iter().flatten().for_each(CarriedCap::release);
}
