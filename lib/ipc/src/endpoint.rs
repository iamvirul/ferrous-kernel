//! [`Endpoint`]: tasks waiting to exchange messages (ADR-0006 §2).

use ferrous_cap::ObjectId;
use ferrous_sched::{RunQueue, RunQueueError};

/// The FIFO of tasks blocked on an endpoint.
pub type WaitQueue<W, const N: usize> = RunQueue<W, N>;

/// What an endpoint is doing. Computed from its fields, never stored, so it
/// cannot disagree with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointState {
    /// No receiver is waiting. Senders may be queued.
    Open,
    /// At least one receiver is blocked waiting for a message.
    Waiting,
    /// Terminal: nothing can be sent or received.
    Closed,
}

/// Errors from [`Endpoint`] operations. None changes the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointError {
    /// The endpoint is closed.
    Closed,
    /// The task is already blocked on this endpoint: a kernel bug.
    AlreadyWaiting,
    /// The queue is full. Unreachable when `N` is the number of tasks,
    /// because a blocked task occupies one entry.
    Full,
}

/// What the kernel must do with the calling task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a Block or Match that is ignored strands a task"]
pub enum Action<W> {
    /// The caller was queued: block it.
    Block,
    /// This task was blocked on the other side and is now off the queue:
    /// hand the message over and wake it.
    Match(W),
}

/// Which kind of task is queued. Meaningless while the queue is empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waiters {
    Senders,
    Receivers,
}

/// A target that processes send messages to.
///
/// `W` names a task and `N` bounds the queue. Senders and receivers never
/// wait at the same time, because the second to arrive is matched with the
/// first, so one queue serves both.
#[derive(Debug)]
pub struct Endpoint<W, const N: usize> {
    owner: u64,
    peer: Option<ObjectId>,
    closed: bool,
    waiters: Waiters,
    queue: WaitQueue<W, N>,
}

impl<W: Copy + Eq, const N: usize> Endpoint<W, N> {
    /// An open endpoint created by process `owner`.
    pub const fn new(owner: u64) -> Self {
        Self {
            owner,
            peer: None,
            closed: false,
            waiters: Waiters::Senders,
            queue: WaitQueue::new(),
        }
    }

    /// The pid of the process that created it.
    pub const fn owner(&self) -> u64 {
        self.owner
    }

    /// The other half of the channel this endpoint belongs to, if any.
    pub const fn peer(&self) -> Option<ObjectId> {
        self.peer
    }

    /// Link this endpoint to the other half of a channel.
    pub fn set_peer(&mut self, peer: ObjectId) {
        self.peer = Some(peer);
    }

    /// The current state.
    pub const fn state(&self) -> EndpointState {
        if self.closed {
            EndpointState::Closed
        } else if !self.queue.is_empty() && matches!(self.waiters, Waiters::Receivers) {
            EndpointState::Waiting
        } else {
            EndpointState::Open
        }
    }

    /// Number of tasks blocked on this endpoint.
    pub const fn waiting(&self) -> usize {
        self.queue.len()
    }

    /// `sender` has a message to send: match the oldest waiting receiver, or
    /// queue the sender.
    ///
    /// # Errors
    ///
    /// See [`EndpointError`].
    pub fn send(&mut self, sender: W) -> Result<Action<W>, EndpointError> {
        self.meet(sender, Waiters::Senders)
    }

    /// `receiver` wants a message: match the oldest waiting sender, or queue
    /// the receiver.
    ///
    /// # Errors
    ///
    /// See [`EndpointError`].
    pub fn receive(&mut self, receiver: W) -> Result<Action<W>, EndpointError> {
        self.meet(receiver, Waiters::Receivers)
    }

    /// The kernel itself has a message: take the oldest waiting receiver off the
    /// queue, if there is one. Unlike a task, the kernel never waits.
    pub fn take_receiver(&mut self) -> Option<W> {
        match self.state() {
            EndpointState::Waiting => self.queue.dequeue(),
            EndpointState::Open | EndpointState::Closed => None,
        }
    }

    /// Take `task` off the queue because it was killed or timed out. Returns
    /// whether it was waiting. Must happen before the task's id is reused,
    /// or a later match would wake a stranger.
    pub fn cancel(&mut self, task: W) -> bool {
        self.queue.remove(task)
    }

    /// Close the endpoint and return every waiter, oldest first, for the
    /// kernel to wake.
    ///
    /// # Errors
    ///
    /// [`EndpointError::Closed`] if it is already closed.
    pub fn close(&mut self) -> Result<WaitQueue<W, N>, EndpointError> {
        if self.closed {
            return Err(EndpointError::Closed);
        }
        self.closed = true;
        Ok(core::mem::take(&mut self.queue))
    }

    fn meet(&mut self, task: W, role: Waiters) -> Result<Action<W>, EndpointError> {
        if self.closed {
            return Err(EndpointError::Closed);
        }
        // Checked before matching, so a task can never be matched with itself.
        if self.queue.contains(task) {
            return Err(EndpointError::AlreadyWaiting);
        }
        if self.waiters != role {
            if let Some(other) = self.queue.dequeue() {
                return Ok(Action::Match(other));
            }
        }
        self.queue.enqueue(task).map_err(|e| match e {
            RunQueueError::AlreadyQueued => EndpointError::AlreadyWaiting,
            RunQueueError::Full => EndpointError::Full,
        })?;
        self.waiters = role;
        Ok(Action::Block)
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, Endpoint, EndpointError, EndpointState};
    use ferrous_cap::ObjectId;
    use std::vec::Vec;

