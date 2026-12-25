//! Builds the programs in `userspace/` and hands their ELF files to the kernel
//! (ADR-0003 §7).
//!
//! They need `core` for a target that rustup may not have installed, so it is
//! built from source. That takes the `rust-src` component and nothing else.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Programs that init contains, and the variable by which its
/// `include_bytes!` finds each. (package, program, variable)
const STARTED_BY_INIT: [(&str, &str, &str); 2] = [
    ("worker", "worker", "FERROUS_WORKER_ELF"),
    ("crasher", "crasher", "FERROUS_CRASHER_ELF"),
];
/// The same for the kernel: init, and the programs of its self-test.
const STARTED_BY_KERNEL: [(&str, &str, &str); 3] = [
    ("init", "init", "FERROUS_INIT_ELF"),
    ("probe", "probe", "FERROUS_PROBE_ELF"),
    ("probe", "fresh", "FERROUS_FRESH_ELF"),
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
    let elf = |program: &str| output.join(TARGET).join("release").join(program);
    build(
        &userspace,
        &output,
        &STARTED_BY_INIT.map(|(package, ..)| package),
        &[],
    );
    let inside_init = STARTED_BY_INIT.map(|(_, program, variable)| (variable, elf(program)));
    let packages = STARTED_BY_KERNEL.map(|(package, ..)| package);
    build(&userspace, &output, &packages, &inside_init);
    for (_, program, variable) in STARTED_BY_KERNEL {
        println!("cargo:rustc-env={variable}={}", elf(program).display());
    }
}

/// Build `packages` into `output`, with `variables` set for `env!`.
fn build(userspace: &Path, output: &Path, packages: &[&str], variables: &[(&str, PathBuf)]) {
    let mut cargo = Command::new(var("CARGO"));
    cargo
        .current_dir(userspace)
        .args(["build", "--release", "--target", TARGET, "--target-dir"])
        .arg(output)
        .args(packages.iter().flat_map(|package| ["--package", package]))
        .envs(variables.iter().map(|(name, path)| (name, path)))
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
