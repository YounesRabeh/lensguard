# Installation

[< Back to LensGuard](../README.md)

LensGuard needs a native service because verified V4L2 operation results require a small
privileged eBPF observer. The GNOME extension cannot install or start privileged code; the native
package enables and starts the observer during installation.

## GNOME Extensions website

Use this installation route when the LensGuard GNOME extension comes from
`extensions.gnome.org`. The native package must be installed separately because a GNOME
extension is not allowed to install privileged system services.

### 1. Install `lensguard-service`

`lensguard-service` is the service-only native package. It installs:

- the unprivileged `camera-monitor` user daemon and its D-Bus activation file;
- the privileged, metadata-only `lensguard-v4l2-observer`;
- the system and user systemd units; and
- the trusted-broker policy.

It deliberately does **not** install the GNOME extension. Do not install both
`lensguard-service` and the combined `lensguard` package; they provide the same native files and
are declared as conflicting packages.

If `lensguard` is already installed, do not use `--skip-broken`: the full package already contains
the native service. Choose one of these routes instead:

- Keep `lensguard`, skip this service-package step, and use its system-installed GNOME extension.
- To use the extension from `extensions.gnome.org`, replace `lensguard` with
  `lensguard-service`. On Fedora, use `dnf swap` so removal and installation happen in one
  transaction:

  ```bash
  sudo dnf swap lensguard lensguard-service
  ```

  When installing a locally built RPM, use the RPM path as the second argument instead of the
  repository package name.

If a configured package repository provides LensGuard, install it normally:

```bash
# Fedora
sudo dnf install lensguard-service

# Ubuntu or Debian
sudo apt install lensguard-service

# Arch Linux
sudo pacman -S lensguard-service
```

If the package is not published in a configured repository, build the package for the current
distribution from this repository and install the generated service-only artifact. Each `find`
command below selects the newest non-debug binary package in `dist/packages`:

```bash
# Fedora
make package-rpm
service_rpm=$(find dist/packages/rpm -maxdepth 1 -type f \
    -name 'lensguard-service-[0-9]*.rpm' ! -name '*.src.rpm' | sort -V | tail -n 1)
if rpm -q lensguard >/dev/null 2>&1; then
    sudo dnf swap lensguard "$service_rpm"
else
    sudo dnf install "$service_rpm"
fi
```

```bash
# Ubuntu or Debian
make package-deb
service_deb=$(find dist/packages/deb -maxdepth 1 -type f \
    -name 'lensguard-service_[0-9]*_*.deb' | sort -V | tail -n 1)
sudo apt install "$service_deb"
```

```bash
# Arch Linux
make package-arch
service_arch=$(find dist/packages/arch -maxdepth 1 -type f \
    -name 'lensguard-service-[0-9]*.pkg.tar.*' | sort -V | tail -n 1)
sudo pacman -U "$service_arch"
```

The build command requires the distribution's normal package-building tools in addition to the
development requirements described in [development.md](development.md). A downloaded release
artifact can be installed with the same `dnf install ./file.rpm`, `apt install ./file.deb`, or
`pacman -U ./file.pkg.tar.zst` form without building it locally.

`make install-local` is for testing the full native package from a checkout. Users pairing a
GNOME Extensions download with the service should install `lensguard-service` as shown above.

### 2. Verify the observer

On a fresh package installation, the observer is enabled and started automatically. Verify it with:

```bash
systemctl status lensguard-v4l2-observer.service
```

If an older installation or a local system policy left it disabled, enable it manually:

```bash
sudo systemctl enable --now lensguard-v4l2-observer.service
```

To opt out of privileged monitoring, disable it explicitly with
`sudo systemctl disable --now lensguard-v4l2-observer.service`. LensGuard will then display its
monitoring-unavailable warning.

### 3. Install the extension

After installing `lensguard-service`, install the unprivileged extension using either of these
methods.

From `extensions.gnome.org`:

1. Open <https://extensions.gnome.org> in a browser, or open an extension-manager application.
2. Search for **Lens Guard** and install it.

To install the extension ZIP built from this repository instead:

```bash
./scripts/package/package-extension.sh dist
gnome-extensions install --force \
    dist/lensguard@younesrabeh.github.io.shell-extension.zip
```

