//! [`Channel`]: a bidirectional pair of endpoints (ADR-0006 §4).

use ferrous_cap::ObjectId;

/// Two endpoints, one per direction. The kernel links them as peers, so
/// closing either closes both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    a_to_b: ObjectId,
    b_to_a: ObjectId,
}

/// What one side of a [`Channel`] uses: it holds `WRITE` on `send` and
/// `READ` on `receive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelSide {
    /// The endpoint this side sends to.
    pub send: ObjectId,
    /// The endpoint this side receives from.
    pub receive: ObjectId,
}

impl Channel {
    /// Pair two endpoints.
    pub const fn new(a_to_b: ObjectId, b_to_a: ObjectId) -> Self {
        Self { a_to_b, b_to_a }
    }

    /// Side A's endpoints.
    pub const fn side_a(&self) -> ChannelSide {
        ChannelSide {
            send: self.a_to_b,
            receive: self.b_to_a,
        }
    }

    /// Side B's endpoints.
    pub const fn side_b(&self) -> ChannelSide {
        ChannelSide {
            send: self.b_to_a,
            receive: self.a_to_b,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Channel;
    use ferrous_cap::ObjectId;

    #[test]
    fn each_side_sends_where_the_other_receives() {
        let (x, y) = (ObjectId::new(1, 1), ObjectId::new(2, 1));
        let c = Channel::new(x, y);
        assert_eq!((c.side_a().send, c.side_a().receive), (x, y));
        assert_eq!(c.side_a().send, c.side_b().receive);
        assert_eq!(c.side_b().send, c.side_a().receive);
    }
}
