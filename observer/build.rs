use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=bpf");
    println!("cargo:rerun-if-changed=bpf/compile_flags.txt");
    println!("cargo:rerun-if-env-changed=CLANG");
    for backend in ["syscall", "v4l2"] {
        let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"))
            .join(format!("{backend}.bpf.o"));
        let status = Command::new(env::var_os("CLANG").unwrap_or_else(|| "/usr/bin/clang".into()))
            .args(env::var_os("CARGO_FEATURE_RING_BUFFER").map(|_| "-DUSE_RING_BUFFER"))
            .args(include_str!("bpf/compile_flags.txt").lines())
            .arg(format!(
                "-DLG_{}",
                env::var("CARGO_CFG_TARGET_ARCH").unwrap()
            ))
            .args(["-c", &format!("bpf/{backend}.bpf.c"), "-o"])
            .arg(&output)
            .status()
            .expect("clang is required to build the LensGuard eBPF program");
        assert!(
            status.success(),
            "failed to compile observer/bpf/{backend}.bpf.c"
        );
    }
}
