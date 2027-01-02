//! Does what its parent tells it to (see `orders.rs`), usually something bad.

#![no_std]
#![no_main]

mod orders;
mod service;

use core::arch::asm;

use ferrous_syscall::{decode_result, SyscallNumber};
use ferrous_userspace::syscall::{self, Accept, Handle};
use ferrous_userspace::{
    entry, port, set_panic_log, ExitStatus, Message, Rights, SyscallError, BOOTSTRAP,
};

entry!(main);

/// Exit code if the probe was told nothing it understands, or survived.
const CONFUSED: i32 = 99;
const EVERYTHING: Accept = Accept {
    buffer: true,
    caps: true,
};

fn main() -> i32 {
    let Ok(order) = syscall::call_endpoint(BOOTSTRAP, &Message::default(), EVERYTHING) else {
        return CONFUSED;
    };
    match order.label {
        orders::EXIT => {
            for _ in 0..3 {
                syscall::yield_now();
            }
            order.words[0] as i32
        }
        orders::PANIC => {
            set_panic_log(Handle::from_raw(order.caps[0]));
            panic!("as ordered, with code {}", order.words[0]);
        }
        orders::SET_FLAGS => set_flags(),
        orders::HOARD => hoard(&order),
        orders::START_ANOTHER => start_another(&order),
        orders::DRIVE => drive(),
        orders::SERVE => service::serve(&order),
        orders::BE_A_CLIENT => service::be_a_client(&order),
        orders::BE_IMPATIENT => service::be_impatient(&order),
        _ => {
            crash(&order);
            CONFUSED
        }
    }
}

/// DF would make the kernel copy backwards. NT would make the next `iretq`
/// fault, which is another task's that the timer interrupted: the parent keeps
/// the CPU busy, so that there is one when this program yields.
fn set_flags() -> i32 {
    const SEND: u64 = SyscallNumber::IpcSend as u64;
    const REPLY: u64 = SyscallNumber::IpcReply as u64;
    // One message that must be refused and one that must not be, so that
    // neither garbage nor zeroes in place of them give the right answers.
    let bad = Message {
        badge: 1, // not for programs to set
        ..Message::default()
    };
    let good = Message {
        label: u64::MAX,
        word_count: 6,
        words: [u64::MAX; 6],
        ..Message::default()
    };
    for _ in 0..5 {
        let refused = with_flags(SEND, BOOTSTRAP.raw(), &bad);
        // Accepted, but there is no call to answer.
        let accepted = with_flags(REPLY, core::ptr::from_ref(&good) as u64, &good);
        if refused != Err(SyscallError::Invalid) || accepted != Err(SyscallError::NoProcess) {
            return 1;
        }
    }
    0
}

/// Make a system call and then yield, both with NT, AC and DF set. (Ring 3
/// cannot change IF and IOPL.)
///
/// QEMU's emulator clears DF on `syscall` whatever the kernel asks for, so
/// that this fails without the kernel clearing it shows on hardware only.
fn with_flags(number: u64, first: u64, second: &Message) -> syscall::Result<u64> {
    const FLAGS: i32 = 1 << 14 | 1 << 18 | 1 << 10;
    let result: u64;
    // SAFETY: `number` is `send` or `reply`, and 2 is `yield`. They write to no
    // memory of this program. The kernel gives the flags back as they were,
    // so they are cleared before any compiled code runs.
    unsafe {
        asm!(
            "pushfq",
            "or qword ptr [rsp], {set}",
            "popfq",
            "syscall",
            "mov r8, rax",
            "mov eax, 2",
            "syscall",
            "pushfq",
            "and qword ptr [rsp], {clear}",
            "popfq",
            set = const FLAGS,
            clear = const !FLAGS,
            inout("rax") number => _,
            in("rdi") first,
            in("rsi") second,
            in("rdx") 0_u64, // no flags for `send`
            out("r8") result,
            out("rcx") _, out("r11") _,
        );
    }
    decode_result(result)
}

