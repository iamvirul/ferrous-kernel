//! [`Message`]: the fixed-size IPC message (ADR-0006 §3).

use core::mem::{offset_of, size_of};

use ferrous_cap::Rights;

use crate::{BufferMode, BUFFER_PAGE_SIZE};

/// Bytes a [`Message`] takes in user memory.
pub const MESSAGE_SIZE: usize = 128;
/// Inline data words in a [`Message`] (48 bytes).
pub const MAX_MESSAGE_WORDS: usize = 6;
/// Capability slots in a [`Message`].
pub const MAX_MESSAGE_CAPS: usize = 4;

/// Names part of a memory buffer sent along with a message. Null (all zero)
/// means none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct BufferRef {
    /// Capability handle of the buffer; 0 for none.
    pub handle: u64,
    /// First byte.
    pub offset: u32,
    /// Number of bytes.
    pub len: u32,
}

impl BufferRef {
    /// No buffer.
    pub const NULL: BufferRef = BufferRef {
        handle: 0,
        offset: 0,
        len: 0,
    };

    /// `true` if there is no buffer.
    pub const fn is_null(&self) -> bool {
        self.handle == 0
    }
}

/// A message, exactly as it is laid out in user memory.
///
/// Only integers, so every bit pattern is a valid value. One that comes from
/// user space must still pass [`validate`](Self::validate) before use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct Message {
    /// Chosen by the protocol, for example a request number.
    pub label: u64,
    /// The badge of the endpoint capability it was sent with, so that the
    /// receiver can tell its clients apart. Set by the kernel (ADR-0015 §1);
    /// senders pass 0. 0 means not identified.
    pub badge: u64,
    /// Must be 0. Held for the Phase 3 trace id.
    pub reserved: u64,
    /// How many of `words` are used.
    pub word_count: u8,
    /// How many of `caps` are used.
    pub cap_count: u8,
    /// How `buffer` is sent: a [`BufferMode`] raw value. 0 without a buffer.
    pub buffer_mode: u8,
    /// The [`Rights`] the receiver shall have, or got, for each capability in
    /// `caps` (ADR-0015 §2).
    pub cap_rights: [u8; MAX_MESSAGE_CAPS],
    /// Must be 0.
    pub padding: u8,
    /// Inline data.
    pub words: [u64; MAX_MESSAGE_WORDS],
    /// Capabilities to copy to the receiver: handles of the sender, which
    /// the kernel replaces with the receiver's (ADR-0015).
    pub caps: [u64; MAX_MESSAGE_CAPS],
    /// A buffer to send along (ADR-0014).
    pub buffer: BufferRef,
}

// ADR-0006 §3: the layout is ABI. Each field is pinned, so none can move
// without failing the build.
const _: () = {
    assert!(size_of::<Message>() == MESSAGE_SIZE);
    assert!(offset_of!(Message, label) == 0);
    assert!(offset_of!(Message, badge) == 8);
    assert!(offset_of!(Message, reserved) == 16);
    assert!(offset_of!(Message, word_count) == 24);
    assert!(offset_of!(Message, cap_count) == 25);
    assert!(offset_of!(Message, buffer_mode) == 26);
    assert!(offset_of!(Message, cap_rights) == 27);
    assert!(offset_of!(Message, padding) == 31);
    assert!(offset_of!(Message, words) == 32);
    assert!(offset_of!(Message, caps) == 80);
    assert!(offset_of!(Message, buffer) == 112);
    assert!(size_of::<BufferRef>() == 16);
    assert!(offset_of!(BufferRef, handle) == 0);
    assert!(offset_of!(BufferRef, offset) == 8);
    assert!(offset_of!(BufferRef, len) == 12);
};