The ZIP installation is per-user and is appropriate beside the system-wide
`lensguard-service` package. Do not use it beside the combined `lensguard` package, which already
installs the same extension UUID system-wide.

On Wayland, log out and back in after the first ZIP installation or after replacing a previously
loaded copy. GNOME Shell does not discover a new extension directory during the existing session;
running `gnome-extensions enable` too early reports that the extension does not exist even though
the files were installed successfully.

After Shell has discovered the extension, turn it on in the Extensions application or enable it
from a terminal:

```bash
gnome-extensions enable lensguard@younesrabeh.github.io
```

Verify which extension copy GNOME Shell sees:

```bash
gnome-extensions info lensguard@younesrabeh.github.io
```

The command should show the expected path and version. If it still shows an old copy, log out and
back in again before troubleshooting the extension files or compiled settings schema.

The Store ZIP contains only GJS, preferences, schemas, metadata, and CSS.

## Native combined package

Install the distribution's `lensguard` package and enable the observer as above. Do not install a
second copy of the extension from the GNOME website; both delivery paths use the same UUID.

### Quickly replace only the extension

When the combined `lensguard` package is installed and only the extension has changed, rebuild the
ZIP and overwrite the system extension in place:

```bash
./scripts/package/package-extension.sh dist
sudo unzip -o \
    dist/lensguard@younesrabeh.github.io.shell-extension.zip \
    -d /usr/share/gnome-shell/extensions/lensguard@younesrabeh.github.io
sudo glib-compile-schemas \
    /usr/share/gnome-shell/extensions/lensguard@younesrabeh.github.io/schemas
```

This replaces only the GJS extension, preferences, metadata, CSS, and schema. It does not rebuild,
replace, or restart the daemon or V4L2 observer. Log out and back in to load the new extension on
Wayland.

Do not also run `gnome-extensions install` in this setup: that creates a second per-user copy with
the same UUID. These files are owned by the combined package, so reinstalling `lensguard` later
restores the packaged extension.

## Install a build from your checkout

Run `make install-local` as your desktop user. It builds and installs the full `lensguard` package
using your distro's package manager. Fedora uses RPM, Debian and Ubuntu use DEB, and Arch Linux
uses a pacman package. The installer asks which package database owns the base system files,
so compatible derivatives need no separate distribution entry. You need the native build tools, sudo,
systemd and a [supported GNOME Shell version](../extension/metadata.json). OSTree deployments
and distributions outside these package families are unsupported.

Run the same command to update or reinstall a build. The installer reads the project version from
`Cargo.toml`, compares the built package with the installed version, and verifies the result.
For locally built RPMs, the installer
allows an unsigned package for this transaction only. Repository signature checks stay enabled.
If you have the service-only package, switch to the full package through your package manager first.

After installation, the command prints the installed package version, checks the system extension
files and camera observer, and reports what GNOME Shell currently sees. If you rebuilt the
extension at the same version, sign out and back in to test the new code in your desktop session.

If you used the old per-user development installer, remove its copy once before installing the
native package. From the repository root, run the previous ownership-aware uninstaller:

```bash
git show ef436e1806361abd03d5065e1d8b6ef4b68dde35:scripts/install/uninstall-local.sh | bash
```

If you installed a per-user extension from GNOME Extensions, remove it with
`gnome-extensions uninstall lensguard@younesrabeh.github.io` before switching to the full package.

## Removal

Disable and remove the chosen extension copy, then remove the native package. Package removal must
stop and remove the observer unit, binary, BPF object embedded in that binary, runtime socket, and
trusted-broker policy. Per-user Store extension files are never modified by native package removal.

## Requirements

- systemd-logind user records and POSIX access ACLs on `/run` for the observer socket
- Linux with `pidfd_open`, eBPF tracepoints, perf events and kernel BTF at
  `/sys/kernel/btf/vmlinux` for [CO-RE](architecture.md#kernel-compatibility)
- systemd system and user managers
- a kernel policy that permits the package's bounded capabilities
- A GNOME Shell version listed in [the extension metadata](../extension/metadata.json)

Secure Boot lockdown, SELinux/AppArmor policy, containers, or disabled unprivileged/perf BPF
facilities can make the observer unavailable. LensGuard exposes the specific availability category
instead of falling back to another detector.