    type Ep = Endpoint<u16, 4>;

    fn ep() -> Ep {
        Ep::new(7)
    }

    #[test]
    fn a_new_endpoint_is_open_and_owned() {
        let e = ep();
        assert_eq!((e.state(), e.waiting()), (EndpointState::Open, 0));
        assert_eq!((e.owner(), e.peer()), (7, None));
    }

    #[test]
    fn a_sender_blocks_until_a_receiver_takes_its_message() {
        let mut e = ep();
        assert_eq!(e.send(1), Ok(Action::Block));
        assert_eq!((e.state(), e.waiting()), (EndpointState::Open, 1));
        assert_eq!(e.receive(2), Ok(Action::Match(1)));
        assert_eq!((e.state(), e.waiting()), (EndpointState::Open, 0));
    }

    #[test]
    fn a_receiver_waits_until_a_sender_arrives() {
        let mut e = ep();
        assert_eq!(e.receive(1), Ok(Action::Block));
        assert_eq!((e.state(), e.waiting()), (EndpointState::Waiting, 1));
        assert_eq!(e.send(2), Ok(Action::Match(1)));
        assert_eq!((e.state(), e.waiting()), (EndpointState::Open, 0));
    }

    #[test]
    fn both_sides_are_served_first_come_first_served() {
        let mut e = ep();
        for s in [1, 2, 3] {
            assert_eq!(e.send(s), Ok(Action::Block));
        }
        for s in [1, 2, 3] {
            assert_eq!(e.receive(9), Ok(Action::Match(s)));
        }
        for r in [4, 5] {
            assert_eq!(e.receive(r), Ok(Action::Block));
        }
        assert_eq!(e.send(9), Ok(Action::Match(4)));
        assert_eq!(e.state(), EndpointState::Waiting, "5 still waits");
        assert_eq!(e.send(9), Ok(Action::Match(5)));
    }

    #[test]
    fn the_sides_can_swap_after_the_queue_empties() {
        let mut e = ep();
        assert_eq!(e.receive(1), Ok(Action::Block));
        assert_eq!(e.send(2), Ok(Action::Match(1)));
        assert_eq!(e.send(2), Ok(Action::Block), "nobody is left to match");
        assert_eq!(e.state(), EndpointState::Open);
        assert_eq!(e.receive(1), Ok(Action::Match(2)));
    }

    #[test]
    fn a_waiting_task_cannot_queue_again_or_match_itself() {
        let mut e = ep();
        assert_eq!(e.receive(1), Ok(Action::Block));
        assert_eq!(e.receive(1), Err(EndpointError::AlreadyWaiting));
        assert_eq!(e.send(1), Err(EndpointError::AlreadyWaiting));
        assert_eq!((e.state(), e.waiting()), (EndpointState::Waiting, 1));
    }

    #[test]
    fn a_full_queue_refuses_without_changing() {
        let mut e = ep();
        for s in 0..4 {
            assert_eq!(e.send(s), Ok(Action::Block));
        }
        assert_eq!(e.send(4), Err(EndpointError::Full));
        assert_eq!(e.receive(9), Ok(Action::Match(0)));
    }

    #[test]
    fn cancel_removes_only_that_task() {
        let mut e = ep();
        for r in [1, 2, 3] {
            assert_eq!(e.receive(r), Ok(Action::Block));
        }
        assert!(e.cancel(2));
        assert!(!e.cancel(2), "no longer waiting");
        assert_eq!(e.send(9), Ok(Action::Match(1)));
        assert_eq!(e.send(9), Ok(Action::Match(3)));
        assert_eq!(e.state(), EndpointState::Open);
    }

    #[test]
    fn cancelling_the_last_receiver_reopens() {
        let mut e = ep();
        assert_eq!(e.receive(1), Ok(Action::Block));
        assert!(e.cancel(1));
        assert_eq!(e.state(), EndpointState::Open);
        assert_eq!(e.send(2), Ok(Action::Block), "1 must not be matched");
    }

    #[test]
    fn close_returns_every_waiter_in_order_and_is_terminal() {
        for receivers in [false, true] {
            let mut e = ep();
            for t in [1, 2, 3] {
                let action = if receivers { e.receive(t) } else { e.send(t) };
                assert_eq!(action, Ok(Action::Block));
            }
            let waiters: Vec<_> = e.close().unwrap().iter().collect();
            assert_eq!(waiters, [1, 2, 3]);
            assert_eq!((e.state(), e.waiting()), (EndpointState::Closed, 0));
            assert_eq!(e.send(4), Err(EndpointError::Closed));
            assert_eq!(e.receive(4), Err(EndpointError::Closed));
            assert_eq!(e.close().err(), Some(EndpointError::Closed));
        }
    }

    #[test]
    fn peers_are_linked_explicitly() {
        let mut e = ep();
        let other = ObjectId::new(3, 1);
        e.set_peer(other);
        assert_eq!(e.peer(), Some(other));
    }
}
