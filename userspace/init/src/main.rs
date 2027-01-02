//! Init: the first program (ADR-0003 §6).
//!
//! It holds the authority to allocate memory, to create endpoints and to write
//! to the log. It starts the other programs, hands out what they ask for, and
//! collects them when they end. When none is left, it exits, which shuts the
//! system down.

#![no_std]
#![no_main]

use ferrous_syscall::{INIT_ENDPOINTS_HANDLE, INIT_FRAMES_HANDLE, INIT_LOG_HANDLE};
use ferrous_userspace::service::{done, Failure, Request, VERSION};
use ferrous_userspace::syscall::{self, Accept, Result};
use ferrous_userspace::{entry, log, set_panic_log, ExitStatus, Handle, Message, Rights};
use init::request;

entry!(main);

const FRAMES: Handle = Handle::from_raw(INIT_FRAMES_HANDLE);
const ENDPOINTS: Handle = Handle::from_raw(INIT_ENDPOINTS_HANDLE);
const LOG: Handle = Handle::from_raw(INIT_LOG_HANDLE);

/// Programs to start, and how each is expected to end. The kernel's build
/// script builds them first and passes the paths.
static PROGRAMS: [(&str, &[u8], ExitStatus); 2] = [
    (
        "worker",
        include_bytes!(env!("FERROUS_WORKER_ELF")),
        ExitStatus::Exited(0),
    ),
    (
        "crasher",
        include_bytes!(env!("FERROUS_CRASHER_ELF")),
        ExitStatus::Crashed(14), // a page fault
    ),
];

/// Why the system does not shut down cleanly.
const COULD_NOT_START: i32 = 1;
const UNEXPECTED_END: i32 = 2;

/// A program that init has started and not collected.
#[derive(Clone, Copy)]
struct Child {
    process: Handle,
    /// Its way to init. Revoking it, when it has ended, reclaims the slot.
    endpoint: Handle,
}

fn main() -> i32 {
    set_panic_log(LOG);
    log!(LOG, "init: Ferrous is up, and this is its first program");
    syscall::yield_now();

    let mut children = [None; PROGRAMS.len()];
    let endpoint = match start_programs(&mut children) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            log!(LOG, "init: cannot start the system: {error:?}");
            return COULD_NOT_START;
        }
    };
    log!(LOG, "init: ready");

    let mut code = 0;
    while children.iter().any(Option::is_some) {
        let Ok(message) = syscall::receive(endpoint, Accept::NOTHING) else {
            continue; // one that could not be received is lost
        };
        // The badge says which program it was: its position, from 1.
        let sender = (message.badge as usize).wrapping_sub(1);
        if message.label == request::LEAVING {
            if !collect(&mut children, sender) {
                code = UNEXPECTED_END;
            }
        } else {
            // Fails for a plain message, which wants no answer.
            let _ = syscall::reply(&handle(&message));
        }
    }
    log!(LOG, "init: every program has ended; shutting down");
    code
}

/// Create the endpoint for requests, and start every program with its own way
/// to it.
fn start_programs(children: &mut [Option<Child>]) -> Result<Handle> {
    let requests = syscall::endpoint_create(ENDPOINTS)?;
    for (n, (child, (name, image, _))) in children.iter_mut().zip(PROGRAMS).enumerate() {
        let badge = n as u64 + 1;
        let endpoint =
            syscall::cap_derive_endpoint(requests, Rights::WRITE | Rights::GRANT, badge)?;
        let process = syscall::process_spawn(FRAMES, image, Some((endpoint, Rights::WRITE)))?;
        *child = Some(Child { process, endpoint });
        log!(LOG, "init: started {name}");
    }
    Ok(requests)
}

/// Carry out a request. Returns the answer.
fn handle(message: &Message) -> Message {
    let answer = match Request::from_message(message) {
        Ok(Request::Ping) => Ok(done(&[VERSION])),
        Ok(Request::ShutDown) => Err(Failure::NotAllowed),
        Ok(Request::Private { label, words }) => match label {
            request::LOG => Ok(Message {
                cap_count: 1,
                caps: [LOG.raw(), 0, 0, 0],
                cap_rights: [Rights::WRITE.bits() as u8, 0, 0, 0],
                ..done(&[])
            }),
            request::ADD => Ok(done(&[words[0].wrapping_add(words[1])])),
            _ => Err(Failure::UnknownRequest),
        },
        Ok(Request::Write(_)) => Err(Failure::UnknownRequest),
        Err(failure) => Err(failure),
    };
    answer.unwrap_or_else(Failure::to_message)
}

/// Program `n` has said that it is about to end. Wait for that and clean up.
/// Returns whether it ended as expected.
fn collect(children: &mut [Option<Child>], n: usize) -> bool {
    let Some(child) = children.get_mut(n).and_then(Option::take) else {
        return true; // it said so twice
    };
    let (name, _, expected) = PROGRAMS[n];
    let status = syscall::process_wait(child.process);
    match status {
        Ok(ExitStatus::Exited(code)) => log!(LOG, "init: {name} exited with code {code}"),
        Ok(ExitStatus::Crashed(vector)) => {
            log!(
                LOG,
                "init: {name} crashed (exception {vector}); the rest goes on"
            )
        }
        Err(error) => log!(LOG, "init: cannot wait for {name}: {error:?}"),
    }
    let _ = syscall::cap_revoke(child.endpoint);
    let _ = syscall::cap_remove(child.process);
    status == Ok(expected)
}
