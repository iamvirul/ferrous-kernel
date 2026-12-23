//! [`Exchange`]: messages in transit and what each waiting task is owed
//! (ADR-0013 §2, §3).

use crate::{Action, Endpoint, EndpointError, Message};

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A plain send: a receiver took the message.
    Sent,
    /// A receive or a call: the message or the reply.
    Message(Message),
    /// The endpoint closed, or the server gave up a call without answering.
    Closed,
}

/// One task's part in an exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// Not waiting.
    Idle,
    /// Queued on an endpoint with a message to hand over.
    Sending { message: Message, wants_reply: bool },
    /// Queued on an endpoint for a message.
    Receiving,
    /// Its call was received; waiting for the answer.
    AwaitingReply,
    /// Woken, or about to be: how the wait ended.
    Done(Outcome),
}

/// What the kernel must do after [`Exchange::send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "ignoring this strands a task"]
pub struct Sent {
    /// Wake this task.
    pub wake: Option<u16>,
    /// Block the caller.
    pub block: bool,
}

/// What the kernel must do after [`Exchange::receive`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "ignoring this strands a task"]
pub struct Received {
    /// The message, if a sender was waiting. Otherwise block the caller.
    pub message: Option<Message>,
    /// Wake this task: its message was taken.
    pub wake_sender: Option<u16>,
    /// Wake this task: the receiver owed it a reply and moved on.
    pub wake_abandoned: Option<u16>,
}

/// The replying task owes no one an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoCaller;

/// The message slots and reply debts of up to `N` tasks, by task number.
///
/// Every method that completes another task's wait records its outcome
/// *before* returning that task to be woken, so a woken task always finds
/// one with [`finish`](Self::finish).
///
/// # Invariants
///
/// - A task in `Sending` or `Receiving` is queued on exactly one endpoint.
/// - If a task owes a reply, the task it owes is `AwaitingReply`, and every
///   `AwaitingReply` task is owed by exactly one task. A caller is therefore
///   answered or let go, never both and never forgotten.
#[derive(Debug)]
pub struct Exchange<const N: usize> {
    slots: [Slot; N],
    /// The caller each task must answer, if any.
    owes: [Option<u16>; N],
}

impl<const N: usize> Exchange<N> {
    /// No task is waiting. `const` so it can initialise a `static`.
    pub const fn new() -> Self {
        const { assert!(N > 0 && N <= u16::MAX as usize) };
        Self {
            slots: [const { Slot::Idle }; N],
            owes: [None; N],
        }
    }

    /// `task` sends `message` to `endpoint`, and with `wants_reply` then
    /// waits for one answer (a call).
    ///
    /// # Errors
    ///
    /// See [`EndpointError`]; nothing changes.
    ///
    /// # Panics
    ///
    /// If `task` is out of range or already waiting (a kernel bug).
    pub fn send<const M: usize>(
        &mut self,
        endpoint: &mut Endpoint<u16, M>,
        task: u16,
        message: Message,
        wants_reply: bool,
    ) -> Result<Sent, EndpointError> {
        self.assert_idle(task);
        match endpoint.send(task)? {
            Action::Block => {
                *self.slot(task) = Slot::Sending {
                    message,
                    wants_reply,
                };
                Ok(Sent {
                    wake: None,
                    block: true,
                })
            }
            Action::Match(receiver) => {
                assert_eq!(*self.slot(receiver), Slot::Receiving, "queued receiver");
                *self.slot(receiver) = Slot::Done(Outcome::Message(message));
                if wants_reply {
                    self.owe(receiver, task);
                }
                Ok(Sent {
                    wake: Some(receiver),
                    block: wants_reply,
                })
            }
        }
    }

