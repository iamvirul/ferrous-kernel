#!/usr/bin/env bash
#
# verify-boot.sh — Automated boot verification for Ferrous Kernel
#
# Builds the bootloader, runs it in QEMU with a timeout, captures serial
# output, and checks that the expected boot strings are present. Exits 0
# on success, 1 on failure. Suitable for CI pipelines.
#
# Usage:
#   ./scripts/verify-boot.sh [--release] [--timeout <seconds>] [--memory <size>]
#
# Options:
#   --release        Build in release mode (default: debug)
#   --timeout <s>    Seconds to wait for boot output (default: 30)
#   --memory <size>  RAM of the virtual machine, as for QEMU -m (default: 256M).
#                    From about 3 GiB, RAM continues above 4 GiB.
#
# Expected output (any missing string = failure):
#   "=== Ferrous Kernel ==="
#   "kernel_entry: BootInfo validated"
#   "Kernel entered successfully!"
#   "Hello from Ferrous!"

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(dirname "$SCRIPT_DIR")"

# ---------------------------------------------------------------------------
# Defaults
# ---------------------------------------------------------------------------

BUILD_MODE="debug"
TIMEOUT=30
MEMORY="256M"

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------

while [[ $# -gt 0 ]]; do
    case "$1" in
        --release)
            BUILD_MODE="release"
            shift
            ;;
        --timeout)
            TIMEOUT="${2:?--timeout requires a value}"
            shift 2
            ;;
        --memory)
            MEMORY="${2:?--memory requires a value}"
            shift 2
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

pass() { echo -e "${GREEN}[PASS]${NC} $1"; }
fail() { echo -e "${RED}[FAIL]${NC} $1"; }
info() { echo -e "${GREEN}[INFO]${NC} $1"; }
warn() { echo -e "${YELLOW}[WARN]${NC} $1"; }

# ---------------------------------------------------------------------------
# Requirements check
# ---------------------------------------------------------------------------

check_requirements() {
    if ! command -v cargo &>/dev/null; then
        fail "cargo not found. Install Rust from https://rustup.rs/"
        exit 1
    fi

    if ! command -v qemu-system-x86_64 &>/dev/null; then
        fail "qemu-system-x86_64 not found. Install QEMU."
        exit 1
    fi

    OVMF_PATHS=(
        # honour caller-supplied override (e.g. from CI env)
        "${OVMF_CODE:-}"
        # macOS (Homebrew)
        "/opt/homebrew/share/qemu/edk2-x86_64-code.fd"
        "/usr/local/share/qemu/edk2-x86_64-code.fd"
        # Ubuntu / Debian
        "/usr/share/OVMF/OVMF_CODE.fd"
        "/usr/share/OVMF/OVMF_CODE_4M.fd"
        "/usr/share/ovmf/OVMF.fd"
        # Fedora / RHEL
        "/usr/share/edk2/ovmf/OVMF_CODE.fd"
        "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd"
        "/usr/share/edk2/x64/OVMF_CODE.fd"
    )

    OVMF_CODE=""
    for path in "${OVMF_PATHS[@]}"; do
        if [[ -n "$path" && -f "$path" ]]; then
            OVMF_CODE="$path"
            break
        fi
    done

    # Last resort: let find locate any OVMF_CODE*.fd under /usr/share
    if [[ -z "$OVMF_CODE" ]]; then
        OVMF_CODE=$(find /usr/share -name 'OVMF_CODE*.fd' 2>/dev/null | head -1)
    fi

    if [[ -z "$OVMF_CODE" ]]; then
        fail "OVMF UEFI firmware not found."
        fail "macOS: brew install qemu | Ubuntu: apt install ovmf | Fedora: dnf install edk2-ovmf"
        exit 1
    fi

    info "OVMF firmware: $OVMF_CODE"
}

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------

build() {
    info "Building bootloader (${BUILD_MODE})..."
    cd "$PROJECT_ROOT/boot"
    if [[ "$BUILD_MODE" == "release" ]]; then
        cargo build --release 2>&1
    else
        cargo build 2>&1
    fi
    cd "$PROJECT_ROOT"
}

