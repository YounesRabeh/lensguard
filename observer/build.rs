// Read compiler settings and target information from Cargo.
use std::env;
// Build an owned filesystem path.
use std::path::PathBuf;
// Launch Clang directly with separate arguments.
use std::process::Command;

/// Compile both backends so one binary can fall back if probing fails. The selected transport must
/// match the Rust reader built by Cargo.
///
/// Cargo invokes this without arguments and supplies the output directory, target and features
/// through the environment.
///
/// Returns unit after both objects compile. A missing compiler or failed compilation stops the
/// build.
fn main() {
    // Rebuild when any BPF source or shared header changes.
    println!("cargo:rerun-if-changed=bpf");
    // Track the flags shared with clangd.
    println!("cargo:rerun-if-changed=bpf/compile_flags.txt");
    // Recompile if the caller switches compilers.
    println!("cargo:rerun-if-env-changed=CLANG");
    // Produce one object per attachment strategy.
    for backend in ["syscall", "v4l2"] {
        // Keep generated files in the current Cargo build directory.
        let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"))
            // Use the filename expected by the embedded byte slice.
            .join(format!("{backend}.bpf.o"));
        // Prefer an explicit compiler override when provided.
        let status = Command::new(env::var_os("CLANG").unwrap_or_else(|| "/usr/bin/clang".into()))
            // Select the ring map when the corresponding Rust feature is enabled.
            .args(env::var_os("CARGO_FEATURE_RING_BUFFER").map(|_| "-DUSE_RING_BUFFER"))
            // Pass each flag as a separate argument.
            .args(include_str!("bpf/compile_flags.txt").lines())
            // Build the register layout selector.
            .arg(format!(
                // Prefix architecture names to avoid collisions with compiler macros.
                "-DLG_{}",
                // Follow the target architecture even when cross-compiling.
                env::var("CARGO_CFG_TARGET_ARCH").unwrap()
            ))
            // Compile the selected source without linking.
            .args(["-c", &format!("bpf/{backend}.bpf.c"), "-o"])
            // Write the object where the Rust loader expects it.
            .arg(&output)
            // Wait for Clang to finish.
            .status()
            // Distinguish launch failures from compilation failures.
            .expect("clang is required to build the LensGuard eBPF program");
        // Require the following condition to hold.
        assert!(
            // Stop the build on a nonzero compiler exit.
            status.success(),
            // Identify the source that failed.
            "failed to compile observer/bpf/{backend}.bpf.c"
        );
    }
}