    /// `task` wants a message from `endpoint`. If it still owes a reply, that
    /// caller is let go with [`Outcome::Closed`].
    ///
    /// # Errors
    ///
    /// See [`EndpointError`]; nothing changes, and a debt stays in place.
    ///
    /// # Panics
    ///
    /// As [`send`](Self::send).
    pub fn receive<const M: usize>(
        &mut self,
        endpoint: &mut Endpoint<u16, M>,
        task: u16,
    ) -> Result<Received, EndpointError> {
        self.assert_idle(task);
        let action = endpoint.receive(task)?;
        let wake_abandoned = self.abandon(task);
        let (message, wake_sender) = match action {
            Action::Block => {
                *self.slot(task) = Slot::Receiving;
                (None, None)
            }
            Action::Match(sender) => {
                let Slot::Sending {
                    message,
                    wants_reply,
                } = *self.slot(sender)
                else {
                    panic!("task {sender} was queued to send without a message");
                };
                if wants_reply {
                    self.owe(task, sender);
                    (Some(message), None)
                } else {
                    *self.slot(sender) = Slot::Done(Outcome::Sent);
                    (Some(message), Some(sender))
                }
            }
        };
        Ok(Received {
            message,
            wake_sender,
            wake_abandoned,
        })
    }

    /// `task` answers the call it received last. Returns the caller to wake.
    ///
    /// # Errors
    ///
    /// [`NoCaller`] if it owes no answer.
    pub fn reply(&mut self, task: u16, message: Message) -> Result<u16, NoCaller> {
        let caller = self.owes[usize::from(task)].take().ok_or(NoCaller)?;
        self.complete(caller, Outcome::Message(message));
        Ok(caller)
    }

    /// The endpoint `task` was queued on has closed. The kernel then wakes
    /// it.
    ///
    /// # Panics
    ///
    /// If it was not queued (a kernel bug).
    pub fn endpoint_closed(&mut self, task: u16) {
        let slot = self.slot(task);
        assert!(
            matches!(slot, Slot::Sending { .. } | Slot::Receiving),
            "task {task} was not queued"
        );
        *slot = Slot::Done(Outcome::Closed);
    }

    /// `task` is running and about to end. Returns the caller to wake, if it
    /// still owed one a reply.
    pub fn release(&mut self, task: u16) -> Option<u16> {
        self.assert_idle(task);
        self.abandon(task)
    }

    /// How `task`'s wait ended, once: it is idle afterwards. `None` if
    /// nothing has ended it.
    pub fn finish(&mut self, task: u16) -> Option<Outcome> {
        let slot = self.slot(task);
        let Slot::Done(outcome) = *slot else {
            return None;
        };
        *slot = Slot::Idle;
        Some(outcome)
    }

    fn slot(&mut self, task: u16) -> &mut Slot {
        &mut self.slots[usize::from(task)]
    }

    fn assert_idle(&mut self, task: u16) {
        assert_eq!(*self.slot(task), Slot::Idle, "task {task} is still waiting");
    }

    /// `server` received `caller`'s call.
    fn owe(&mut self, server: u16, caller: u16) {
        let debt = self.owes[usize::from(server)].replace(caller);
        assert_eq!(debt, None, "a receiver's old debt is settled first");
        *self.slot(caller) = Slot::AwaitingReply;
    }

    /// Let go of the caller `server` owes, if any.
    fn abandon(&mut self, server: u16) -> Option<u16> {
        let caller = self.owes[usize::from(server)].take()?;
        self.complete(caller, Outcome::Closed);
        Some(caller)
    }

    fn complete(&mut self, caller: u16, outcome: Outcome) {
        let slot = self.slot(caller);
        assert_eq!(*slot, Slot::AwaitingReply, "an owed task awaits its reply");
        *slot = Slot::Done(outcome);
    }
}

