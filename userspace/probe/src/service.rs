//! A service, its client, and waiting with a limit.

use core::time::Duration;

use ferrous_userspace::service::{done, Client, Failure, Request, Sender, Service};
use ferrous_userspace::syscall::{self, Accept, Handle};
use ferrous_userspace::{service, Message, SyscallError, BOOTSTRAP, MAX_MESSAGE_WORDS};

use crate::orders;

#[derive(Default)]
struct Counter {
    bytes: u64,
    sum: u64,
    interrupts: u64,
}

impl Service for Counter {
    fn interrupt(&mut self, _which: u8) {
        self.interrupts += 1;
    }

    fn write(&mut self, bytes: &[u8]) -> Result<usize, Failure> {
        self.bytes += bytes.len() as u64;
        self.sum += bytes.iter().map(|byte| u64::from(*byte)).sum::<u64>();
        Ok(bytes.len())
    }

    fn private(
        &mut self,
        sender: Sender,
        label: u64,
        words: &[u64; MAX_MESSAGE_WORDS],
    ) -> Result<Message, Failure> {
        match label {
            orders::DOUBLE => Ok(done(&[words[0].wrapping_mul(2), sender.badge()])),
            orders::COUNT => Ok(done(&[self.bytes, self.sum, self.interrupts])),
            orders::HANG => {
                let _ = syscall::call_endpoint(BOOTSTRAP, &Message::default(), Accept::NOTHING);
                Ok(done(&[]))
            }
            _ => Err(Failure::UnknownRequest),
        }
    }
}

pub fn serve(order: &Message) -> i32 {
    let inbox = Handle::from_raw(order.caps[0]);
    let served = service::announce().and_then(|()| service::serve(inbox, &mut Counter::default()));
    served.map_or_else(|error| error as i32, |()| 0)
}

pub fn be_a_client(order: &Message) -> i32 {
    let [rounds, first_number, badge, ..] = order.words;
    let client = Client::new(Handle::from_raw(order.caps[0]), None);
    let mut wrong = 0;
    for n in 0..rounds {
        // Different for each round, and for each client.
        let number = first_number + n;
        let mut words = [0; MAX_MESSAGE_WORDS];
        words[0] = number;
        let answer = client.ask(&Request::Private {
            label: orders::DOUBLE,
            words,
        });
        let is_right = matches!(answer, Ok([double, who, ..])
            if double == 2 * number && who == badge);
        let written = client.write_all(&[1; 100]);
        wrong += i32::from(!is_right) + i32::from(written.is_err());
    }
    wrong
}

pub fn be_impatient(order: &Message) -> i32 {
    const NOT_AT_ALL: Option<Duration> = Some(Duration::ZERO);
    const A_LITTLE: Option<Duration> = Some(Duration::from_millis(20));
    let late = Err(SyscallError::TimedOut);
    let endpoint = Handle::from_raw(order.caps[0]);
    let message = Message::default();
    for timeout in [NOT_AT_ALL, A_LITTLE] {
        let received = syscall::receive_within(endpoint, Accept::NOTHING, timeout);
        if received.map(drop) != late {
            return 1;
        }
        if syscall::send_within(endpoint, &message, timeout) != late {
            return 2;
        }
        let answer = syscall::call_within(endpoint, &message, Accept::NOTHING, timeout);
        if answer.map(drop) != late {
            return 3;
        }
    }
    0
}
