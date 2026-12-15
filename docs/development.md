# Development

[< Back to LensGuard](../README.md)

Install Rust 1.85 or newer, Clang with the BPF target, GNU Make, D-Bus tools, GJS, GNOME Shell,
`glib-compile-schemas`, pnpm, ripgrep, shellcheck, and unzip.

```bash
./scripts/dev/bootstrap-dev.sh
make check
```

`observer/build.rs` embeds both `syscall.bpf.c` and `v4l2.bpf.c` from `observer/bpf/`. Normal unit and
synthetic IPC tests do not load BPF and need no privileges. The complete workspace test suite uses
private D-Bus sockets.

Use the installed daemon for observer diagnostics. Run `camera-monitor --version`, `inspect-v4l2`,
or `watch-v4l2` with its full path. The RPM uses `/usr/libexec/lensguard/camera-monitor`, and the DEB
and Arch packages use `/usr/lib/lensguard/camera-monitor`.

## Testing the experimental V4L2 backend

The default is syscall tracing. To try the targeted probes on an x86-64 or arm64
test machine, install the matching observer and daemon. Run
`sudo systemctl edit lensguard-v4l2-observer.service` and add this drop-in.

```ini
[Service]
Environment=LENSGUARD_BACKEND=v4l2
```

Restart the observer before starting capture. Check
`journalctl -b -u lensguard-v4l2-observer.service` for `experimental V4L2 probes attached`.
If loading or attachment fails, the observer drops the probes and tries syscall tracing.
A successful attachment alone cannot establish that the driver uses those hooks.

Test normal stop, abrupt exit, unplug and reconnect, and a duplicate descriptor held
by another process after the original app exits. Compare the same camera and workload
with the default backend using the [benchmark](architecture.md#recovery-and-measurement).
Remove the environment setting and restart the observer to return to the default.

## Testing the extension UI

Run `make smoke-extension` on a supported GNOME Shell with `gnome-shell-test-tool`. It loads the
extension in an isolated session with a fake D-Bus service and needs neither a camera nor a native
LensGuard installation.

## Testing the real observer

Run `make install-local` to build and install the full native package for your test machine.
Log out and back in, then enable LensGuard. Verify that `lensguard-v4l2-observer.service` is active.
Run `./tests/manual/shell-camera-access.sh /dev/video0 10` with a capture device on your machine.
The icon should appear during direct V4L2 capture and disappear when the stream stops.

For an automated check of those transitions, run `make smoke-real-camera`, then run the same
capture command in a second terminal. The test uses the installed daemon and observer with a
private D-Bus session.

Changes to the kernel hooks, raw event fields, capabilities, peer authentication, or broker policy
are security-boundary changes and should receive focused review.