impl<const N: usize> Default for Exchange<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{Exchange, NoCaller, Outcome, Received, Sent};
    use crate::{Endpoint, EndpointError, Message};

    type Ep = Endpoint<u16, 8>;
    type Ex = Exchange<8>;

    const BLOCK: Sent = Sent {
        wake: None,
        block: true,
    };
    const QUIET: Received = Received {
        message: None,
        wake_sender: None,
        wake_abandoned: None,
    };

    fn new() -> (Ex, Ep) {
        (Ex::new(), Ep::new(1))
    }

    fn msg(label: u64) -> Message {
        Message {
            label,
            ..Message::default()
        }
    }

    fn got(label: u64) -> Option<Outcome> {
        Some(Outcome::Message(msg(label)))
    }

    #[test]
    fn send_first() {
        let (mut x, mut e) = new();
        assert_eq!(x.send(&mut e, 1, msg(5), false), Ok(BLOCK));
        assert_eq!(x.finish(1), None, "nobody has taken it yet");
        let r = x.receive(&mut e, 2).unwrap();
        assert_eq!(
            r,
            Received {
                message: Some(msg(5)),
                wake_sender: Some(1),
                ..QUIET
            }
        );
        assert_eq!(x.finish(1), Some(Outcome::Sent));
        assert_eq!(x.finish(1), None, "an outcome is taken once");
    }

    #[test]
    fn receive_first() {
        let (mut x, mut e) = new();
        assert_eq!(x.receive(&mut e, 2), Ok(QUIET));
        assert_eq!(x.finish(2), None);
        let s = x.send(&mut e, 1, msg(5), false);
        assert_eq!(
            s,
            Ok(Sent {
                wake: Some(2),
                block: false
            })
        );
        assert_eq!(x.finish(2), got(5));
    }

    /// The bug ADR-0006 §1 rules out: a sender that did not block must be
    /// able to send again before the first receiver has read its message.
    #[test]
    fn a_second_send_does_not_overwrite_an_unread_message() {
        let (mut x, mut e) = new();
        assert_eq!(x.receive(&mut e, 2), Ok(QUIET));
        assert_eq!(x.receive(&mut e, 3), Ok(QUIET));
        for (label, receiver) in [(5, 2), (6, 3)] {
            let s = x.send(&mut e, 1, msg(label), false).unwrap();
            assert_eq!(s.wake, Some(receiver));
        }
        assert_eq!((x.finish(2), x.finish(3)), (got(5), got(6)));
    }

    #[test]
    fn a_call_waits_for_its_reply_whoever_came_first() {
        for server_first in [true, false] {
            let (mut x, mut e) = new();
            if server_first {
                assert_eq!(x.receive(&mut e, 2), Ok(QUIET));
                let s = x.send(&mut e, 1, msg(5), true);
                assert_eq!(
                    s,
                    Ok(Sent {
                        wake: Some(2),
                        block: true
                    })
                );
                assert_eq!(x.finish(2), got(5));
            } else {
                assert_eq!(x.send(&mut e, 1, msg(5), true), Ok(BLOCK));
                let r = x.receive(&mut e, 2).unwrap();
                assert_eq!(
                    r,
                    Received {
                        message: Some(msg(5)),
                        ..QUIET
                    },
                    "not woken yet"
                );
            }
            assert_eq!(x.finish(1), None, "received is not answered");
            assert_eq!(x.reply(2, msg(9)), Ok(1));
            assert_eq!(x.finish(1), got(9));
            assert_eq!(x.reply(2, msg(9)), Err(NoCaller), "the right is used up");
        }
    }

    #[test]
    fn a_plain_send_earns_no_reply() {
        let (mut x, mut e) = new();
        let _ = x.send(&mut e, 1, msg(5), false).unwrap();
        let _ = x.receive(&mut e, 2).unwrap();
        assert_eq!(x.reply(2, msg(9)), Err(NoCaller));
    }

    #[test]
    fn a_reply_reaches_only_the_task_that_called() {
        let (mut x, mut e) = new();
        for caller in [1, 3] {
            assert_eq!(x.send(&mut e, caller, msg(caller.into()), true), Ok(BLOCK));
        }
        let _ = x.receive(&mut e, 2).unwrap(); // takes 1's call
        let _ = x.receive(&mut e, 4).unwrap(); // takes 3's call
        assert_eq!(x.reply(4, msg(30)), Ok(3));
        assert_eq!(x.reply(2, msg(10)), Ok(1));
        assert_eq!((x.finish(1), x.finish(3)), (got(10), got(30)));
    }

    #[test]
    fn receiving_again_lets_the_unanswered_caller_go() {
        let (mut x, mut e) = new();
        let _ = x.send(&mut e, 1, msg(5), true).unwrap();
        let _ = x.receive(&mut e, 2).unwrap();
        let again = x.receive(&mut e, 2);
        assert_eq!(
            again,
            Ok(Received {
                wake_abandoned: Some(1),
                ..QUIET
            })
        );
        assert_eq!(x.finish(1), Some(Outcome::Closed));
        assert_eq!(x.reply(2, msg(9)), Err(NoCaller), "too late to answer");
    }

    #[test]
    fn receiving_the_next_call_moves_the_debt() {
        let (mut x, mut e) = new();
        for caller in [1, 3] {
            let _ = x.send(&mut e, caller, msg(caller.into()), true).unwrap();
        }
        let _ = x.receive(&mut e, 2).unwrap();
        let next = x.receive(&mut e, 2).unwrap();
        assert_eq!(next.message, Some(msg(3)));
        assert_eq!(next.wake_abandoned, Some(1));
        assert_eq!(x.reply(2, msg(9)), Ok(3));
    }

    #[test]
    fn a_refused_receive_keeps_the_debt() {
        let (mut x, mut e) = new();
        let mut closed = Ep::new(1);
        let _ = closed.close().unwrap();
        let _ = x.send(&mut e, 1, msg(5), true).unwrap();
        let _ = x.receive(&mut e, 2).unwrap();
        assert_eq!(x.receive(&mut closed, 2), Err(EndpointError::Closed));
        assert_eq!(x.reply(2, msg(9)), Ok(1));
    }

    #[test]
    fn a_server_can_call_another_before_it_answers() {
        let (mut x, mut front) = new();
        let mut back = Ep::new(1);
        let _ = x.send(&mut front, 1, msg(5), true).unwrap();
        let _ = x.receive(&mut front, 2).unwrap();
        assert_eq!(x.send(&mut back, 2, msg(6), true), Ok(BLOCK));
        let _ = x.receive(&mut back, 3).unwrap();
        assert_eq!(x.reply(3, msg(7)), Ok(2));
        assert_eq!(x.finish(2), got(7));
        assert_eq!(x.reply(2, msg(8)), Ok(1), "its own debt is intact");
        assert_eq!(x.finish(1), got(8));
    }

    #[test]
    fn closing_ends_every_queued_wait() {
        for role in 0..3 {
            let (mut x, mut e) = new();
            let blocked = match role {
                0 => x.receive(&mut e, 1) == Ok(QUIET),
                1 => x.send(&mut e, 1, msg(5), false) == Ok(BLOCK),
                _ => x.send(&mut e, 1, msg(5), true) == Ok(BLOCK),
            };
            assert!(blocked);
            for task in e.close().unwrap().iter() {
                x.endpoint_closed(task);
            }
            assert_eq!(x.finish(1), Some(Outcome::Closed), "role {role}");
        }
    }

    #[test]
    fn closing_does_not_cancel_a_received_call() {
        let (mut x, mut e) = new();
        let _ = x.send(&mut e, 1, msg(5), true).unwrap();
        let _ = x.receive(&mut e, 2).unwrap();
        assert!(e.close().unwrap().is_empty());
        assert_eq!(x.finish(1), None);
        assert_eq!(x.reply(2, msg(9)), Ok(1));
    }

    #[test]
    fn a_task_that_ends_lets_its_caller_go() {
        let (mut x, mut e) = new();
        assert_eq!(x.release(2), None, "nothing owed");
        let _ = x.send(&mut e, 1, msg(5), true).unwrap();
        let _ = x.receive(&mut e, 2).unwrap();
        assert_eq!(x.release(2), Some(1));
        assert_eq!(x.finish(1), Some(Outcome::Closed));
        assert_eq!(x.release(2), None);
    }

    #[test]
    fn errors_change_nothing() {
        let (mut x, mut e) = new();
        let _ = e.close().unwrap();
        assert_eq!(x.send(&mut e, 1, msg(5), true), Err(EndpointError::Closed));
        assert_eq!(x.receive(&mut e, 1), Err(EndpointError::Closed));
        assert_eq!(x.release(1), None, "still idle");
    }

    #[test]
    #[should_panic(expected = "still waiting")]
    fn a_waiting_task_cannot_start_another_exchange() {
        let (mut x, mut e) = new();
        let _ = x.receive(&mut e, 1);
        let _ = x.send(&mut Ep::new(1), 1, msg(5), false);
    }
}