# ---------------------------------------------------------------------------
# Boot disk
# ---------------------------------------------------------------------------

create_boot_disk() {
    BOOT_DISK="$PROJECT_ROOT/target/boot-disk"
    EFI_DIR="$BOOT_DISK/EFI/BOOT"
    mkdir -p "$EFI_DIR"

    BOOTLOADER="$PROJECT_ROOT/target/x86_64-unknown-uefi/${BUILD_MODE}/ferrous-boot.efi"
    if [[ ! -f "$BOOTLOADER" ]]; then
        fail "Bootloader binary not found at $BOOTLOADER"
        exit 1
    fi
    cp "$BOOTLOADER" "$EFI_DIR/BOOTX64.EFI"
}

# ---------------------------------------------------------------------------
# Verify
# ---------------------------------------------------------------------------

# Strings that must appear in serial output for the boot to be considered
# successful. Order does not matter — all must be present.
EXPECTED_STRINGS=(
    # Phase 1.1 — bare metal boot
    "=== Ferrous Kernel ==="
    "kernel_entry: BootInfo validated"
    "Kernel entered successfully!"
    "Hello from Ferrous!"

    # Phase 1.3.2 — physical frame allocator
    "Frame allocator initialised"
    "free /"

    # Phase 1.3.3 — virtual memory / page tables
    "CR3 loaded — kernel page tables active"
    "[OK] Kernel frame allocator has all usable RAM"
    "Higher-half alias verified"

    # Phase 1.3.4 — page table management
    "Page table management smoke test"
    "[OK] A) translate:"
    "[OK] B) map_4k at"
    "[OK] B) unmap_4k succeeded"
    "[OK] C) guard page translate -> None"

    # Phase 1.3.5 — heap allocator
    "Heap allocator smoke test"
    "[OK] 9.1) Vec<u64>: push/index/len verified"
    "[OK] 9.2) Box<u64>: alloc/deref verified"
    "[OK] 9.3) String: push_str/len/starts_with verified"

    # Phase 1.4.1 — logging framework
    "Logger: SerialLogger active (max_level=Debug)"
    "[ERROR] ferrous_boot: smoke: error level"
    "[WARN ] ferrous_boot: smoke: warn level"
    "[INFO ] ferrous_boot: smoke: info level"
    "[DEBUG] ferrous_boot: smoke: debug level"
    "[INFO ] ferrous_boot: heap:"

    # Phase 1.4.2 — panic handler with stack traces
    "Panic handler smoke test"
    "panic: handler installed (stack trace support enabled)"
    "[TRACE] Stack trace (RBP chain):"
    "Panic handler smoke test complete"

    # Phase 1.4.3 — assertion and debug macros
    "Assertion macro smoke test"
    "[OK] 12.1) kassert!(true) — no panic"
    "[OK] 12.3) kassert_eq!(equal) — no panic"
    "[OK] 12.5) kassert_ne!(unequal) — no panic"
    "[OK] 12.7) kdebug_assert! — no panic"
    "[OK] 12.8) kdebug_assert_eq! — no panic"
    "[OK] 12.9) kdebug_assert_ne! — no panic"
    "assertions: all macro smoke tests passed"
    "Assertion macro smoke test complete"

    # Phase 1.4.4 — serial console driver
    "Serial console driver smoke test (Phase 1.4.4)"
    "[OK] 13.1) BootSerialPort fmt::Write: value=42"
    "[OK] 13.2) try_read_byte(): None (no input)"
    "[OK] 13.3) data_available(): false (RX FIFO empty)"
    "serial_console: driver initialized (COM1, 115200/8N1)"
    "serial_console: fmt::Write verified"
    "serial_console: rx interface verified"
    "Serial console driver smoke test complete"

    # Phase 2.1.1 — task/process data structures
    "Task/process data structure smoke test (Phase 2.1.1)"
    "Task/process data structure smoke test complete"

    # Phase 2.1.2 — address space
    "Address space smoke test (Phase 2.1.2)"
    "Address space smoke test complete"

    # Phase 2.1.3 — ELF loader
    "ELF loader smoke test (Phase 2.1.3)"
    "ELF loader smoke test complete"

    # Phase 2.2.1 — run queue (runs before Step 17, which never returns)
    "Run queue smoke test (Phase 2.2.1)"
    "[OK] 19.1) IrqSpinLock: exclusive, IRQs masked while held, IF restored"
    "[OK] 19.1) IrqSpinLock: out-of-order release keeps IRQs masked until last guard"
    "[OK] 19.2) enqueue/dequeue: FIFO order preserved"
    "[OK] 19.3) remove: middle task removed, order of others kept"
    "[OK] 19.4) duplicate rejected; full at 256 tasks rejected"
    "[OK] 19.5) is_empty after drain"
    "[OK] Run queue smoke test complete"

    # Phase 2.2.3 — context switching (also before Step 17)
    "Context switch smoke test (Phase 2.2.3)"
    "[OK] 20.1) ping-pong: 9 switches alternated A/B, TSS.RSP0 and SYSCALL stack updated, no CR3 load on same root"
    "[OK] 20.2) callee-saved: rbx, rbp, r12-r15 preserved across switches (both directions)"
    "[OK] 20.3) CR3: each task saw its own address space; 4 root changes, 4 CR3 loads"
    "[OK] 20.4) x87/SSE: xmm0-15 (both lanes), MXCSR, x87 stack preserved both ways; new task starts clean"
    "[OK] 20.5) interrupt scopes balanced across all switches"
    "[OK] Context switch smoke test complete"

    # Phase 2.2.2 — round-robin scheduler (also before Step 17)
    "Scheduler smoke test (Phase 2.2.2)"
    "[OK] 21.1) round-robin: 3 tasks x 3 yields in strict FIFO order (ABCABCABC)"
    "[OK] 21.2) time slice: preempted after exactly 10 ticks; 20 ticks charged per task"
    "[OK] 21.3) idle: installed, never queued, and not needed before interrupts are live"
    "[OK] 21.4) wake errors typed; a lone yield performs no context switch"
    "parked (blocked) before interrupts are live"
    "[OK] Scheduler smoke test complete"

    # Phase 2.2.4 — timer interrupts; interrupts stay on from here onward
    "Timer interrupt smoke test (Phase 2.2.4)"
    "[OK] 22.0) kernel GDT/TSS + GS invariant loaded before enabling interrupts"
    "[OK] 22.1) PIC remapped to vectors 32-47; masks master=0xfe slave=0xff (only IRQ0 open)"
    "[OK] 22.2) timer ticking at 100 Hz (PIT divisor 11932)"
    "[OK] 22.3) hlt woken by the timer: 10 ticks elapsed while halted"
    "[OK] 22.4) real preemption: 2 non-yielding tasks preempted by the timer"
    "[OK] 22.5) per-task interrupt intent: a task parked pre-enable resumes with IF=1"
    "[OK] Timer interrupt smoke test complete"

    # Phase 2.2.5 — idle task and timed sleep (interrupts live)
    "Idle task smoke test (Phase 2.2.5)"
    "[OK] 23.4) idle task never queued"
    "[OK] Idle task smoke test complete"

    # Phase 2.3.1 — capability data structures (ADR-0005)
    "Capability data structure smoke test (Phase 2.3.1)"
    "[OK] 24.1) table built in place on the heap (256 slots, 12288 bytes); new process has 0 capabilities"
    "[OK] 24.2) insert/check round trip; wrong type and missing rights denied"
    "[OK] 24.3) null handle and slot 0 are inert"
    "[OK] 24.4) stale handle rejected after slot reuse (slot 1: generation 1 -> 2)"
    "[OK] 24.5) table full at 255 capabilities; reserved handle bits rejected; all denials counted"
    "[OK] Capability data structure smoke test complete"

    # Phase 2.3.2 — capability derivation, delegation and revocation (ADR-0010)
    "Capability derivation smoke test (Phase 2.3.2)"
    "[OK] 25.1) derive: same-table child with fewer rights; escalation denied"
    "[OK] 25.2) delegate: denied without GRANT; chain A -> B -> C built"
    "[OK] 25.3) revoke from the middle: B and C lose access, A keeps its capabilities"
    "[OK] 25.4) remove keeps delegated children; revoking the root reaches them (3 revoked)"
    "[OK] Capability derivation smoke test complete"

    # Phase 2.3.3 — capability syscalls and the process registry (ADR-0011)
    "Capability syscall smoke test (Phase 2.3.3)"
    "[OK] 26.1) registry: monotonic pids, lookup, unregister, no reuse"
    "[OK] 26.2) caller from the scheduler: kernel task has no capabilities; set_owner works"
    "[OK] 26.3) received quota: delegation 129 refused (EMFILE); target still derives; revoking reopens it"
    "[OK] 26.4) all 15 capability errors map to their errnos"
    "[OK] 26.5) handlers validate arguments; a revoked handle is EBADF for remove and delegate"
    "[OK] 26.6) node pool: 4096 derive-and-remove rounds leave it unchanged"
    "[OK] 26.7) a kernel task cannot use a registered process's live capability"
    "[OK] Capability syscall smoke test complete"

    # Phase 2.3.4 — initial capability space (ADR-0012). The manifest lines
    # are init's whole authority: a change here needs a reviewed manifest.
    "Initial capability space smoke test (Phase 2.3.4)"
    "[OK] 27.1) a failed creation registers nothing and releases its partial grants"
    "cap.manifest pid=pid(1) handle=0x10001 type=Process rights=0x11"
    "cap.manifest pid=pid(1) handle=0x10002 type=FrameAllocator rights=0xa"
    "cap.manifest pid=pid(1) handle=0x10003 type=EndpointFactory rights=0xa"
    "cap.manifest pid=pid(1) handle=0x10004 type=DebugLog rights=0xa"
    "cap.manifest pid=pid(1) handle=0x10005 type=Devices rights=0xa"
    "[OK] 27.2) init is pid 1 and holds exactly its 5 manifest capabilities"
    "[OK] 27.3) init is created once: a second is refused, even after removal"
    "[OK] 27.4) a child holds only itself, and cannot delegate it"
    "[OK] 27.5) sys_log: refused until delegated, not passed on without GRANT, revocable"
    "[OK] Initial capability space smoke test complete"

    # Phase 2.4.1 — IPC endpoints and channels (ADR-0006)
    "IPC endpoint smoke test (Phase 2.4.1)"
    "[OK] 28.1) creating an endpoint needs the factory; the creator gets every right"
    "[OK] 28.2) closing needs CONTROL; a stale capability is EPIPE after slot reuse"
    "[OK] 28.3) failed creations leave nothing: caller's table full, all 128 endpoints in use"
    "[OK] 28.4) closing one half of a channel wakes the tasks blocked on both"
    "[OK] 28.5) unregistering a process closes its endpoints and no others"
    "[OK] IPC endpoint smoke test complete"

    # Phase 2.4.2 — send, receive, call and reply (ADR-0013)
    "IPC exchange smoke test (Phase 2.4.2)"
    "[OK] 29.1) send and receive meet in either order; senders are served in order"
    "[OK] 29.2) call and reply, through a server that calls another"
    "[OK] 29.3) a server that moves on or ends lets its caller go"
    "[OK] 29.4) closing ends every queued wait, but not a call already received"
    "[OK] 29.5) 3000 calls from 3 clients: every reply belongs to its call"
    "[OK] 29.6) a preemption already pending cannot come between queueing and blocking"
    "[OK] IPC exchange smoke test complete"

    # Phase 2.4.3 — message buffers (ADR-0014)
    "Message buffer smoke test (Phase 2.4.3)"
    "[OK] 30.1) buffers are authorized, zeroed and guarded; their window is reserved"
    "[OK] 30.2) 64 KiB moved: same bytes and address, read-only, gone from the sender"
    "[OK] 30.3) a small copy leaves the sender its buffer, and needs live authority"
    "[OK] 30.4) closed, unwanted and undeliverable: no buffer and no frame is lost"
    "[OK] 30.5) a process's buffers and page tables are freed with it"
    "[OK] 30.6) unmapped memory is not reachable through a stale translation"
    "[OK] Message buffer smoke test complete"

    # Phase 2.4.4 — Capabilities in messages, badges, revocation (ADR-0015)
    "[OK] 31.1) badge identifies the client; revoking one leaves the other"
    "[OK] 31.2) only a receiver sets a badge, once; every copy keeps it"
    "[OK] 31.3) capabilities arrive with the rights asked for, and outlive the sender's"
    "[OK] 31.4) one capability that cannot be sent: nothing is sent, nothing is lost"
    "[OK] 31.5) a capability revoked on the way arrives, and is dead"
    "[OK] 31.6) unwanted, undeliverable and unsent: all or nothing, and nothing leaks"
    "[OK] 31.7) revoking ends waits, not received calls, and disturbs no one else"
    "[OK] IPC capability smoke test complete"

    # Phase 2.1.4 — Kernel / User Mode Transition
    "Kernel/user mode transition smoke test (Phase 2.1.4)"
    "[OK] 17.1) GDT + TSS loaded (DPL=3 segments active)"
    "[OK] 17.2) SYSCALL MSRs initialised"
    "[OK] 17.3) User code + stack pages mapped"

    # Phase 2.1.5 — System call interface. The ring-3 program checks every
    # syscall result itself and exits with code 0 only if all 90 checks
    # passed (a non-zero code names the failing check), so this line proves
    # the dispatcher, the error encoding, repeated SYSCALL/SYSRET, and
    # (checks 15-37, ADR-0011) the capability syscalls. It runs with init's
    # manifest, so checks 38-45 cover its initial capabilities and sys_log (ADR-0012), and
    # checks 46-53 creating and closing an endpoint (ADR-0006). In checks
    # 54-70 it talks to a server process, so it is switched out and resumed
    # in its own address space (ADR-0013). In checks 71-81 they exchange
    # message buffers (ADR-0014), and in checks 82-90 capabilities (ADR-0015).
    "System call interface smoke test (Phase 2.1.5)"
    "[OK] 18.1) Ring-3 syscall test program loaded"
    "sys_exit: process exited with code 0"
    # Logged after sys_exit by the task whose call the program left unanswered.
    "[OK] 18.3) sys_exit releases an unanswered caller, its endpoints and its buffers"

    # Phase 2.5.2 — Programs: start, end, crash, wait (ADR-0003)
    "[OK] 32.1) a program yields and exits, and its code is seen"
    "#PF: Page Fault at 0x"
    "accessing address 0x0"
    "crashed: #GP: General Protection Fault at 0x"
    "[OK] 32.2) 12 kinds of crash each end only the program that caused it"
    "[OK] 32.3) flags that a program sets do not reach the kernel"
    "[OK] 32.4) endpoints, buffers, capabilities and callers of a crashed program"
    "[OK] 32.5) task slots and kernel stacks are used again; 8 programs at once"
    "[OK] 32.6) programs start programs and wait for them; refused what they may not"
    "[OK] 32.7) a failed start leaves nothing: bad images, full tables, and out of memory at each of"
    "[OK] 32.8) a status is collected once, or by all who wait; orphans clean up"
    "[OK] Program smoke test complete"

    # Phase 3.1.1 — hardware access for drivers
    "[OK] 33.1) a part of ports or device memory is never more than the whole"
    "[OK] 33.2) no hardware without attaching it, and no attaching without the rights"
    "[OK] 33.3) a driver uses the port it attached, and none next to it"
    "[OK] 33.4) drivers that take turns have their own ports only"
    "[OK] 33.5) access to ports ends with the capability, at once"
    "[OK] 33.6) device memory: only the pages, only the rights, never code, until revoked"
    "[OK] 33.7) limits and a lack of memory leave nothing behind"
    "[OK] Driver hardware access smoke test complete"

    # Phase 3.1.2 — the device table. QEMU's q35 machine has all of these.
    "device: SerialPort ports=0x3f8..=0x3ff"
    "device: KeyboardData ports=0x60..=0x60"
    "device: KeyboardCommand ports=0x64..=0x64"
    "device: SerialInterrupt line=4"
    "device: KeyboardInterrupt line=1"
    "[OK] 34.1) 6 devices known, none of them memory"
    "[OK] 34.2) no hardware without the authority to open devices, nor word of it"
    "[OK] 34.3) from init to a driver and back: devices, parts and the authority"
    "[OK] 34.4) a driver draws on the real screen, until init takes it back"
    "[OK] 34.5) device memory is uncached and never code, whatever the firmware set"
    "[OK] 35.1) an interrupt is bound with the rights to, once, and with a badge"
    "[OK] 35.2) a driver in ring 3 hears its device, and a client, where it waits"
    "[OK] 35.3) an interrupt comes before the clients that wait"
    "[OK] 35.4) a binding ends at once with what it needs, and can be made again"
    "[OK] 35.5) an idle CPU turns to the driver as soon as the interrupt comes"
    "[OK] 35.6) an interrupt that nobody expects is counted and silenced"
    "[OK] 36.1) receiving gives up after the time it was given, and not before"
    "[OK] 36.2) what nobody receives in time stays with its sender"
    "[OK] 36.3) a service that hangs holds up nobody, and can go on"
    "[OK] 36.4) a program can wait with a limit, for each kind of message"
    "[OK] 36.5) a service answers what every service does, and refuses the rest"
    "[OK] 36.6) two clients get 100 answers each, and the right ones"
    "[OK] Device table smoke test complete"
    "[OK] Interrupt routing smoke test complete"
    "[OK] Services and timeouts smoke test complete"

    # Phase 2.5.1, 2.5.3 — init and the programs it starts (ADR-0003 §6).
    # The kernel's own lines; the programs' are below, in debug builds only.
    "Boot complete"
    "init has shut the system down"
    "system halted"
)

