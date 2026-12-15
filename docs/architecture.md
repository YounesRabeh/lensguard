# Architecture

[< Back to LensGuard](../README.md)

```text
GNOME Shell extension
        │ user-session D-Bus
camera-monitor (unprivileged)
        │ length-prefixed, versioned Unix IPC
lensguard-v4l2-observer (privileged, per-UID routing)
        │ eBPF tracepoints and process descriptors
successful V4L2 STREAMON / STREAMOFF / tracked close / process exit
```

## Detection boundary

The eBPF object filters ioctl traffic in-kernel to the `VIDIOC_STREAMON` and
`VIDIOC_STREAMOFF` request numbers and emits only successful results. Close events are emitted
only for file descriptors already confirmed by a successful stream start. Process-exit events are
emitted only for a process with tracked capture. Userspace resolves the file descriptor through
procfs, verifies that its character-device major/minor belongs to video4linux in sysfs, and builds
physical identity without opening the camera.

The four tracepoints run system-wide. The entry and exit hooks for `ioctl` and `close`
run even for unrelated calls. These checks cost CPU time even when they emit nothing.
The observer opens a process descriptor (`pidfd`) for each tracked capture. It watches for
the whole process to exit, so the main thread can exit while another thread keeps streaming.
There is no system-wide scheduler hook or shared per-process stream counter.
The observer keeps no general syscall log. It reads no frame data and misses cameras using
plain `read` I/O. Other V4L2 devices can use the same stream commands, so userspace still
has to check device identity.

### Kernel compatibility

LensGuard loads eBPF programs through Aya. It installs no out-of-tree kernel module.
Clang emits CO-RE (Compile Once, Run Everywhere) relocations for the argument and return
fields of `syscall_trace_enter` and `syscall_trace_exit`. Aya resolves those fields against
the running kernel's BTF before attachment.
CO-RE adjusts field offsets across compatible kernels. It cannot provide missing tracepoints,
helpers, or permissions.

To check relocation against another kernel without loading BPF, point `LENSGUARD_TEST_BTF`
at its raw BTF file and run
`cargo test --locked -p lensguard-v4l2-observer relocate_syscall_fields`.
This tests the compiled object against type metadata. Live attachment and camera capture
still need testing on the target kernel.

## Ownership and duplicate prevention

Before IPC, the observer classifies each confirmed candidate as `Direct`, `BrokerOwned`, or
`Unknown`. The versioned package policy identifies trusted broker executable paths. A matching
broker must match the installed file by device and inode. The file must be owned by root
and deny group and public writes. The observer checks the UID, process start time, executable
and descriptor identity around device lookup. The daemon checks the process lifetime again
before and after resolving an app label. A
lookalike name or unreadable executable produces an unknown owner. Unverified devices only
increment a diagnostic counter. A missing broker policy disables monitoring.

Only `Direct` events cross IPC as session-capable messages. Broker and unknown observations update
per-user aggregate counters without PID, path, application, device, or history. The daemon repeats
the owner check and rejects a non-direct injected event.

## IPC and session correctness

Messages use a four-byte big-endian length followed by strict JSON. Both peers negotiate schema
and workspace versions; frames over 16 KiB, unknown fields or variants, bad versions, invalid
results, invalid confidence, and oversized identity fields are rejected. The system observer
authenticates the peer PID and installed daemon executable and routes capture only to the matching
UID. The root-owned socket starts private. Every two seconds the observer checks the
root-owned user records in `/run/systemd/users` and refreshes the socket ACL when the set
changes. Removal of a record also ends existing connections for that UID. A lingering
logind user can retain a record after logout. Socket access alone grants no metadata.
The observer verifies the installed daemon's device, inode, ownership and permissions
before and after the handshake. It admits up to two clients per UID and 32 in total.

Sessions are keyed by TGID, procfs start time, file descriptor, device major/minor, and capture
lifetime. This protects against PID and FD reuse. Duplicate starts are idempotent; unknown or
out-of-order stops are harmless. Close, process exit, stream-off, device removal, and observer loss
end the matching sessions. Observer loss is treated as interruption and clears user-visible active
state before unavailability is published.

## Privilege boundary

The system service uses `CAP_BPF` and `CAP_PERFMON` for kernel observation.
It retains `CAP_SYS_PTRACE` and `CAP_DAC_READ_SEARCH` to inspect other users' process
and descriptor metadata. These are powerful privileges. The unit blocks the ptrace and
process_vm_readv/writev system calls and grants no ambient capabilities. Its systemd unit limits capabilities,
address families, namespaces, writable paths, and syscall families. BPF links and reader tasks are
owned by the observer process and detach on normal shutdown or process death. The user daemon and
extension never load BPF, open camera devices, elevate privileges, or communicate around this
boundary.

## Recovery and measurement

The observer subscribes each daemon to live updates while copying that user's active
streams. It sends the copy in timestamp order before forwarding new events. A slow client
that falls behind the broadcast queue reconnects and gets another copy.

Once a second the observer checks reader health and kernel loss counters. Device checks
run only while there are capture candidates. On event loss, the observer signals an
interruption and rebuilds sessions from successful stream starts still in the kernel map.
It checks the process, device and broker policy again. A stream that began and ended
entirely during a gap cannot be recovered. An unrecoverable reader or tracking map failure
exits the service so systemd can restart it. A full observer restart discards kernel maps.
Already streaming apps may need to restart capture.

Perf buffers remain the default. To build the experimental shared ring buffer, use
`cargo build --release -p lensguard-v4l2-observer --features ring-buffer`. Use a disposable
test machine with matching daemon and observer versions for each build. With all camera
apps closed, run `python3 tests/manual/observer-benchmark.py` to sample idle CPU, resident
memory and open/close throughput. Use `--load-only` for a baseline without the observer.
Compare repeated runs on the same host. RSS excludes kernel map allocations.

Add `--camera /dev/video0` to open a camera six times, discard frames and alternate normal
interrupts with forced capture-process exits. Timing includes GStreamer startup and D-Bus
polling. Add `--restart` only on a test desktop where restarting the system observer and
user daemon is safe. With a camera this also checks daemon reconnection during capture.
