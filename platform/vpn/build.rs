//! Compiles the Linux host's per-app BPF program with clang, which emits the
//! CO-RE relocations rustc cannot yet (see `src/sys/linux/bpf/split.bpf.c`).

use std::path::PathBuf;
use std::process::Command;

const PROGRAM: &str = "src/sys/linux/bpf/split.bpf.c";

fn main() {
    println!("cargo::rerun-if-changed={PROGRAM}");
    println!("cargo::rerun-if-env-changed=CLANG");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let clang = std::env::var_os("CLANG").unwrap_or_else(|| "clang".into());
    let status = Command::new(&clang)
        .args(["-O2", "-g", "-target", "bpf", "-c", PROGRAM, "-o"])
        .arg(out.join("split.bpf.o"))
        .status()
        .unwrap_or_else(|error| {
            panic!(
                "waterkit-vpn builds its Linux BPF program with clang ({}), which could not run: {error}",
                clang.to_string_lossy()
            )
        });
    assert!(status.success(), "clang failed to compile {PROGRAM}");
}