fn hoard(order: &Message) -> i32 {
    let [factory, frames] = [order.caps[0], order.caps[1]].map(Handle::from_raw);
    let attempt = || {
        let endpoint = syscall::endpoint_create(factory)?;
        syscall::endpoint_create(factory)?;
        syscall::buffer_create(frames, 65536)?;
        for _ in 0..20 {
            syscall::cap_derive(endpoint, Rights::WRITE)?;
        }
        let mut offer = Message {
            cap_count: 1,
            ..Message::default()
        };
        offer.caps[0] = endpoint.raw();
        offer.cap_rights[0] = Rights::WRITE.bits() as u8;
        syscall::send(BOOTSTRAP, &offer)?;
        syscall::receive(endpoint, Accept::NOTHING)
    };
    match attempt() {
        Ok(_) => crash(&Message {
            label: orders::READ_NULL,
            ..Message::default()
        }),
        Err(error) => return error as i32,
    }
    CONFUSED
}

/// A driver that does one thing at a time, as it is told.
fn drive() -> i32 {
    let mut report = Message {
        word_count: 2,
        ..Message::default()
    };
    let [mut interrupt, mut inbox] = [Handle::from_raw(0); 2];
    loop {
        let Ok(order) = syscall::call_endpoint(BOOTSTRAP, &report, EVERYTHING) else {
            return CONFUSED;
        };
        let [first, second, third, ..] = order.words;
        let handle = Handle::from_raw(match order.cap_count {
            0 => first,
            _ => order.caps[0],
        });
        // SAFETY: the parent tells only to touch what it gave, or what the CPU
        // must refuse.
        let result = unsafe {
            match order.label {
                orders::ATTACH => syscall::io_attach(handle),
                orders::REMOVE => syscall::cap_remove(handle).map(|()| 0),
                orders::REVOKE => syscall::cap_revoke(handle),
                orders::WRITE_PORT => {
                    port::write(first as u16, second as u8);
                    Ok(0)
                }
                orders::READ_PORT => Ok(port::read(first as u16).into()),
                orders::WRITE_MEMORY => {
                    (first as *mut u32).write_volatile(second as u32);
                    Ok(0)
                }
                orders::READ_MEMORY => Ok((first as *const u32).read_volatile().into()),
                orders::EXECUTE => {
                    asm!("call {}", in(reg) first, clobber_abi("sysv64"));
                    Ok(0)
                }
                orders::BIND => {
                    let [bound, notify, receive, _] = order.caps.map(Handle::from_raw);
                    (interrupt, inbox) = (bound, receive);
                    syscall::interrupt_bind(bound, notify).map(|()| 0)
                }
                orders::AWAIT => syscall::receive(inbox, Accept::NOTHING).map(|m| m.badge),
                orders::ACKNOWLEDGE => syscall::interrupt_acknowledge(interrupt).map(|()| 0),
                orders::TAKE_TURNS => return take_turns(&order),
                orders::EXIT => return first as i32,
                _ => return CONFUSED,
            }
        };
        if matches!(order.label, orders::ATTACH | orders::REMOVE) {
            // SAFETY: as above.
            unsafe {
                if second != 0 {
                    port::read(second as u16);
                }
                if third != 0 {
                    (third as *const u32).read_volatile();
                }
            }
        }
        report.words[0] = result.map_or_else(|error| error as u64, |_| 0);
        report.words[1] = result.unwrap_or(0);
    }
}

fn take_turns(order: &Message) -> i32 {
    let [scratch, rounds, read_back, forbidden, ..] = order.words;
    let mut wrong = 0;
    for round in 0..rounds {
        // Different from what the other values are, and never 0 or 0xFF.
        let value = 0x40 | (round as u8 & 0x3F);
        // SAFETY: the parent chose a port that does nothing with what is
        // written to it.
        unsafe { port::write(scratch as u16, value) };
        syscall::yield_now();
        // SAFETY: as above.
        if read_back != 0 && unsafe { port::read(scratch as u16) } != value {
            wrong += 1;
        }
    }
    if forbidden != 0 {
        // SAFETY: the CPU must refuse.
        unsafe { port::read(forbidden as u16) };
    }
    wrong
}

/// Returns only if nothing bad happened.
fn crash(order: &Message) {
    let word = order.words[0];
    // SAFETY: none. Each of these is meant to end the program.
    unsafe {
        match order.label {
            orders::READ_NULL => asm!("mov al, [{}]", in(reg) 0_u64, out("al") _),
            orders::READ_AT => asm!("mov al, [{}]", in(reg) word, out("al") _),
            orders::WRITE_CODE => {
                let code = main as fn() -> i32 as usize;
                asm!("mov byte ptr [{}], 0", in(reg) code);
            }
            orders::OVERFLOW_STACK => asm!("2: push rax", "jmp 2b"),
            orders::HALT => asm!("hlt"),
            orders::UNDEFINED => asm!("ud2"),
            orders::DIVIDE => asm!(
                "div {0:e}",
                in(reg) 0_u32,
                inout("eax") 1_u32 => _, inout("edx") 0_u32 => _,
            ),
            orders::TRAP => asm!("pushfq", "or qword ptr [rsp], 0x100", "popfq", "nop"),
            orders::LOSE_STACK => asm!(
                "mov rsp, {}", "push rax",
                in(reg) 0x8000_0000_0000_0000_u64,
            ),
            _ => {}
        }
    }
}