# Extended regular expressions that must match (for values that vary).
EXPECTED_PATTERNS=(
    # Phase 2.2.4: the ring-3 program must actually be interrupted by the
    # timer (a non-zero count), so the IRQ swapgs path is exercised before
    # its final syscalls (ADR-0009 §3a).
    "sys_exit: process exited with code 0 \\([1-9][0-9]* timer IRQs taken from ring 3\\)"
    # Phase 2.2.5: counts vary run to run; the self-test asserts the bounds.
    "\\[OK\\] 23\\.1\\) sleep: boot slept [0-9]+ ticks; the idle task ran [0-9]+ of them"
    "\\[OK\\] 23\\.2\\) timer interrupt woke boot and preempted idle"
    "\\[OK\\] 23\\.3\\) hlt: idle halted the CPU [0-9]+ times over [0-9]+ ticks \\(not spinning\\)"
    # Phase 3.1.2: where the screen is depends on the machine.
    "device: Framebuffer memory=0x[0-9a-f]+000 pages=[1-9][0-9]*"
    "\\[OK\\] 23\\.5\\) idle time: [1-9][0-9]*% of [0-9]+ scheduler ticks"
    # Phase 2.3.2: the baseline depends on earlier boot steps.
    "\\[OK\\] 25\\.5\\) no leaked derivation nodes \\([0-9]+ live after teardown\\)"
    # Phase 2.3.3: pids depend on how many processes earlier steps created.
    "\\[OK\\] 18\\.2\\) Ring-3 program runs with init's manifest as process [0-9]+; delegation target is process [1-9][0-9]*"
)

