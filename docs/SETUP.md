# Development Environment Setup Guide

**Version:** 0.2
**Date:** 2026-03-07
**Status:** Phase 1 (Proof of Life)

---

## Overview

This guide walks you through setting up a development environment for Ferrous Kernel. The kernel is written in Rust and targets x86_64 architecture.

---

## Prerequisites

### Required Software

1. **Rust Toolchain**
   - Version: `nightly-2026-06-29` (required for `no_std` kernel development; matches CI)
   - Install from: https://rustup.rs/
   - Verify: `rustup show active-toolchain` (should show `nightly-2026-06-29`)

2. **QEMU**
   - Version: 6.0+ recommended
   - Purpose: Emulation and testing
   - Installation:
     - **macOS**: `brew install qemu`
     - **Linux (Ubuntu/Debian)**: `sudo apt-get install qemu-system-x86`
     - **Linux (Fedora)**: `sudo dnf install qemu-system-x86`
     - **Windows**: Download from https://www.qemu.org/download/

3. **Cross-Compilation Tools**
   - **LLVM/Clang** (for linking, optional but recommended)
   - **GCC** (fallback linker)
   - Installation:
     - **macOS**: `brew install llvm`
     - **Linux**: Usually pre-installed or `sudo apt-get install gcc clang`
     - **Windows**: Install via MSYS2 or WSL

4. **Git**
   - Version: 2.0+
   - Installation: https://git-scm.com/downloads

5. **Build Tools**
   - **make** (for build scripts, optional)
   - **bash** (for scripts, macOS/Linux/WSL)

### Optional but Recommended

- **rust-analyzer** (IDE support) - Install via your IDE/editor
- **GDB** or **LLDB** (debugging) - `brew install gdb` or `sudo apt-get install gdb`
- **hexdump** or **xxd** (binary inspection)

---

## Setup Steps

### 1. Install Rust Toolchain

```bash
# Install rustup (if not already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Install the CI-pinned nightly toolchain
rustup toolchain install nightly-2026-06-29

# Set the pinned nightly as default (recommended for kernel development)
rustup default nightly-2026-06-29

# Add rust-src component (the programs in userspace/ build `core` from source)
rustup component add rust-src --toolchain nightly-2026-06-29

# Verify installation
rustc --version
cargo --version
rustup show active-toolchain
```

### 2. Clone the Repository

```bash
# Clone the repository
git clone https://github.com/iamvirul/ferrous-kernel.git
cd ferrous-kernel

# Verify you're on the correct branch
git branch
```

### 3. Install Rust targets and components

```bash
# Add the UEFI target (for the bootloader)
rustup target add x86_64-unknown-uefi --toolchain nightly-2026-06-29

# Add the bare-metal target (for the kernel)
rustup target add x86_64-unknown-none --toolchain nightly-2026-06-29
```

### 4. Activate the pre-commit hook

```bash
# Run once after cloning — enforces cargo fmt before every commit
git config core.hooksPath .githooks
```

### 5. Build and run

```bash
# Build the bootloader
cd boot && cargo build && cd ..

# Run in QEMU (builds automatically)
./scripts/run-qemu.sh

# Verify boot output programmatically
./scripts/verify-boot.sh
```

### 6. Install Additional Rust Tools

```bash
# Install rustfmt (code formatting)
rustup component add rustfmt --toolchain nightly-2026-06-29

# Install clippy (linter)
rustup component add clippy --toolchain nightly-2026-06-29

# Verify tools
cargo fmt --version
cargo clippy --version
```

### 7. Verify QEMU Installation

```bash
# Check QEMU version
qemu-system-x86_64 --version

# Expected output: QEMU emulator version 6.0.0 or later
```

---

## Platform-Specific Setup

### macOS

```bash
# Install dependencies via Homebrew
brew install qemu llvm

# Set up environment (add to ~/.zshrc or ~/.bash_profile)
export PATH="/usr/local/opt/llvm/bin:$PATH"
```

### Linux (Ubuntu/Debian)

```bash
# Install dependencies
sudo apt-get update
sudo apt-get install -y \
    build-essential \
    qemu-system-x86 \
    gdb \
    clang \
    llvm \
    git
```

### Linux (Fedora)

```bash
# Install dependencies
sudo dnf install -y \
    gcc \
    gcc-c++ \
    make \
    qemu-system-x86 \
    gdb \
    clang \
    llvm \
    git
```

### Windows (WSL2 Recommended)

1. Install WSL2 with Ubuntu
2. Follow Linux (Ubuntu) instructions above
3. Install QEMU in WSL:
   ```bash
   sudo apt-get install qemu-system-x86
   ```

