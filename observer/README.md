# Reading the observer

Start with [main.rs](src/main.rs) for service startup and shutdown. Follow a stream
from [the kernel reader](src/bpf.rs) through [capture tracking](src/capture.rs)
to [the local socket](src/ipc.rs). Each function describes the caller’s obligations,
the inputs it accepts and the outcome to expect. Tests beside the implementation
show how to exercise it without opening a camera.

## Compiler flags

[compile_flags.txt](bpf/compile_flags.txt) supplies one argument per line to Clang.
The editor and [build script](build.rs) use the same file. Keep explanations here
because the build passes each line directly to the compiler.

| Line | Argument | Purpose |
| --- | --- | --- |
| 1 | `--target=bpf` | Generate BPF instructions and recognize the kernel field relocation attributes. |
| 2 | `-g` | Include the type information used for CO-RE relocation. |
| 3 | `-O2` | Optimize the probe code before the kernel verifier sees it. |
| 4 | `-Wall` | Enable common diagnostics when compiling either backend. |
| 5 | `-Werror` | Stop the build on a warning so both objects meet the same checks. |

## Trusted brokers

[trusted-brokers-v1.json](policy/trusted-brokers-v1.json) is strict JSON. The policy
reader rejects unknown fields. Adding an executable path changes which camera
activity LensGuard can suppress, so check the installation path and file ownership
before changing the list.

| Lines | Meaning |
| --- | --- |
| 1, 11 | Enclose the policy document in one object. |
| 2 | Select the policy schema understood by [policy.rs](src/policy.rs). This version is independent of the private socket protocol. |
| 3, 10 | Enclose the list of brokers. The list must contain at least one entry. |
| 4, 9 | Group one broker’s identifier and installed paths. |
| 5 | Give the broker a nonempty identifier. The identifier alone confers no trust. |
| 6, 8 | Enclose the list of exact executable paths for this broker. |
| 7 | Identify the installed PipeWire executable. [identity.rs](src/identity.rs) checks the running file against that installation. |

## Cargo manifest

[Cargo.toml](Cargo.toml) keeps the package aligned with the rest of the workspace.

| Line | Purpose |
| --- | --- |
| 1 | Identify the privileged observer crate. |
| 2 | Use the executable name expected by the system service. |
| 3 | Describe the boundary between event metadata and video data. |
| 4 | Release both IPC peers together. |
| 5 | Use the workspace Rust edition. |
| 6 | Keep the same compiler floor as the daemon. |
| 7 | Inherit the project license. |
| 8 | Link published metadata to the project repository. |
| 9 | Build the BPF objects before compiling Rust. |
| 11 | Configure compiler and Clippy checks. |
| 12 | Apply the same rules as the other crates. |
| 14 | Select optional build modes. |
| 15 | Use one shared event ring instead of per-CPU perf buffers. |
| 17 | Libraries linked into the observer. |
| 18 | Load BPF programs and integrate perf readers with Tokio. |
| 19 | Reuse byte buffers across perf reads. |
| 20 | Share event validation and protocol definitions with the daemon. |
| 21 | Access pidfds, filesystem notifications and the clock tick rate. |
| 22 | Decode policy records and IPC messages. |
| 23 | Encode and parse the JSON wire format. |
| 24 | Preserve typed errors across module boundaries. |
| 25 | Run the socket server, kernel readers and signal handlers. |
| 26 | Record operational events. |
| 27 | Format service logs for the journal. |
| 29 | Tools used only during tests. |
| 30 | Inspect relocations without loading a program into the kernel. |
