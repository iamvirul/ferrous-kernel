//! Message buffers: sizes, addresses, transfer modes and custody
//! (ADR-0014).

use crate::{BufferRef, MessageError};

/// Page size buffers are made of.
pub const BUFFER_PAGE_SIZE: usize = 4096;
/// Largest buffer. The kernel refuses to create a bigger one.
pub const MAX_BUFFER_SIZE: usize = 64 * 1024;
/// Pages in the largest buffer.
pub const MAX_BUFFER_PAGES: usize = MAX_BUFFER_SIZE / BUFFER_PAGE_SIZE;
/// Most buffers that can exist at once, system-wide.
pub const MAX_BUFFERS: usize = 64;

/// Where the buffer window starts, in every process.
pub const BUFFER_WINDOW: u64 = 0x0000_6000_0000_0000;
/// Distance between two buffers. Only the first half is ever mapped, so the
/// other half guards both neighbours.
const BUFFER_STRIDE: u64 = 2 * MAX_BUFFER_SIZE as u64;
/// Kept free below the window, to guard the first buffer.
const GUARD_BELOW: u64 = MAX_BUFFER_SIZE as u64;

const _: () = assert!(MAX_BUFFER_SIZE.is_multiple_of(BUFFER_PAGE_SIZE));

/// The address of the buffer in table slot `slot`: the same in every
/// process, and for as long as the buffer exists.
pub const fn buffer_address(slot: u32) -> u64 {
    BUFFER_WINDOW + slot as u64 * BUFFER_STRIDE
}

/// `true` if `[start, end)` touches the buffer window or the guard below it.
/// Nothing but buffers may be mapped there.
pub const fn is_buffer_window(start: u64, end: u64) -> bool {
    start < buffer_address(MAX_BUFFERS as u32) && end > BUFFER_WINDOW - GUARD_BELOW
}

/// Pages needed for a buffer of `len` bytes. `None` if `len` is 0 or more
/// than [`MAX_BUFFER_SIZE`].
pub const fn buffer_pages(len: u64) -> Option<usize> {
    if len == 0 || len > MAX_BUFFER_SIZE as u64 {
        None
    } else {
        Some((len as usize).div_ceil(BUFFER_PAGE_SIZE))
    }
}

/// What happens to the sender's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferMode {
    /// The receiver gets the buffer itself, and the sender loses it.
    Move,
    /// The receiver gets a new buffer with a copy of the range, which must
    /// be less than a page. The sender keeps its own.
    Copy,
}

impl BufferMode {
    /// Raw value of [`BufferMode::Move`] in a message.
    pub const MOVE: u8 = 0;
    /// Raw value of [`BufferMode::Copy`] in a message.
    pub const COPY: u8 = 1;

    pub(crate) const fn from_raw(raw: u8) -> Result<Self, MessageError> {
        match raw {
            Self::MOVE => Ok(BufferMode::Move),
            Self::COPY => Ok(BufferMode::Copy),
            _ => Err(MessageError::BadBufferMode),
        }
    }
}

impl BufferRef {
    /// `true` if the range is not empty and lies within a buffer of `size`
    /// bytes.
    pub const fn is_within(&self, size: usize) -> bool {
        // Two `u32`s cannot overflow a `u64`.
        self.len > 0 && self.offset as u64 + self.len as u64 <= size as u64
    }
}

/// A process that a buffer belongs to, and the page-table root it is mapped
/// under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferOwner {
    /// The owning process.
    pub pid: u64,
    /// Page-table root of the only address space that maps the buffer.
    pub root: u64,
}

/// Who has a buffer. It is mapped exactly while it is `Owned`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Custody {
    /// One process has it.
    Owned(BufferOwner),
    /// The kernel holds it until its message is received. `from` is the
    /// process that loses it by then, or `None` for a copy.
    InTransit {
        /// Who to give it back to if the message is never received.
        from: Option<BufferOwner>,
    },
}

impl Custody {
    /// The owner, if `pid` is that process.
    pub fn owned_by(&self, pid: u64) -> Option<BufferOwner> {
        match *self {
            Custody::Owned(owner) if owner.pid == pid => Some(owner),
            _ => None,
        }
    }

