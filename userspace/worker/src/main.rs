//! Works together with init: every step needs an answer from it, so the two
//! take turns.

#![no_std]
#![no_main]

use ferrous_userspace::service::{CallError, Client, Failure, Request, VERSION};
use ferrous_userspace::syscall::{self, Accept, Result};
use ferrous_userspace::{entry, log, set_panic_log, Rights, SyscallError, BOOTSTRAP};

entry!(main);

/// How many times to add.
const ROUNDS: u64 = 5;

fn main() -> i32 {
    match work() {
        Ok(()) => 0,
        Err(error) => error as i32,
    }
}

fn work() -> Result<()> {
    // Without asking, a program can do nothing: not log, and not receive.
    assert_eq!(syscall::log(BOOTSTRAP, "no"), Err(SyscallError::Access));
    let received = syscall::receive(BOOTSTRAP, Accept::NOTHING);
    assert_eq!(received.map(|_| ()), Err(SyscallError::Access));

    let log = init::request_log()?;
    set_panic_log(log);
    // Nor can it pass on what it got, or get what init does not offer.
    let passed_on = syscall::cap_derive(log, Rights::WRITE | Rights::GRANT);
    assert_eq!(passed_on, Err(SyscallError::Access));
    let unknown = init::call(u64::MAX, [0; 2], Accept::CAPS);
    assert_eq!(unknown.map(|_| ()), Err(SyscallError::Access));

    // Init is a service like any other.
    let client = Client::new(BOOTSTRAP, None);
    assert_eq!(client.ask(&Request::Ping), Ok([VERSION, 0, 0, 0, 0, 0]));
    let refused = Err(CallError::Failed(Failure::NotAllowed));
    assert_eq!(client.ask(&Request::ShutDown), refused);

    let mut sum = 0;
    for n in 1..=ROUNDS {
        sum = init::add(sum, n)?;
        syscall::yield_now();
    }
    log!(log, "worker: init says that 1 to {ROUNDS} add up to {sum}");
    assert_eq!(sum, ROUNDS * (ROUNDS + 1) / 2);
    init::leaving()
}