---

## Verifying Your Setup

Run these commands to verify your environment is set up correctly:

```bash
# Check the active toolchain (should show nightly-2026-06-29)
rustup show active-toolchain

# Check Cargo version
cargo --version

# Check QEMU installation
qemu-system-x86_64 --version

# Check workspace structure
cargo check --workspace 2>&1 | head -20

# Check formatting tool
cargo fmt --version

# Check linter
cargo clippy --version
```

All commands should execute without errors.

---

## Development Workflow

### Building

```bash
# Build the entire workspace
cargo build

# Build in release mode
cargo build --release

# Build specific crate
cargo build -p ferrous-kernel

# Build with verbose output
cargo build --verbose
```

### Formatting Code

```bash
# Format all code
cargo fmt

# Check formatting (CI)
cargo fmt --check
```

### Linting

```bash
# Run clippy on all crates
cargo clippy --workspace --all-targets

# Run clippy with warnings as errors (CI)
cargo clippy --workspace --all-targets -- -D warnings
```

### Testing

```bash
# Run all tests (when implemented)
cargo test

# Run tests for specific crate
cargo test -p ferrous-core

# Run tests with output
cargo test -- --nocapture
```

---

## IDE Setup

### VS Code

1. Install the "rust-analyzer" extension
2. Open the repository folder
3. rust-analyzer should automatically detect the workspace

### CLion / IntelliJ IDEA

1. Install the Rust plugin
2. Open the repository as a Cargo project
3. Configure Rust toolchain in settings

### Vim/Neovim

1. Install rust-analyzer LSP client
2. Configure LSP for Rust files
3. Use `:LspInfo` to verify rust-analyzer is connected

---

## Troubleshooting

### Rust Toolchain Issues

**Problem:** `rustc: command not found`

**Solution:**
```bash
# Add Cargo to PATH
source $HOME/.cargo/env

# Or add to your shell profile (~/.zshrc, ~/.bashrc)
export PATH="$HOME/.cargo/bin:$PATH"
```

**Problem:** Wrong Rust toolchain is active

**Solution:**
```bash
# Set the pinned nightly as default
rustup default nightly-2026-06-29

# Verify
rustup show active-toolchain
```

### QEMU Issues

**Problem:** `qemu-system-x86_64: command not found`

**Solution:**
- Verify QEMU is installed: `which qemu-system-x86_64`
- Add QEMU to PATH if installed in non-standard location
- Reinstall QEMU if necessary

**Problem:** QEMU version too old

**Solution:**
- Update QEMU to version 6.0 or later
- On macOS: `brew upgrade qemu`
- On Linux: Update via package manager

For detailed QEMU troubleshooting and expected output, see [QEMU_TESTING.md](QEMU_TESTING.md).

### Build System Issues

**Problem:** `cargo check` fails with workspace errors

**Solution:**
- Verify all `Cargo.toml` files are present
- Check workspace members in root `Cargo.toml`
- Ensure all crate directories exist

**Problem:** Linker errors

**Solution:**
- Install LLVM or GCC
- Verify linker is in PATH
- Check `.cargo/config.toml` for linker configuration (when added)

---

## Next Steps

Once your environment is set up:

1. Run `./scripts/run-qemu.sh` — you should see "Hello from Ferrous!" on the serial console
2. Run `./scripts/verify-boot.sh` — automated pass/fail check
3. Read the [CONTRIBUTING.md](CONTRIBUTING.md) guide
4. Review the [ARCHITECTURE.md](ARCHITECTURE.md) documents
5. Check [ROADMAP.md](ROADMAP.md) for current phase work
6. Read [QEMU_TESTING.md](QEMU_TESTING.md) for full testing and troubleshooting guide
7. Look for open issues in GitHub for tasks to pick up

---

## Getting Help

If you encounter issues:

1. Check this guide for common problems
2. Review [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines
3. Open an issue on GitHub with:
   - Your operating system
   - Rust version (`rustc --version`)
   - Error messages
   - Steps to reproduce

---

## References

- [Rust Book](https://doc.rust-lang.org/book/) - Learn Rust
- [Embedded Rust Book](https://docs.rust-embedded.org/book/) - no_std Rust
- [QEMU Documentation](https://www.qemu.org/documentation/)
- [Ferrous Kernel CONTRIBUTING.md](CONTRIBUTING.md)
- [Ferrous Kernel ROADMAP.md](ROADMAP.md)

---

**Last Updated:** 2026-01-04