fn start_another(order: &Message) -> i32 {
    let frames = Handle::from_raw(order.caps[0]);
    let buffer = Handle::from_raw(order.buffer.handle);
    let Ok(address) = syscall::buffer_address(buffer) else {
        return 1;
    };
    // SAFETY: the buffer is this program's until it releases it, which it
    // never does, and nobody writes to it.
    let image =
        unsafe { core::slice::from_raw_parts(address as *const u8, order.buffer.len as usize) };

    // The image checks that it starts with exactly one capability, if it has
    // a gift, and exits with 0.
    let gift = Some((frames, Rights::WRITE));
    let Ok(child) = syscall::process_spawn(frames, image, gift) else {
        return 2;
    };
    if syscall::process_wait(child) != Ok(ExitStatus::Exited(0)) {
        return 3;
    }
    if syscall::process_wait(child) != Err(SyscallError::NoProcess) {
        return 4;
    }

    let myself = Handle::from_raw(0x1_0001);
    let no_gift = syscall::process_spawn(frames, image, None).and_then(syscall::process_wait);
    if no_gift != Ok(ExitStatus::Exited(1)) {
        return 5; // without a gift, it exits with 1
    }
    let refused = |result: syscall::Result<Handle>, error| result != Err(error);
    let spawn = syscall::process_spawn;
    if refused(spawn(myself, image, None), SyscallError::Access) {
        return 6; // not the authority to allocate memory
    }
    if refused(spawn(frames, &[], None), SyscallError::Invalid) {
        return 7;
    }
    if refused(
        spawn(frames, &image[1..], None),
        SyscallError::NotExecutable,
    ) {
        return 8;
    }
    if refused(
        spawn(frames, image, Some((myself, Rights::READ))),
        SyscallError::Access,
    ) {
        return 9; // it cannot be passed on
    }
    if refused(
        spawn(frames, image, Some((BOOTSTRAP, Rights::WRITE))),
        SyscallError::Access,
    ) {
        return 15; // nor can this program's own gift
    }
    let rights = Rights::WRITE | Rights::READ;
    if refused(
        spawn(frames, image, Some((frames, rights))),
        SyscallError::Access,
    ) {
        return 10; // more than this program has
    }
    let nothing = Handle::from_raw(0);
    if refused(
        spawn(frames, image, Some((nothing, Rights::READ))),
        SyscallError::Invalid,
    ) {
        return 11;
    }
    // Nothing is mapped there. With a good gift, which must not be lost; and
    // with one that may not be given, which is found out first.
    const UNMAPPED: u64 = 0x3000_0000_0000;
    if spawn_at(frames, UNMAPPED, frames) != Err(SyscallError::Fault) {
        return 12;
    }
    if spawn_at(frames, UNMAPPED, myself) != Err(SyscallError::Access) {
        return 16;
    }
    if syscall::process_wait(myself) != Err(SyscallError::Invalid) {
        return 13;
    }
    if syscall::process_wait(frames) != Err(SyscallError::Access) {
        return 14;
    }
    0
}

/// `process_spawn` with 64 bytes at `image`, which need not be memory, and a
/// gift with no rights. A slice could not even be made of such an address.
fn spawn_at(frames: Handle, image: u64, gift: Handle) -> syscall::Result<u64> {
    let result: u64;
    // SAFETY: `spawn` writes to no memory of this program, and it is the kernel
    // that decides whether `image` can be read.
    unsafe {
        asm!(
            "syscall",
            inout("rax") SyscallNumber::ProcessSpawn as u64 => result,
            in("rdi") frames.raw(),
            in("rsi") image,
            in("rdx") 64_u64,
            in("r10") gift.raw(),
            in("r8") 0_u64,
            out("rcx") _, out("r11") _,
        );
    }
    decode_result(result)
}