# sys_log output is compiled out of release kernels (ADR-0007), so the
# user's log lines are only expected from debug builds.
if [[ "$BUILD_MODE" == "debug" ]]; then
    EXPECTED_STRINGS+=(
        "user: hello from ring 3"
        "user: all syscall checks passed"
        # The embedded newline is escaped, so this stays one `user:` line.
        "user: \\n[OK] forged by ring 3"
        "user: init: Ferrous is up, and this is its first program"
        "user: init: started worker"
        "user: init: started crasher"
        "user: init: ready"
        "user: worker: init says that 1 to 5 add up to 15"
        "user: init: worker exited with code 0"
        "user: crasher: about to use a null pointer"
        "user: init: crasher crashed (exception 14); the rest goes on"
        "user: init: every program has ended; shutting down"
    )
fi

run_and_verify() {
    SERIAL_LOG="$PROJECT_ROOT/target/serial-verify.log"
    : > "$SERIAL_LOG"  # truncate

    info "Starting QEMU (${MEMORY} RAM, timeout: ${TIMEOUT}s)..."
    BOOT_DISK="$PROJECT_ROOT/target/boot-disk"

    KVM_FLAG=""
    if [[ "$(uname)" == "Linux" ]] && [[ -w /dev/kvm ]]; then
        KVM_FLAG="-enable-kvm"
    fi

    # Run QEMU synchronously under `timeout`.  The kernel halts via a `hlt`
    # loop, so QEMU keeps running until the timeout kills it (exit 124).
    # We suppress the non-zero exit so `set -e` doesn't abort the script.
    #
    # macOS ships GNU coreutils via Homebrew as `gtimeout`; Linux has `timeout`.
    TIMEOUT_CMD="timeout"
    if ! command -v timeout &>/dev/null; then
        if command -v gtimeout &>/dev/null; then
            TIMEOUT_CMD="gtimeout"
        else
            # No timeout available — run QEMU in background and kill after TIMEOUT.
            qemu-system-x86_64 \
                $KVM_FLAG \
                -machine q35 \
                -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
                -drive format=raw,file=fat:rw:"$BOOT_DISK" \
                -m "$MEMORY" \
                -serial "file:${SERIAL_LOG}" \
                -no-reboot \
                -display none &
            QEMU_PID=$!
            sleep "$TIMEOUT" || true
            kill "$QEMU_PID" 2>/dev/null || true
            wait "$QEMU_PID" 2>/dev/null || true
            TIMEOUT_CMD=""
        fi
    fi

    if [[ -n "$TIMEOUT_CMD" ]]; then
        "$TIMEOUT_CMD" "${TIMEOUT}s" qemu-system-x86_64 \
            $KVM_FLAG \
            -machine q35 \
            -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
            -drive format=raw,file=fat:rw:"$BOOT_DISK" \
            -m "$MEMORY" \
            -serial "file:${SERIAL_LOG}" \
            -no-reboot \
            -display none || true
    fi

    # QEMU has exited (or been killed by timeout); all serial output is now
    # flushed to $SERIAL_LOG.  Check every expected string.
    ALL_FOUND=1
    for s in "${EXPECTED_STRINGS[@]}"; do
        if ! grep -qF "$s" "$SERIAL_LOG" 2>/dev/null; then
            ALL_FOUND=0
            break
        fi
    done
    for r in "${EXPECTED_PATTERNS[@]}"; do
        if ! grep -qE "$r" "$SERIAL_LOG" 2>/dev/null; then
            ALL_FOUND=0
            break
        fi
    done

    return $((1 - ALL_FOUND))
}

