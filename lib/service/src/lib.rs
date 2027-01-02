//! `ferrous-service`: what a service is asked and what it answers (ADR-0019).
//!
//! A service is a program that others call, above all a driver. This crate says
//! what the words of their [`Message`]s mean. It is pure, `no_std` and free of
//! `unsafe`: sending and receiving is up to `ferrous-userspace` and the kernel.
//!
//! | Item | Purpose |
//! |------|---------|
//! | [`Sender`] | Who sent a message, from its badge |
//! | [`Request`] | What a service is asked |
//! | [`done`], [`Failure`], [`read_answer`] | What it answers |
//! | [`ready`], [`is_ready`] | What a service tells whoever started it |
//!
//! Everything that is read here comes from another program. A message is either
//! exactly as described, or [`Failure::Malformed`].

#![no_std]
#![warn(missing_docs)]

// `#[test]` needs the std harness on the host; the crate itself stays no_std.
#[cfg(test)]
extern crate std;

use ferrous_ipc::{BufferMode, BufferRef, Message, MAX_MESSAGE_WORDS};

/// The version of this protocol, which a service answers a [`Request::Ping`]
/// with. It goes up when what is here changes its meaning.
pub const VERSION: u64 = 1;

/// The most bytes that fit into the words of a [`Request::Write`]: one word is
/// for their number.
pub const MAX_INLINE: usize = (MAX_MESSAGE_WORDS - 1) * 8;

/// Labels of requests and notices. They are ABI.
mod label {
    pub const PING: u64 = 1;
    pub const SHUT_DOWN: u64 = 2;
    pub const WRITE: u64 = 3;
    pub const READY: u64 = 4;
}

/// Labels from here on mean what the service says they mean. The ones below are
/// the same for all.
pub const PRIVATE: u64 = 0x1000;

// ---------------------------------------------------------------------------
// Who
// ---------------------------------------------------------------------------

/// Badges from here on are not for clients. Whoever hands out capabilities to a
/// service's endpoint must keep to that.
const RESERVED: u64 = 1 << 63;

/// Who sent a message, as its badge says. The kernel sets it, so it can be
/// believed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    /// Whoever started the service and may end it.
    Supervisor,
    /// The kernel: interrupt number `0` of the device, if it has several.
    Interrupt(u8),
    /// Anyone else, with this badge. 0 means not identified.
    Client(u64),
}

impl Sender {
    /// Who has this badge.
    pub const fn from_badge(badge: u64) -> Self {
        const LAST_INTERRUPT: u64 = Sender::Interrupt(u8::MAX).badge();
        match badge {
            u64::MAX => Sender::Supervisor,
            RESERVED..=LAST_INTERRUPT => Sender::Interrupt(badge as u8),
            _ => Sender::Client(badge),
        }
    }

    /// The badge that says so. That of a client must be less than 2^63.
    pub const fn badge(self) -> u64 {
        match self {
            Sender::Supervisor => u64::MAX,
            Sender::Interrupt(n) => RESERVED + n as u64,
            Sender::Client(badge) => badge,
        }
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// What a service is asked. Each is a call, and gets one answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Are you there? The answer's word is the [`VERSION`]. Every service must
    /// answer it, and soon.
    Ping,
    /// End yourself. Only from the [`Sender::Supervisor`]. The answer comes first,
    /// and the process ends some time after it.
    ShutDown,
    /// Write these bytes to the device. The answer's word says how many were
    /// taken.
    Write(Bytes),
    /// Something that only this service knows.
    Private {
        /// What, from [`PRIVATE`] on.
        label: u64,
        /// More about it. Words that were not sent are 0.
        words: [u64; MAX_MESSAGE_WORDS],
    },
}

/// The bytes of a [`Request::Write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bytes {
    /// In the message itself.
    Inline(Inline),
    /// In a message buffer (ADR-0014). Its handle is the receiver's, after
    /// receiving.
    Buffer(BufferRef),
}

/// Up to [`MAX_INLINE`] bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inline {
    len: u8,
    /// Those after `len` are 0.
    bytes: [u8; MAX_INLINE],
}

