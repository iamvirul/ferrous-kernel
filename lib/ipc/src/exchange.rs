//! [`Exchange`]: messages in transit and what each waiting task is owed
//! (ADR-0013 §2, §3).

use core::mem;

use crate::{Action, Endpoint, EndpointError};

/// Why a wait ended without a message or an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The endpoint closed, or the server gave up a call without answering.
    Closed,
    /// The capability the task was waiting with was revoked (ADR-0015 §6).
    Revoked,
    /// It took longer than the task wanted to wait (ADR-0019 §1).
    TimedOut,
}

/// How a wait ended.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "ignoring this loses what the message carries"]
pub enum Outcome<T> {
    /// A plain send: a receiver took the message.
    Sent,
    /// A receive or a call: the message or the reply.
    Message(T),
    /// A send or a call nobody received: the sender has its message back.
    Unsent(T, Ended),
    /// A receive, or a call that *was* received, that got nothing.
    Ended(Ended),
}

/// One task's part in an exchange.
#[derive(Debug)]
enum Slot<T> {
    /// Not waiting.
    Idle,
    /// Queued on an endpoint with a message to hand over.
    Sending { message: T, wants_reply: bool },
    /// Queued on an endpoint for a message.
    Receiving,
    /// Its call was received; waiting for the answer.
    AwaitingReply,
    /// Woken, or about to be: how the wait ended.
    Done(Outcome<T>),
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
#[derive(Debug, PartialEq, Eq)]
#[must_use = "ignoring this strands a task"]
pub struct Received<T> {
    /// The message, if a sender was waiting. Otherwise block the caller.
    pub message: Option<T>,
    /// Wake this task: its message was taken.
    pub wake_sender: Option<u16>,
    /// Wake this task: the receiver owed it a reply and moved on.
    pub wake_abandoned: Option<u16>,
}

/// The message slots and reply debts of up to `N` tasks, by task number.
///
/// `T` is a message with everything it carries. It is moved, never copied:
/// it is with the sender, in one slot, or with the receiver, and one that is
/// not received goes back to its sender. A type that is not `Copy` can
/// therefore hold resources (ADR-0015 §3).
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
pub struct Exchange<T, const N: usize> {
    slots: [Slot<T>; N],
    /// The caller each task must answer, if any.
    owes: [Option<u16>; N],
}

impl<T, const N: usize> Exchange<T, N> {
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
    /// See [`EndpointError`]; nothing changes, and `message` comes back.
    ///
    /// # Panics
    ///
    /// If `task` is out of range or already waiting (a kernel bug).
    pub fn send<const M: usize>(
        &mut self,
        endpoint: &mut Endpoint<u16, M>,
        task: u16,
        message: T,
        wants_reply: bool,
    ) -> Result<Sent, (EndpointError, T)> {
        self.assert_idle(task);
        let action = match endpoint.send(task) {
            Ok(action) => action,
            Err(error) => return Err((error, message)),
        };
        match action {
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
                let slot = self.slot(receiver);
                assert!(matches!(slot, Slot::Receiving), "queued receiver");
                *slot = Slot::Done(Outcome::Message(message));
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
    /// caller is let go with [`Ended::Closed`].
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
    ) -> Result<Received<T>, EndpointError> {
        self.assert_idle(task);
        let action = endpoint.receive(task)?;
        let wake_abandoned = self.abandon(task);
        let (message, wake_sender) = match action {
            Action::Block => {
                *self.slot(task) = Slot::Receiving;
                (None, None)
            }
            Action::Match(sender) => {
                let sent = Slot::Done(Outcome::Sent);
                let Slot::Sending {
                    message,
                    wants_reply,
                } = mem::replace(self.slot(sender), sent)
                else {
                    panic!("task {sender} was queued to send without a message");
                };
                if wants_reply {
                    self.owe(task, sender);
                    (Some(message), None)
                } else {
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

    /// The kernel has a message of its own for `endpoint`. Returns the receiver
    /// to wake, which has it now.
    ///
    /// # Errors
    ///
    /// `message`, if no task is waiting to receive.
    pub fn notify<const M: usize>(
        &mut self,
        endpoint: &mut Endpoint<u16, M>,
        message: T,
    ) -> Result<u16, T> {
        let Some(receiver) = endpoint.take_receiver() else {
            return Err(message);
        };
        let slot = self.slot(receiver);
        assert!(matches!(slot, Slot::Receiving), "queued receiver");
        *slot = Slot::Done(Outcome::Message(message));
        Ok(receiver)
    }

    /// `task` answers the call it received last. Returns the caller to wake.
    ///
    /// # Errors
    ///
    /// `message`, if it owes no answer.
    pub fn reply(&mut self, task: u16, message: T) -> Result<u16, T> {
        let Some(caller) = self.owes[usize::from(task)].take() else {
            return Err(message);
        };
        self.complete(caller, Outcome::Message(message));
        Ok(caller)
    }

    /// `task` has been taken off the queue of its endpoint for `reason`. A
    /// sender gets its message back. The kernel then wakes it.
    ///
    /// # Panics
    ///
    /// If it was not queued (a kernel bug).
    pub fn end_wait(&mut self, task: u16, reason: Ended) {
        let slot = self.slot(task);
        let outcome = match mem::replace(slot, Slot::Idle) {
            Slot::Sending { message, .. } => Outcome::Unsent(message, reason),
            Slot::Receiving => Outcome::Ended(reason),
            _ => panic!("task {task} was not queued"),
        };
        *slot = Slot::Done(outcome);
    }

    /// `task` has waited long enough for an answer: it gets
    /// [`Ended::TimedOut`], and whoever owes it owes nothing any more. Returns
    /// `false` if it does not wait for one. (If its message was not received yet,
    /// see [`end_wait`](Self::end_wait).)
    pub fn stop_awaiting(&mut self, task: u16) -> bool {
        if !matches!(self.slot(task), Slot::AwaitingReply) {
            return false;
        }
        let debt = self.owes.iter_mut().find(|owed| **owed == Some(task));
        *debt.expect("somebody owes an awaited reply") = None;
        self.complete(task, Outcome::Ended(Ended::TimedOut));
        true
    }

    /// `task` is running, and about to end or to take a message that no task
    /// sent. Returns the caller to wake, if it still owed one a reply.
    pub fn release(&mut self, task: u16) -> Option<u16> {
        self.assert_idle(task);
        self.abandon(task)
    }

    /// How `task`'s wait ended, once: it is idle afterwards. `None` if
    /// nothing has ended it.
    pub fn finish(&mut self, task: u16) -> Option<Outcome<T>> {
        let slot = self.slot(task);
        if !matches!(slot, Slot::Done(_)) {
            return None;
        }
        match mem::replace(slot, Slot::Idle) {
            Slot::Done(outcome) => Some(outcome),
            _ => None,
        }
    }

    fn slot(&mut self, task: u16) -> &mut Slot<T> {
        &mut self.slots[usize::from(task)]
    }

    fn assert_idle(&mut self, task: u16) {
        let is_idle = matches!(self.slot(task), Slot::Idle);
        assert!(is_idle, "task {task} is still waiting");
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
        self.complete(caller, Outcome::Ended(Ended::Closed));
        Some(caller)
    }

    fn complete(&mut self, caller: u16, outcome: Outcome<T>) {
        let slot = self.slot(caller);
        assert!(
            matches!(slot, Slot::AwaitingReply),
            "an owed task awaits its reply"
        );
        *slot = Slot::Done(outcome);
    }
}

impl<T, const N: usize> Default for Exchange<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::{Ended, Exchange, Outcome, Received, Sent};
    use crate::{Endpoint, EndpointError, Message};

    type Ep = Endpoint<u16, 8>;
    type Ex = Exchange<Message, 8>;

    const BLOCK: Sent = Sent {
        wake: None,
        block: true,
    };
    const QUIET: Received<Message> = Received {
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

    const CLOSED: Option<Outcome<Message>> = Some(Outcome::Ended(Ended::Closed));

    fn got(label: u64) -> Option<Outcome<Message>> {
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
            assert_eq!(x.reply(2, msg(9)), Err(msg(9)), "the right is used up");
        }
    }

    #[test]
    fn a_plain_send_earns_no_reply() {
        let (mut x, mut e) = new();
        let _ = x.send(&mut e, 1, msg(5), false).unwrap();
        let _ = x.receive(&mut e, 2).unwrap();
        assert_eq!(x.reply(2, msg(9)), Err(msg(9)));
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
        assert_eq!(x.finish(1), CLOSED);
        assert_eq!(x.reply(2, msg(9)), Err(msg(9)), "too late to answer");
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
    fn a_wait_that_is_ended_says_why_and_returns_the_message() {
        for reason in [Ended::Closed, Ended::Revoked] {
            for (sends, wants_reply) in [(false, false), (true, false), (true, true)] {
                let (mut x, mut e) = new();
                let expected = if sends {
                    assert_eq!(x.send(&mut e, 1, msg(5), wants_reply), Ok(BLOCK));
                    Outcome::Unsent(msg(5), reason)
                } else {
                    assert_eq!(x.receive(&mut e, 1), Ok(QUIET));
                    Outcome::Ended(reason)
                };
                assert!(e.cancel(1));
                x.end_wait(1, reason);
                assert_eq!(x.finish(1), Some(expected));
                assert_eq!(x.release(1), None, "idle again");
            }
        }
    }

    #[test]
    fn ending_one_wait_leaves_the_next_in_line() {
        let (mut x, mut e) = new();
        for task in [1, 3] {
            assert_eq!(x.send(&mut e, task, msg(task.into()), true), Ok(BLOCK));
        }
        assert!(e.cancel(1));
        x.end_wait(1, Ended::Revoked);
        assert_eq!(x.receive(&mut e, 2).unwrap().message, Some(msg(3)));
        assert_eq!(x.reply(2, msg(9)), Ok(3));
    }

    #[test]
    #[should_panic(expected = "was not queued")]
    fn a_received_call_cannot_be_ended_as_if_it_were_queued() {
        let (mut x, mut e) = new();
        let _ = x.send(&mut e, 1, msg(5), true).unwrap();
        let _ = x.receive(&mut e, 2).unwrap();
        x.end_wait(1, Ended::Revoked);
    }

    /// Whatever happens to a message, there is exactly one of it, and none
    /// is left behind in the exchange.
    #[test]
    fn what_a_message_carries_has_one_holder() {
        let mut x = Exchange::<Rc<()>, 8>::new();
        let mut e = Ep::new(1);
        let cargo = Rc::new(());
        let count = || Rc::strong_count(&cargo) - 1;

        let _ = x.send(&mut e, 1, cargo.clone(), true).unwrap();
        assert_eq!(count(), 1, "queued");
        let received = x.receive(&mut e, 2).unwrap().message;
        assert_eq!(count(), 1, "received");
        assert_eq!(x.reply(2, received.unwrap()), Ok(1));
        assert_eq!(count(), 1, "in the answer");
        drop(x.finish(1));
        assert_eq!(count(), 0);

        drop(x.reply(2, cargo.clone()).unwrap_err());
        let _ = x.send(&mut e, 1, cargo.clone(), false).unwrap();
        assert!(e.cancel(1));
        x.end_wait(1, Ended::Closed);
        drop(x.finish(1));
        let _ = e.close().unwrap();
        drop(x.send(&mut e, 1, cargo.clone(), false).unwrap_err());
        assert_eq!(count(), 0, "every failure gave it back");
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
        assert_eq!(x.finish(1), CLOSED);
        assert_eq!(x.release(2), None);
    }

    #[test]
    fn errors_change_nothing() {
        let (mut x, mut e) = new();
        let _ = e.close().unwrap();
        let refused = x.send(&mut e, 1, msg(5), true);
        assert_eq!(refused, Err((EndpointError::Closed, msg(5))));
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

    #[test]
    fn the_kernels_own_message_reaches_a_waiting_receiver_or_comes_back() {
        let (mut x, mut e) = new();
        assert_eq!(x.notify(&mut e, msg(7)), Err(msg(7)), "nobody is there");

        // Senders are waiting, which are no receivers.
        let _ = x.send(&mut e, 1, msg(5), false).unwrap();
        assert_eq!(x.notify(&mut e, msg(7)), Err(msg(7)));
        assert_eq!(e.waiting(), 1, "it still waits");
        assert_eq!(x.receive(&mut e, 2).unwrap().message, Some(msg(5)));

        for receiver in [2, 3] {
            let _ = x.receive(&mut e, receiver).unwrap();
        }
        assert_eq!(x.notify(&mut e, msg(7)), Ok(2), "the first in line");
        assert_eq!(x.finish(2), Some(Outcome::Message(msg(7))));
        assert_eq!(x.release(2), None, "and owes nobody an answer");
        assert_eq!(x.finish(3), None, "the other one still waits");
        assert_eq!(x.notify(&mut e, msg(8)), Ok(3));
        assert_eq!(x.notify(&mut e, msg(9)), Err(msg(9)));

        let _ = x.receive(&mut e, 4).unwrap();
        assert_eq!(e.close().unwrap().len(), 1);
        assert_eq!(x.notify(&mut e, msg(7)), Err(msg(7)), "closed");
    }

    #[test]
    fn a_caller_that_stops_waiting_is_owed_nothing() {
        let (mut x, mut e) = new();
        assert!(!x.stop_awaiting(1), "idle");
        let _ = x.send(&mut e, 1, msg(5), true).unwrap();
        assert!(!x.stop_awaiting(1), "not received yet");
        let _ = x.receive(&mut e, 2).unwrap();
        // Another pair, which must not be confused with this one.
        let _ = x.send(&mut e, 3, msg(6), true).unwrap();
        let _ = x.receive(&mut e, 4).unwrap();

        assert!(x.stop_awaiting(3));
        assert!(!x.stop_awaiting(3), "its wait has ended");
        assert_eq!(x.finish(3), Some(Outcome::Ended(Ended::TimedOut)));
        assert_eq!(x.reply(4, msg(9)), Err(msg(9)), "too late");
        assert_eq!(x.reply(2, msg(8)), Ok(1), "the others go on");

        // It can call the same server again.
        let _ = x.send(&mut e, 3, msg(7), true).unwrap();
        let _ = x.receive(&mut e, 4).unwrap();
        assert_eq!(x.reply(4, msg(9)), Ok(3));
        assert!(!x.stop_awaiting(3), "answered in time");
        assert_eq!(x.finish(3), Some(Outcome::Message(msg(9))));
    }
}