# ---------------------------------------------------------------------------
# Report
# ---------------------------------------------------------------------------

report_results() {
    local serial_log="$PROJECT_ROOT/target/serial-verify.log"
    local all_passed=0

    echo ""
    echo "Boot verification results:"
    echo "--------------------------"

    for s in "${EXPECTED_STRINGS[@]}"; do
        if grep -qF "$s" "$serial_log" 2>/dev/null; then
            pass "\"$s\""
        else
            fail "\"$s\" — NOT FOUND"
            all_passed=1
        fi
    done
    for r in "${EXPECTED_PATTERNS[@]}"; do
        if grep -qE "$r" "$serial_log" 2>/dev/null; then
            pass "/$r/"
        else
            fail "/$r/ — NOT MATCHED"
            all_passed=1
        fi
    done

    echo ""
    echo "Full serial output:"
    echo "-------------------"
    if [[ -f "$serial_log" ]]; then
        cat "$serial_log"
    else
        warn "(no serial log)"
    fi

    return $all_passed
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

main() {
    info "Ferrous Kernel — Boot Verification"
    info "==================================="
    echo ""

    check_requirements
    build
    create_boot_disk

    if run_and_verify; then
        report_results
        echo ""
        pass "Boot verification PASSED"
        exit 0
    else
        report_results
        echo ""
        fail "Boot verification FAILED"
        exit 1
    fi
}

main "$@"
