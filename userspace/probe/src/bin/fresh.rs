//! Checks the state a program starts in, before any compiled code can change
//! it. Exits with 0 if it has a gift, 1 if it has none, and 2 or more if
//! something is wrong.

#![no_std]
#![no_main]

// Only for the panic handler.
use ferrous_userspace as _;

core::arch::global_asm!(
    ".global _start",
    "_start:",
    // Every general register is 0.
    "or rax, rbx",
    "or rax, rcx",
    "or rax, rdx",
    "or rax, rsi",
    "or rax, rdi",
    "or rax, rbp",
    "or rax, r8",
    "or rax, r9",
    "or rax, r10",
    "or rax, r11",
    "or rax, r12",
    "or rax, r13",
    "or rax, r14",
    "or rax, r15",
    "mov edi, 2",
    "jnz 9f",
    // The stack is as after a call from address 0.
    "cmp qword ptr [rsp], 0",
    "mov edi, 3",
    "jne 9f",
    "lea rax, [rsp + 8]",
    "test rax, 15",
    "mov edi, 4",
    "jnz 9f",
    // The stack is cleared down to its lowest byte: 64 KiB, less the 8 above.
    "lea rcx, [rsp - 65528]",
    "xor eax, eax",
    "5: or rax, [rcx]",
    "add rcx, 8",
    "cmp rcx, rsp",
    "jbe 5b",
    "test rax, rax",
    "mov edi, 5",
    "jnz 9f",
    // Slot 1 is itself: cap_info → Process, READ | CONTROL.
    "mov eax, 4",
    "mov edi, 0x10001",
    "syscall",
    "mov rcx, 0x100000011",
    "cmp rax, rcx",
    "mov edi, 6",
    "jne 9f",
    // Slot 3 is empty: one gift at most.
    "mov eax, 4",
    "mov edi, 0x10003",
    "syscall",
    "cmp rax, -9",
    "mov edi, 7",
    "jne 9f",
    // Slot 2 is the gift, if there is one.
    "mov eax, 4",
    "mov edi, 0x10002",
    "syscall",
    "xor edi, edi",
    "test rax, rax",
    "setl dil",
    "9: mov eax, 1",
    "syscall",
    "ud2",
);