impl Inline {
    /// As many of the first `bytes` as fit.
    pub fn first_of(bytes: &[u8]) -> Self {
        let len = bytes.len().min(MAX_INLINE);
        let mut inline = Self {
            len: len as u8, // <= MAX_INLINE
            bytes: [0; MAX_INLINE],
        };
        inline.bytes[..len].copy_from_slice(&bytes[..len]);
        inline
    }

    /// The bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    /// How many words they take, without the one for their number.
    const fn words(len: usize) -> usize {
        len.div_ceil(8)
    }
}

impl Request {
    /// The message that asks for this.
    pub fn to_message(&self) -> Message {
        match self {
            Request::Ping => with_words(label::PING, &[]),
            Request::ShutDown => with_words(label::SHUT_DOWN, &[]),
            Request::Write(Bytes::Inline(inline)) => {
                let mut words = [0; MAX_MESSAGE_WORDS];
                words[0] = inline.len.into();
                for (word, bytes) in words[1..].iter_mut().zip(inline.bytes.chunks_exact(8)) {
                    *word = bytes
                        .iter()
                        .rev()
                        .fold(0, |word, byte| word << 8 | u64::from(*byte));
                }
                let used = 1 + Inline::words(inline.len.into());
                with_words(label::WRITE, &words[..used])
            }
            Request::Write(Bytes::Buffer(buffer)) => Message {
                buffer: *buffer,
                buffer_mode: BufferMode::MOVE,
                ..with_words(label::WRITE, &[])
            },
            Request::Private { label, words } => with_words(*label, words),
        }
    }

    /// What `message` asks for. Who sent it, and capabilities that came along,
    /// are not looked at.
    ///
    /// # Errors
    ///
    /// [`Failure::UnknownRequest`] or [`Failure::Malformed`].
    pub fn from_message(message: &Message) -> Result<Self, Failure> {
        let words = words_of(message)?;
        let has_buffer = !message.buffer.is_null();
        let request = match message.label {
            label::PING => Request::Ping,
            label::SHUT_DOWN => Request::ShutDown,
            label::WRITE if has_buffer => Request::Write(Bytes::Buffer(message.buffer)),
            label::WRITE => return Ok(Request::Write(Bytes::Inline(inline_from(words)?))),
            label @ PRIVATE.. if !has_buffer => {
                return Ok(Request::Private {
                    label,
                    words: message.words,
                })
            }
            PRIVATE.. => return Err(Failure::Malformed),
            _ => return Err(Failure::UnknownRequest),
        };
        // None of these has any words, and only `WRITE` a buffer.
        let may_have_buffer = matches!(request, Request::Write(_));
        if !words.is_empty() || has_buffer && !may_have_buffer {
            return Err(Failure::Malformed);
        }
        Ok(request)
    }
}

fn inline_from(words: &[u64]) -> Result<Inline, Failure> {
    let (len, words) = words.split_first().ok_or(Failure::Malformed)?;
    let len = usize::try_from(*len).map_err(|_| Failure::Malformed)?;
    // There are no more words than `MAX_INLINE` takes, so `len` is not more
    // either.
    if words.len() != Inline::words(len) {
        return Err(Failure::Malformed);
    }
    let mut bytes = [0; MAX_INLINE];
    for (bytes, word) in bytes.chunks_exact_mut(8).zip(words) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    // Like the kernel with unused words: what should not be there is refused, so
    // that nobody leaks something by accident.
    if bytes[len..].iter().any(|byte| *byte != 0) {
        return Err(Failure::Malformed);
    }
    Ok(Inline {
        len: len as u8, // <= MAX_INLINE
        bytes,
    })
}

// ---------------------------------------------------------------------------
// Answers
// ---------------------------------------------------------------------------

/// Why a service did not do what it was asked. The numbers are ABI: the labels of
/// answers, where 0 means that it was done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Failure {
    /// This service does not know the request.
    UnknownRequest = 1,
    /// The message is not as this crate describes it. Also what a caller makes of
    /// an answer that is not.
    Malformed = 2,
    /// Not from this sender.
    NotAllowed = 3,
    /// The device did not do it.
    DeviceFailed = 4,
}