/// Why a [`Message`] from user space is malformed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageError {
    /// `word_count` exceeds [`MAX_MESSAGE_WORDS`].
    TooManyWords,
    /// `cap_count` exceeds [`MAX_MESSAGE_CAPS`].
    TooManyCaps,
    /// `badge`, `reserved` or `padding` is not zero.
    ReservedNotZero,
    /// A word, capability slot or rights byte past its count is not zero.
    /// Rejecting it keeps a sender from leaking stale data by accident.
    UnusedNotZero,
    /// A byte of `cap_rights` has bits that are not [`Rights`].
    BadCapRights,
    /// The buffer has an offset, a length or a mode, but no handle.
    BufferWithoutHandle,
    /// `buffer_mode` is not a known [`BufferMode`].
    BadBufferMode,
    /// The buffer range is empty.
    EmptyBufferRange,
    /// [`BufferMode::Copy`] with a page or more.
    CopyTooLarge,
}

impl Message {
    /// Read a message from its bytes in user memory. Every byte pattern is a
    /// message; [`validate`](Self::validate) decides if it is a good one.
    pub fn from_bytes(bytes: &[u8; MESSAGE_SIZE]) -> Self {
        let u64_at = |at: usize| u64::from_le_bytes(array_at(bytes, at));
        let u32_at = |at: usize| u32::from_le_bytes(array_at(bytes, at));
        Self {
            label: u64_at(offset_of!(Message, label)),
            badge: u64_at(offset_of!(Message, badge)),
            reserved: u64_at(offset_of!(Message, reserved)),
            word_count: bytes[offset_of!(Message, word_count)],
            cap_count: bytes[offset_of!(Message, cap_count)],
            buffer_mode: bytes[offset_of!(Message, buffer_mode)],
            cap_rights: array_at(bytes, offset_of!(Message, cap_rights)),
            padding: bytes[offset_of!(Message, padding)],
            words: core::array::from_fn(|i| u64_at(offset_of!(Message, words) + 8 * i)),
            caps: core::array::from_fn(|i| u64_at(offset_of!(Message, caps) + 8 * i)),
            buffer: BufferRef {
                handle: u64_at(offset_of!(Message, buffer)),
                offset: u32_at(offset_of!(Message, buffer) + offset_of!(BufferRef, offset)),
                len: u32_at(offset_of!(Message, buffer) + offset_of!(BufferRef, len)),
            },
        }
    }

    /// The message's bytes as they are laid out in user memory.
    pub fn to_bytes(&self) -> [u8; MESSAGE_SIZE] {
        let mut bytes = [0; MESSAGE_SIZE];
        let mut put = |at: usize, value: &[u8]| bytes[at..at + value.len()].copy_from_slice(value);
        put(offset_of!(Message, label), &self.label.to_le_bytes());
        put(offset_of!(Message, badge), &self.badge.to_le_bytes());
        put(offset_of!(Message, reserved), &self.reserved.to_le_bytes());
        put(offset_of!(Message, word_count), &[self.word_count]);
        put(offset_of!(Message, cap_count), &[self.cap_count]);
        put(offset_of!(Message, buffer_mode), &[self.buffer_mode]);
        put(offset_of!(Message, cap_rights), &self.cap_rights);
        put(offset_of!(Message, padding), &[self.padding]);
        for (i, word) in self.words.iter().enumerate() {
            put(offset_of!(Message, words) + 8 * i, &word.to_le_bytes());
        }
        for (i, cap) in self.caps.iter().enumerate() {
            put(offset_of!(Message, caps) + 8 * i, &cap.to_le_bytes());
        }
        let buffer = offset_of!(Message, buffer);
        put(buffer, &self.buffer.handle.to_le_bytes());
        put(
            buffer + offset_of!(BufferRef, offset),
            &self.buffer.offset.to_le_bytes(),
        );
        put(
            buffer + offset_of!(BufferRef, len),
            &self.buffer.len.to_le_bytes(),
        );
        bytes
    }

