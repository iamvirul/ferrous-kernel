//! Builds the programs in `userspace/` and hands their ELF files to the kernel
//! (ADR-0003 §7).
//!
//! They need `core` for a target that rustup may not have installed, so it is
//! built from source. That takes the `rust-src` component and nothing else.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Each program, and the variable that `include_bytes!` finds it by.
const PROGRAMS: [(&str, &str); 2] = [
    ("probe", "FERROUS_PROBE_ELF"),
    ("fresh", "FERROUS_FRESH_ELF"),
];
const TARGET: &str = "x86_64-unknown-none";

fn main() {
    let kernel = PathBuf::from(var("CARGO_MANIFEST_DIR"));
    let root = kernel.parent().expect("the kernel is in the repository");
    let userspace = root.join("userspace");
    // The programs, and the libraries they share with the kernel.
    for source in [&userspace, &root.join("lib")] {
        println!("cargo:rerun-if-changed={}", source.display());
    }
    // A directory of its own: the build that runs this script holds the lock
    // on its target directory.
    let output = PathBuf::from(var("OUT_DIR")).join("userspace");
    build(&userspace, &output);
    for (name, variable) in PROGRAMS {
        let elf = output.join(TARGET).join("release").join(name);
        println!("cargo:rustc-env={variable}={}", elf.display());
    }
}

fn build(userspace: &Path, output: &Path) {
    let mut cargo = Command::new(var("CARGO"));
    cargo
        .current_dir(userspace)
        .args(["build", "--release", "--target", TARGET, "--target-dir"])
        .arg(output)
        // `build-std`, in userspace/.cargo/config.toml, is unstable. This
        // allows it on the stable toolchain, which most people use here.
        .env("RUSTC_BOOTSTRAP", "1");
    // Meant for the kernel: flags for its target, and clippy in rustc's place.
    for inherited in [
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "CARGO_BUILD_TARGET",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTC_WRAPPER",
    ] {
        cargo.env_remove(inherited);
    }
    let status = cargo.status().expect("cargo can be started");
    assert!(
        status.success(),
        "building userspace/ failed; if `core` was not found, run: rustup component add rust-src"
    );
}

fn var(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("cargo sets {name}"))
}
