# Architecture

[< Back to LensGuard](../README.md)

```text
GNOME Shell extension
        │ user-session D-Bus
camera-monitor (unprivileged)
        │ length-prefixed, versioned Unix IPC
lensguard-v4l2-observer (privileged, per-UID routing)
        │ eBPF and process descriptors
successful V4L2 STREAMON / STREAMOFF / tracked close / process exit
```

## Detection boundary

Both backends look for successful V4L2 stream starts and stops on single-plane and
multi-plane video capture queues. The only ioctl argument they read is the four-byte
queue type. LensGuard never opens a camera or reads frames. It misses plain `read()`
capture and cannot tell whether a physical sensor is powered.

The default backend filters `ioctl` and `close` at four system-wide syscall tracepoints.
They run for unrelated calls too, but keep no general syscall log. The observer resolves
a tracked descriptor through procfs. Closing that descriptor or exiting the process can
end the indication early if another descriptor still holds the camera. The queue type is
sampled at syscall entry and can change before the driver reads it.

The experimental backend probes `v4l_streamon`, `v4l_streamoff` and `v4l2_release`.
It uses the kernel copy of the queue type and follows the open file through duplicated
descriptors. File addresses stay in kernel maps. Each stream has an opaque ID and stays
associated with its initiating UID. If a direct app exits before final release, its label
disappears and the observer reports unknown camera activity until stop or release.
These internal hooks can change across kernels and drivers can bypass them.

The observer verifies the video4linux subsystem in sysfs and skips virtual video nodes
under `/sys/devices/virtual/video4linux`. When available, local udev records help exclude
output-only and memory-to-memory devices. Missing capability tags leave some devices
ambiguous. The observer uses the sysfs inode to detect device number reuse. Only the
device number and optional camera name cross IPC as device metadata.

Streams from the same verified process share a process descriptor (`pidfd`). A worker
thread can exit without ending the stream. There is no system-wide scheduler hook.

### Kernel compatibility

LensGuard loads eBPF programs through Aya. It installs no out-of-tree kernel module.
Clang emits CO-RE (Compile Once, Run Everywhere) relocations for the argument and return
fields of `syscall_trace_enter` and `syscall_trace_exit`. Aya resolves those fields against
the running kernel's BTF before attachment. The experimental object also relocates
register, file, inode and process fields.
CO-RE adjusts field offsets across compatible kernels. It cannot provide missing tracepoints,
helpers, or permissions.

To check relocation against another kernel without loading BPF, point `LENSGUARD_TEST_BTF`
at its raw BTF file and run
`cargo test --locked -p lensguard-v4l2-observer relocate_syscall_fields`.
This tests both compiled objects against type metadata. Live attachment and camera capture
still need testing on the target kernel.

## Ownership and duplicate prevention

Before IPC, the observer classifies each confirmed candidate as `Direct`, `BrokerOwned`, or
`Unknown`. The versioned package policy identifies trusted broker executable paths. A matching
broker must match the installed file by device and inode. The file must be owned by root
and deny group and public writes. The observer checks the UID, process start time, executable
and descriptor identity around device lookup. The daemon checks the process lifetime again
before and after resolving an app label. An executable at another path remains direct
even if its filename matches a broker. A failed identity check at a trusted path or an
unreadable executable produces an unknown owner. Unverified devices only
increment a diagnostic counter. A missing broker policy disables monitoring.

Only `Direct` events cross IPC as session-capable messages. Broker and unknown observations update
per-user aggregate counters without PID, path, application, device, or history. The daemon repeats
the owner check and rejects a non-direct injected event.

## IPC and session correctness

Messages use a four-byte big-endian length followed by strict JSON. Both peers negotiate schema
and workspace versions; frames over 16 KiB, unknown fields or variants, bad versions, invalid
results, invalid confidence, and oversized identity fields are rejected. The system observer
authenticates the peer PID and installed daemon executable and routes capture only to the matching
UID. The root-owned socket starts private. The observer watches `/run/systemd/users` for changes to
root-owned user records and refreshes the socket ACL when the set changes. It reconciles
every 30 seconds, or every two seconds when inotify is unavailable. Removal of a record also ends existing connections for that UID. A lingering
logind user can retain a record after logout. Socket access alone grants no metadata.
The observer verifies the installed daemon's device, inode, ownership and permissions
before and after the handshake. It admits up to two clients per UID and 32 in total.

The private protocol uses schema 4. Install the daemon and observer together.
Session keys include TGID, process start time, device number and either a file descriptor
or an opaque stream ID. The public D-Bus interface stays the same. Duplicate starts are idempotent; unknown or
out-of-order stops are harmless. Close, process exit, stream-off, device removal, and observer loss
end the matching sessions. Observer loss is treated as interruption and clears user-visible active
state before unavailability is published.

## Privilege boundary

Both packaged systemd services use a private device namespace and restrict new sockets to
Unix sockets. The system observer also uses a closed device policy. It can check metadata
about an existing file descriptor through procfs without opening the device for capture.
The user service needs a host that allows systemd user namespaces. Running the CLI directly
does not apply these unit settings. The GNOME extension runs inside GNOME Shell and reads
status over D-Bus. LensGuard ships no dedicated SELinux or AppArmor profile.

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

The daemon blocks on its Unix socket. Shutdown wakes a blocked read or reconnect delay.
Once a second the observer checks reader health and kernel loss counters. While streams
exist, changes under `/run/udev/data` trigger a sysfs check. A timer also checks every
30 seconds, or every second if the directory cannot be watched. On event loss, the observer signals an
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