impl Failure {
    /// Every failure.
    pub const ALL: [Failure; 4] = [
        Failure::UnknownRequest,
        Failure::Malformed,
        Failure::NotAllowed,
        Failure::DeviceFailed,
    ];

    /// The message that says so.
    pub fn to_message(self) -> Message {
        with_words(self as u64, &[])
    }
}

/// The label of an answer to a request that was carried out.
const DONE: u64 = 0;

/// The answer to a request that was carried out, with at most
/// [`MAX_MESSAGE_WORDS`] `words`. More are left out.
pub fn done(words: &[u64]) -> Message {
    with_words(DONE, words)
}

/// The words of an answer.
///
/// # Errors
///
/// The [`Failure`] it reports, or [`Failure::Malformed`] if it is no answer.
pub fn read_answer(message: &Message) -> Result<&[u64], Failure> {
    let words = words_of(message)?;
    if message.label == DONE {
        return Ok(words);
    }
    let mut failures = Failure::ALL.into_iter();
    Err(failures
        .find(|failure| *failure as u64 == message.label)
        .unwrap_or(Failure::Malformed))
}

// ---------------------------------------------------------------------------
// Notices
// ---------------------------------------------------------------------------

/// What a service sends to whoever started it, once it can take requests. A plain
/// message, which gets no answer.
pub fn ready() -> Message {
    with_words(label::READY, &[])
}

