# Getting started

[< Back to LensGuard](../README.md)

Install the native `lensguard-service` package, which enables and starts
`lensguard-v4l2-observer.service`, then install one copy of the GNOME extension. When monitoring is
available and no direct capture is detected, the icon stays hidden.

Start an application configured for direct V4L2 streaming capture. After successful stream-on,
LensGuard shows a camera icon in the top bar. Hover over the icon to see the application and camera.
The icon hides when the last confirmed capture ends and there are no warnings to show.

Independent captures on separate cameras can appear together in the tooltip. Each line represents a
confirmed direct V4L2 session. A second app cannot start a direct capture from an already-owned
V4L2 stream. See the [Linux V4L2 documentation](https://www.kernel.org/doc/html/latest/userspace-api/media/v4l/open.html#shared-data-streams).

An observer warning means coverage is unavailable, not that the camera is safe. “Unknown camera
activity” means ownership could not be classified and intentionally does not create a normal
session label. Camera use through a trusted desktop broker is left to GNOME's privacy indicator.

See [troubleshooting](troubleshooting.md) for availability categories and capture-path checks.
