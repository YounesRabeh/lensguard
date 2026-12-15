# Troubleshooting

[< Back to LensGuard](../README.md)

## Service unavailable

Confirm the native package and both units exist:

```bash
systemctl status lensguard-v4l2-observer.service
systemctl --user status camera-monitor.service
camera-monitor inspect-v4l2
```

Fresh native-package installations enable and start the system observer automatically. If it is
disabled or inactive, recover with:

```bash
sudo systemctl enable --now lensguard-v4l2-observer.service
systemctl --user restart camera-monitor.service
```

`not-installed` usually means the Unix socket is absent. `missing-capability` means the system
service could not load or attach BPF. `unsupported-kernel` means a required tracepoint or kernel
facility is absent. `blocked-by-policy` covers a missing/malformed broker policy or a kernel
security denial. For socket permission errors, check that systemd-logind has a user record
for your UID and that `/run` supports POSIX ACLs. Keep the socket permissions managed by
the observer.

The observer and user daemon must use the same private protocol. If they report a version
mismatch after updating the native package, close camera apps and reload both services.

```bash
sudo systemctl daemon-reload
sudo systemctl restart lensguard-v4l2-observer.service
systemctl --user daemon-reload
systemctl --user restart camera-monitor.service
```

Inspect logs with:

```bash
journalctl -u lensguard-v4l2-observer.service -b
journalctl --user -u camera-monitor.service -b
```

Do not run `camera-monitor` as root. Only the separately packaged observer is privileged.

## Direct application is not shown

- Confirm the application actually opens `/dev/videoN` directly. If it uses the trusted desktop
  camera broker, GNOME owns that indication and LensGuard suppresses it.
- Confirm it uses streaming I/O and successfully calls `VIDIOC_STREAMON`. Device opens, capability
  queries, failed stream starts, and V4L2 read-I/O do not activate this release.
- Check `ObserverAvailability` and `UnknownCameraActivity`. An unreadable executable or
  failed identity check at a configured broker path can prevent attribution. An app with
  the same filename at another path still counts as a direct app.
- Sandboxed browsers may select different capture paths depending on portal and permission state.

## Unknown camera activity

This stable diagnostic contains no application, PID, device, path, or event history. It means the
observer saw a confirmed candidate but could not safely prove direct ownership. Review observer
logs and package policy integrity; never weaken the broker policy to force a label.