/// `true` if `message` is [`ready`].
pub fn is_ready(message: &Message) -> bool {
    message.label == label::READY
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

fn with_words(label: u64, words: &[u64]) -> Message {
    let count = words.len().min(MAX_MESSAGE_WORDS);
    let mut message = Message {
        label,
        word_count: count as u8, // <= MAX_MESSAGE_WORDS
        ..Message::default()
    };
    message.words[..count].copy_from_slice(&words[..count]);
    message
}

/// The words that were sent. The kernel has checked their number, but this crate
/// does not rely on where a message comes from.
fn words_of(message: &Message) -> Result<&[u64], Failure> {
    let count = usize::from(message.word_count);
    message.words.get(..count).ok_or(Failure::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const BUFFER: BufferRef = BufferRef {
        handle: 0x1_0007,
        offset: 8,
        len: 300,
    };

    fn write(bytes: &[u8]) -> Request {
        Request::Write(Bytes::Inline(Inline::first_of(bytes)))
    }

    fn private(label: u64) -> Request {
        Request::Private {
            label,
            words: [1, 2, 3, 4, 5, u64::MAX],
        }
    }

    #[test]
    fn a_service_reads_what_its_client_wrote() {
        let bytes: Vec<u8> = (1..=MAX_INLINE as u8).collect();
        let mut requests = std::vec![
            Request::Ping,
            Request::ShutDown,
            Request::Write(Bytes::Buffer(BUFFER)),
            private(PRIVATE),
            private(u64::MAX),
        ];
        requests.extend((0..=MAX_INLINE).map(|len| write(&bytes[..len])));
        for request in requests {
            let message = request.to_message();
            assert_eq!(message.validate(), Ok(()), "the kernel lets it through");
            assert_eq!(Request::from_message(&message), Ok(request));
        }
    }

    #[test]
    fn the_numbers_are_abi() {
        let labels = [
            Request::Ping.to_message(),
            Request::ShutDown.to_message(),
            write(b"").to_message(),
            ready(),
        ];
        assert_eq!(labels.map(|m| m.label), [1, 2, 3, 4]);
        assert_eq!(Failure::ALL.map(|f| f as u64), [1, 2, 3, 4]);
        assert_eq!(PRIVATE, 0x1000);
        // The first byte is the lowest of the second word.
        let message = write(b"\x01\x02abcdef\x09").to_message();
        assert_eq!(message.word_count, 3);
        assert_eq!(message.words[..3], [9, 0x6665_6463_6261_0201, 9]);
    }

    #[test]
    fn inline_bytes_are_cut_off_where_they_no_longer_fit() {
        for len in [0, 1, MAX_INLINE - 1, MAX_INLINE, MAX_INLINE + 1, 1000] {
            let bytes = std::vec![0xAB; len];
            let inline = Inline::first_of(&bytes);
            assert_eq!(inline.as_slice(), &bytes[..len.min(MAX_INLINE)]);
        }
    }

    #[test]
    fn what_is_not_exactly_a_request_is_refused() {
        let good = write(b"123456789").to_message();
        let change = |change: fn(&mut Message)| {
            let mut message = good;
            change(&mut message);
            message
        };
        for message in [
            change(|m| m.word_count = 0),       // no length
            change(|m| m.word_count = 2),       // too few words
            change(|m| m.word_count = 4),       // too many
            change(|m| m.word_count = 7),       // more than there are
            change(|m| m.word_count = u8::MAX), // the same
            change(|m| m.words[0] = 8),         // one word is enough for these
            change(|m| m.words[0] = 17),        // these need one more
            change(|m| m.words[0] = 41),        // more than fit
            change(|m| m.words[0] = u64::MAX),  // the same
            change(|m| m.words[2] |= 1 << 8),   // a byte after the last
            change(|m| m.buffer = BUFFER),      // both ways at once
            with_words(label::PING, &[0]),      // words that mean nothing
            with_words(label::SHUT_DOWN, &[1]), // the same
            Message {
                buffer: BUFFER,
                ..Request::Ping.to_message()
            },
            Message {
                buffer: BUFFER,
                ..private(PRIVATE).to_message()
            },
        ] {
            let request = Request::from_message(&message);
            assert_eq!(request, Err(Failure::Malformed), "{message:?}");
        }
        for label in [0, label::READY, 5, PRIVATE - 1] {
            let request = Request::from_message(&with_words(label, &[]));
            assert_eq!(request, Err(Failure::UnknownRequest), "{label}");
        }
    }

    #[test]
    fn no_message_makes_reading_it_panic() {
        // Not random, but every byte of the message takes unusual values.
        for n in 0..ferrous_ipc::MESSAGE_SIZE {
            for value in [0, 1, 2, 3, 6, 7, 41, 0x7F, 0x80, 0xFF] {
                for request in [write(b"bytes"), Request::Ping, private(PRIVATE)] {
                    let mut bytes = request.to_message().to_bytes();
                    bytes[n] = value;
                    let message = Message::from_bytes(&bytes);
                    let _ = Request::from_message(&message);
                    let _ = read_answer(&message);
                }
            }
        }
    }

    #[test]
    fn answers_say_what_came_of_it() {
        assert_eq!(read_answer(&done(&[])), Ok(&[][..]));
        assert_eq!(read_answer(&done(&[7, 8])), Ok(&[7, 8][..]));
        let too_many = done(&[1; 7]);
        assert_eq!(read_answer(&too_many), Ok(&[1; 6][..]));
        for failure in Failure::ALL {
            assert_eq!(read_answer(&failure.to_message()), Err(failure));
        }
        for label in [5, PRIVATE, u64::MAX] {
            let no_answer = with_words(label, &[]);
            assert_eq!(read_answer(&no_answer), Err(Failure::Malformed));
        }
        let broken = Message {
            word_count: 7,
            ..done(&[])
        };
        assert_eq!(read_answer(&broken), Err(Failure::Malformed));
    }

    #[test]
    fn badges_tell_who_it_is() {
        for sender in [
            Sender::Supervisor,
            Sender::Interrupt(0),
            Sender::Interrupt(u8::MAX),
            Sender::Client(0),
            Sender::Client(RESERVED - 1),
        ] {
            assert_eq!(Sender::from_badge(sender.badge()), sender);
        }
        // Reserved, but for nobody: no rights come with it.
        for badge in [RESERVED + 256, u64::MAX - 1] {
            assert_eq!(Sender::from_badge(badge), Sender::Client(badge));
        }
    }

    #[test]
    fn ready_is_no_request_and_no_answer() {
        assert!(is_ready(&ready()));
        assert!(!is_ready(&Request::Ping.to_message()));
        assert!(!is_ready(&done(&[])));
    }
}