    /// Take the buffer from `pid` to send it. Returns the owner it must be
    /// unmapped from, or `None`, changing nothing, if it is not `pid`'s.
    pub fn send(&mut self, pid: u64) -> Option<BufferOwner> {
        let owner = self.owned_by(pid)?;
        *self = Custody::InTransit { from: Some(owner) };
        Some(owner)
    }

    /// The message was never received: give the buffer back. Returns the
    /// owner it must be mapped for again, or `None` if there is none (a
    /// copy) or the buffer is not in transit (it *was* received).
    pub fn give_back(&mut self) -> Option<BufferOwner> {
        let Custody::InTransit { from: Some(owner) } = *self else {
            return None;
        };
        *self = Custody::Owned(owner);
        Some(owner)
    }

    /// `true` while the kernel holds the buffer.
    pub const fn is_in_transit(&self) -> bool {
        matches!(self, Custody::InTransit { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: BufferOwner = BufferOwner {
        pid: 7,
        root: 0x1000,
    };

    #[test]
    fn buffers_never_touch_and_are_guarded_on_both_sides() {
        assert_eq!(buffer_address(0), 0x6000_0000_0000);
        for slot in 0..MAX_BUFFERS as u32 {
            let end = buffer_address(slot) + MAX_BUFFER_SIZE as u64;
            assert_eq!(buffer_address(slot + 1) - end, MAX_BUFFER_SIZE as u64);
            assert_eq!(buffer_address(slot) % BUFFER_PAGE_SIZE as u64, 0);
        }
    }

    #[test]
    fn the_window_covers_every_buffer_and_its_guards() {
        let page = BUFFER_PAGE_SIZE as u64;
        let first = BUFFER_WINDOW - MAX_BUFFER_SIZE as u64;
        let last = buffer_address(MAX_BUFFERS as u32);
        assert!(is_buffer_window(first, first + page), "guard below");
        assert!(is_buffer_window(last - page, last), "guard above");
        assert!(is_buffer_window(0, u64::MAX), "a region around it all");
        assert!(!is_buffer_window(first - page, first), "just below");
        assert!(!is_buffer_window(last, last + page), "just above");
    }

    #[test]
    fn sizes_round_up_to_pages_within_the_limit() {
        for (len, pages) in [
            (0, None),
            (1, Some(1)),
            (4096, Some(1)),
            (4097, Some(2)),
            (65536, Some(16)),
            (65537, None),
            (u64::MAX, None),
        ] {
            assert_eq!(buffer_pages(len), pages, "{len}");
        }
    }

    #[test]
    fn a_range_must_be_non_empty_and_inside() {
        let within = |offset, len| {
            let range = BufferRef {
                handle: 1,
                offset,
                len,
            };
            range.is_within(4096)
        };
        assert!(within(0, 1) && within(0, 4096) && within(4095, 1));
        assert!(!within(0, 0) && !within(4096, 0), "empty");
        assert!(!within(0, 4097) && !within(4095, 2) && !within(4096, 1));
        assert!(!within(u32::MAX, u32::MAX), "no overflow");
    }

    #[test]
    fn only_the_owner_can_send() {
        let mut c = Custody::Owned(A);
        assert_eq!(c.send(8), None);
        assert_eq!(c, Custody::Owned(A), "unchanged");
        assert_eq!(c.send(7), Some(A));
        assert!(c.is_in_transit());
        assert_eq!(c.owned_by(7), None, "not even the sender's any more");
        assert_eq!(c.send(7), None, "cannot be sent twice");
    }

    #[test]
    fn an_unreceived_buffer_returns_to_its_sender() {
        let mut c = Custody::Owned(A);
        c.send(7);
        assert_eq!(c.give_back(), Some(A));
        assert_eq!(c.owned_by(7), Some(A));
    }

    #[test]
    fn a_received_buffer_or_a_copy_is_not_given_back() {
        let mut received = Custody::Owned(BufferOwner {
            pid: 8,
            root: 0x2000,
        });
        assert_eq!(received.give_back(), None);
        assert!(received.owned_by(8).is_some(), "still the receiver's");
        let mut copy = Custody::InTransit { from: None };
        assert_eq!(copy.give_back(), None);
        assert!(copy.is_in_transit());
    }
}
