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
