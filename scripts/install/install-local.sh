#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    printf '%s\n' 'Usage: make install-local' \
        'Build and install the full LensGuard package for Fedora, Debian/Ubuntu, or Arch.'
    exit 0
fi

if (($# > 0 || EUID == 0)); then
    printf '%s\n' 'Run make install-local as your desktop user. The installer uses sudo for the package transaction.' >&2
    exit 1
fi

# shellcheck disable=SC1091 # Distribution metadata is supplied by the host.
source /etc/os-release
case "${ID:-}" in
    fedora) package_type=rpm ;;
    debian|ubuntu) package_type=deb ;;
    arch) package_type=arch ;;
    *)
        case " ${ID_LIKE:-} " in
            *" fedora "*) package_type=rpm ;;
            *" debian "*|*" ubuntu "*) package_type=deb ;;
            *" arch "*) package_type=arch ;;
            *)
                printf 'Native package installation is unsupported on %s.\n' "${PRETTY_NAME:-this distribution}" >&2
                exit 1
                ;;
        esac
        ;;
esac

uuid=lensguard@younesrabeh.github.io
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
output_dir=$(mktemp -d --tmpdir lensguard-native-install.XXXXXX)
trap 'rm -rf -- "$output_dir"' EXIT
chmod 0755 "$output_dir"
"$repo_root/scripts/package/package-$package_type.sh" "$output_dir"

shopt -s nullglob
case $package_type in
    rpm) packages=("$output_dir"/lensguard-"$version"-*."$(uname -m)".rpm) ;;
    deb) packages=("$output_dir"/lensguard_"${version}"_*.deb) ;;
    arch)
        mapfile -d '' -t packages < <(find "$output_dir" -maxdepth 1 -type f \
            -name "lensguard-$version-*-$(uname -m).pkg.tar*" ! -name '*.sig' -print0)
        ;;
esac

if ((${#packages[@]} != 1)); then
    printf 'Expected one full LensGuard %s package, found %s.\n' "$package_type" "${#packages[@]}" >&2
    exit 1
fi

case $package_type in
    rpm)
        if [[ $(rpm -q --qf '%{VERSION}' lensguard 2>/dev/null || true) == "$version" ]]; then
            sudo rpm -U --replacepkgs "${packages[0]}"
        else
            sudo dnf install "${packages[0]}"
        fi
        ;;
    deb) sudo apt-get install --reinstall "${packages[0]}" ;;
    arch) sudo pacman -U "${packages[0]}" ;;
esac

printf '%s\n' 'Log out and back in to load the system-installed extension.' \
    "Enable it with: gnome-extensions enable $uuid"