    /// Check everything the layout alone can decide. Malformed messages are
    /// rejected, never repaired.
    ///
    /// # Errors
    ///
    /// The first [`MessageError`] that applies, in declaration order.
    pub fn validate(&self) -> Result<(), MessageError> {
        let words = usize::from(self.word_count);
        let caps = usize::from(self.cap_count);
        if words > MAX_MESSAGE_WORDS {
            return Err(MessageError::TooManyWords);
        }
        if caps > MAX_MESSAGE_CAPS {
            return Err(MessageError::TooManyCaps);
        }
        if self.badge != 0 || self.reserved != 0 || self.padding != 0 {
            return Err(MessageError::ReservedNotZero);
        }
        if self.words[words..].iter().any(|w| *w != 0)
            || self.caps[caps..].iter().any(|c| *c != 0)
            || self.cap_rights[caps..].iter().any(|r| *r != 0)
        {
            return Err(MessageError::UnusedNotZero);
        }
        if self
            .cap_rights
            .iter()
            .any(|r| Rights::from_bits((*r).into()).is_err())
        {
            return Err(MessageError::BadCapRights);
        }
        if self.buffer.is_null() {
            if self.buffer != BufferRef::NULL || self.buffer_mode != 0 {
                return Err(MessageError::BufferWithoutHandle);
            }
            return Ok(());
        }
        let mode = BufferMode::from_raw(self.buffer_mode)?;
        if self.buffer.len == 0 {
            return Err(MessageError::EmptyBufferRange);
        }
        if mode == BufferMode::Copy && self.buffer.len as usize >= BUFFER_PAGE_SIZE {
            return Err(MessageError::CopyTooLarge);
        }
        Ok(())
    }
}

fn array_at<const K: usize>(bytes: &[u8; MESSAGE_SIZE], at: usize) -> [u8; K] {
    core::array::from_fn(|i| bytes[at + i])
}

#[cfg(test)]
mod tests {
    use super::{
        BufferMode, BufferRef, Message, MessageError, MAX_MESSAGE_CAPS, MAX_MESSAGE_WORDS,
        MESSAGE_SIZE,
    };

    #[test]
    fn bytes_map_to_the_documented_offsets() {
        // Every byte differs, so a misplaced or swapped field shows.
        let bytes: [u8; MESSAGE_SIZE] = core::array::from_fn(|i| i as u8);
        let m = Message::from_bytes(&bytes);
        assert_eq!(m.label, 0x0706_0504_0302_0100);
        assert_eq!(m.badge, 0x0f0e_0d0c_0b0a_0908);
        assert_eq!(m.reserved, 0x1716_1514_1312_1110);
        assert_eq!((m.word_count, m.cap_count), (24, 25));
        assert_eq!(m.buffer_mode, 26);
        assert_eq!((m.cap_rights, m.padding), ([27, 28, 29, 30], 31));
        assert_eq!(m.words[0], 0x2726_2524_2322_2120);
        assert_eq!(m.words[5], 0x4f4e_4d4c_4b4a_4948);
        assert_eq!(m.caps[0], 0x5756_5554_5352_5150);
        assert_eq!(m.caps[3], 0x6f6e_6d6c_6b6a_6968);
        assert_eq!(m.buffer.handle, 0x7776_7574_7372_7170);
        assert_eq!((m.buffer.offset, m.buffer.len), (0x7b7a_7978, 0x7f7e_7d7c));
        assert_eq!(m.to_bytes(), bytes, "and back");
    }

    fn full() -> Message {
        Message {
            label: 7,
            word_count: 6,
            cap_count: 4,
            words: [1, 2, 3, 4, 5, 6],
            caps: [0x1_0001; 4],
            cap_rights: [0, 1, 0b1010, 0b1_1111],
            buffer: BufferRef {
                handle: 0x1_0002,
                offset: 0,
                len: 4096,
            },
            ..Message::default()
        }
    }

    #[test]
    fn empty_and_full_messages_are_valid() {
        assert_eq!(Message::default().validate(), Ok(()));
        assert_eq!(full().validate(), Ok(()));
    }

