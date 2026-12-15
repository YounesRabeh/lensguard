#!/usr/bin/env bash
# shellcheck disable=SC2032 # sudo is a test double that records arguments only.
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
# shellcheck source=scripts/install/native-package.sh
source "$repo_root/scripts/install/native-package.sh"

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
version=$("$repo_root/scripts/util/project-version.sh")
arch=$(uname -m)
rpm_file="$work/lensguard-${version}-local.$arch.rpm"
deb_file="$work/lensguard_${version}_$arch.deb"
arch_file="$work/lensguard-${version}-1-$arch.pkg.tar.zst"
touch "$rpm_file" "$deb_file" "$arch_file" "$arch_file.sig" \
    "$work/lensguard-service-${version}-1.$arch.rpm" "$work/lensguard-${version}-1.src.rpm" \
    "$work/lensguard-service_${version}_$arch.deb" "$work/lensguard-debug-${version}-1-$arch.pkg.tar.zst"

# Record transactions without touching the host package database.
sudo() { transaction="$*"; previous=${result:-$built}; }
dpkg-deb() { echo "$built"; }
rpm() {
    case $1 in
        -qf) [[ $owner == rpm ]] ;;
        -qp) echo "$built" ;;
        -q) echo "$previous" ;;
    esac
}
dpkg-query() {
    if [[ $1 == -S ]]; then [[ $owner == dpkg-query ]]; else echo "$previous"; fi
}
pacman() {
    case $1 in
        -Qo) [[ $owner == pacman ]] ;;
        -Qp) echo "lensguard $built" ;;
        -Q) echo "lensguard $previous" ;;
    esac
}

check_install() {
    local owner=$1 previous=$2 transaction='' type built=$4
    type=$(native_package_type)
    install_native_package "$type" "$work" "$version" >/dev/null
    if [[ $transaction != "$3" ]]; then
        printf 'Unexpected transaction for %s: %s\n' "$owner" "$transaction" >&2
        exit 1
    fi
}

rpm_version="$version-local.$arch"
check_install rpm '' "dnf --setopt=localpkg_gpgcheck=0 install $rpm_file" "$rpm_version"
check_install rpm "$version-earlier.$arch" "dnf --setopt=localpkg_gpgcheck=0 install $rpm_file" "$rpm_version"
check_install rpm "$rpm_version" "rpm -U --replacepkgs --nosignature $rpm_file" "$rpm_version"
check_install dpkg-query '' "apt-get install --reinstall $deb_file" "$version"
check_install pacman '' "pacman -U $arch_file" "$version-local"
built=$version
previous=older
if result=unchanged install_native_package deb "$work" "$version" >"$work/log" 2>&1; then
    echo 'Installer accepted a package manager that left the old version installed' >&2
    exit 1
fi
grep -q 'found unchanged' "$work/log"
owner=unknown
if native_package_type; then
    echo 'Unexpected package type for unknown distribution' >&2
    exit 1
fi
echo 'Local package installer routing tests passed.'
