#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    printf '%s\n' 'Usage: make install-local' \
        'Build and install the full LensGuard package on DNF, Debian or Arch family systems.'
    exit 0
fi

if (($# > 0 || EUID == 0)); then
    printf '%s\n' 'Run make install-local as your desktop user. The installer uses sudo for the package transaction.' >&2
    exit 1
fi

# shellcheck source=scripts/install/native-package.sh
source "$repo_root/scripts/install/native-package.sh"
if [[ -f /run/ostree-booted ]]; then
    printf '%s\n' 'This installer requires a writable system package database. OSTree deployments are unsupported.' >&2
    exit 1
fi

if ! package_type=$(native_package_type); then
    printf '%s\n' 'Cannot identify a supported package manager that owns the base system.' >&2
    exit 1
fi
check_package_tools "$package_type"

uuid=$(jq -er '.uuid' "$repo_root/extension/metadata.json")
config_home=${XDG_CONFIG_HOME:-$HOME/.config}
data_home=${XDG_DATA_HOME:-$HOME/.local/share}
for override in \
    "$config_home/systemd/user/camera-monitor.service" \
    "$data_home/dbus-1/services/io.github.younesrabeh.CameraMonitor.service" \
    "$data_home/gnome-shell/extensions/$uuid"; do
    if [[ -e $override || -L $override ]]; then
        printf 'Remove the per-user LensGuard copy before installing the full native package. Found %s\nSee docs/installation.md.\n' "$override" >&2
        exit 1
    fi
done

version=$("$repo_root/scripts/util/project-version.sh")
printf 'Building LensGuard %s (%s)\n' "$version" "$package_type"
output_dir=$(mktemp -d --tmpdir lensguard-native-install.XXXXXX)
trap 'rm -rf -- "$output_dir"' EXIT
chmod 0755 "$output_dir"
"$repo_root/scripts/package/package-$package_type.sh" "$output_dir"

install_native_package "$package_type" "$output_dir" "$version"

extension_dir=/usr/share/gnome-shell/extensions/$uuid
if [[ ! -s $extension_dir/extension.js || ! -s $extension_dir/schemas/gschemas.compiled ]] ||
    ! jq -e --arg version "$version" '."version-name" == $version' \
        "$extension_dir/metadata.json" >/dev/null; then
    printf 'Could not verify the installed LensGuard %s extension in %s.\n' \
        "$version" "$extension_dir" >&2
    exit 1
fi
printf 'Verified extension: %s (%s)\n' "$version" "$extension_dir"

# Keep an active daemon in sync with the packaged observer protocol.
if systemctl --user is-active --quiet camera-monitor.service; then
    systemctl --user daemon-reload
    systemctl --user try-restart camera-monitor.service
fi

observer_unit=lensguard-v4l2-observer.service
observer_state=$(systemctl is-active "$observer_unit" 2>/dev/null || true)
if [[ $observer_state == active ]]; then
    printf 'Camera observer: active\n'
else
    printf 'Camera observer: %s. Check with: systemctl status %s\n' \
        "${observer_state:-status unavailable}" "$observer_unit" >&2
fi

if shell_info=$(LC_ALL=C gnome-extensions info "$uuid" 2>/dev/null); then
    shell_path=$(awk '/^[[:space:]]*Path: / {sub(/^[[:space:]]*Path: /, ""); print; exit}' <<<"$shell_info")
    shell_version=$(awk '/^[[:space:]]*Version: / {print $2; exit}' <<<"$shell_info")
    shell_state=$(awk '/^[[:space:]]*State: / {print $2; exit}' <<<"$shell_info")
    printf 'GNOME Shell reports: %s (%s, %s)\n' \
        "${shell_path:-unknown path}" "${shell_version:-unknown version}" "${shell_state:-unknown state}"
    if [[ $shell_path != "$extension_dir" || $shell_version != "$version" || $shell_state == ERROR ]]; then
        printf '%s\n' 'Log out and back in so GNOME Shell can load the installed extension.'
    else
        printf '%s\n' 'If this rebuild changed the extension code, log out and back in to load it.'
    fi
else
    printf '%s\n' 'GNOME Shell has not reported the extension. Sign in again to load the system copy.'
fi
printf 'If LensGuard is disabled after signing in, run: gnome-extensions enable %s\n' "$uuid"