    #[test]
    fn counts_past_the_arrays_are_rejected() {
        for n in MAX_MESSAGE_WORDS as u8 + 1..=u8::MAX {
            let m = Message {
                word_count: n,
                ..full()
            };
            assert_eq!(m.validate(), Err(MessageError::TooManyWords), "{n}");
        }
        for n in MAX_MESSAGE_CAPS as u8 + 1..=u8::MAX {
            let m = Message {
                cap_count: n,
                ..full()
            };
            assert_eq!(m.validate(), Err(MessageError::TooManyCaps), "{n}");
        }
    }

    #[test]
    fn a_sender_cannot_set_the_badge_or_reserved_fields() {
        let reserved = Err(MessageError::ReservedNotZero);
        assert_eq!(Message { badge: 1, ..full() }.validate(), reserved);
        assert_eq!(
            Message {
                reserved: 1,
                ..full()
            }
            .validate(),
            reserved
        );
        assert_eq!(
            Message {
                padding: 1,
                ..full()
            }
            .validate(),
            reserved
        );
    }

    #[test]
    fn every_slot_past_its_count_must_be_zero() {
        for used in 0..MAX_MESSAGE_WORDS {
            for stale in used..MAX_MESSAGE_WORDS {
                let mut m = Message {
                    word_count: used as u8,
                    ..Message::default()
                };
                m.words[stale] = 9;
                assert_eq!(m.validate(), Err(MessageError::UnusedNotZero));
            }
        }
        for used in 0..MAX_MESSAGE_CAPS {
            for stale in used..MAX_MESSAGE_CAPS {
                let mut m = Message {
                    cap_count: used as u8,
                    ..Message::default()
                };
                m.caps[stale] = 9;
                assert_eq!(m.validate(), Err(MessageError::UnusedNotZero));
                m.caps[stale] = 0;
                m.cap_rights[stale] = 1;
                assert_eq!(m.validate(), Err(MessageError::UnusedNotZero));
            }
        }
    }

    #[test]
    fn a_used_slot_may_be_zero() {
        let m = Message {
            word_count: 6,
            cap_count: 4,
            ..Message::default()
        };
        assert_eq!(m.validate(), Ok(()), "zero is a value; the count decides");
    }

    #[test]
    fn a_buffer_range_needs_a_handle() {
        for (offset, len) in [(1, 0), (0, 1)] {
            let buffer = BufferRef {
                handle: 0,
                offset,
                len,
            };
            let m = Message {
                buffer,
                ..Message::default()
            };
            assert_eq!(m.validate(), Err(MessageError::BufferWithoutHandle));
        }
    }

    #[test]
    fn unknown_rights_are_refused() {
        for slot in 0..MAX_MESSAGE_CAPS {
            for bit in 5..8 {
                let mut m = full();
                m.cap_rights[slot] |= 1 << bit;
                assert_eq!(m.validate(), Err(MessageError::BadCapRights));
            }
        }
    }

    #[test]
    fn a_message_without_a_buffer_has_mode_zero() {
        assert_eq!(Message::default().buffer_mode, BufferMode::MOVE);
        let m = Message {
            buffer_mode: BufferMode::COPY,
            ..Message::default()
        };
        assert_eq!(m.validate(), Err(MessageError::BufferWithoutHandle));
    }

    #[test]
    fn buffer_modes_and_their_limits() {
        let send = |buffer_mode, len| {
            let buffer = BufferRef {
                handle: 1,
                offset: 9,
                len,
            };
            Message {
                buffer_mode,
                buffer,
                ..Message::default()
            }
            .validate()
        };
        assert_eq!(send(BufferMode::MOVE, 65536), Ok(()));
        assert_eq!(send(BufferMode::COPY, 4095), Ok(()));
        assert_eq!(
            send(BufferMode::COPY, 4096),
            Err(MessageError::CopyTooLarge)
        );
        for mode in [BufferMode::MOVE, BufferMode::COPY] {
            assert_eq!(send(mode, 0), Err(MessageError::EmptyBufferRange));
        }
        for mode in 2..=u8::MAX {
            assert_eq!(send(mode, 1), Err(MessageError::BadBufferMode), "{mode}");
        }
    }
}
