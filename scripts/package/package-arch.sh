#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
output_dir=${1:-$repo_root/dist/packages/arch}

if (($# > 1)); then
    printf 'Usage: scripts/package/package-arch.sh [OUTPUT_DIRECTORY]\n' >&2
    exit 2
fi

if [[ $output_dir != /* ]]; then
    output_dir=$PWD/$output_dir
fi

for command_name in install jq makepkg mktemp sed sha256sum tar; do
    command -v "$command_name" >/dev/null || {
        printf 'package-arch.sh: required command not found: %s\n' "$command_name" >&2
        exit 1
    }
done

version=$("$repo_root/scripts/util/project-version.sh")
[[ -n $version ]] || { printf '%s\n' 'package-arch.sh: could not read package version' >&2; exit 1; }

minimum_shell_version=$(bash "$repo_root/scripts/util/minimum-shell-version.sh")

case $(uname -m) in
    x86_64|aarch64) architecture=$(uname -m) ;;
    *) printf 'package-arch.sh: unsupported architecture: %s\n' "$(uname -m)" >&2; exit 1 ;;
esac

work_dir=$(mktemp -d --tmpdir lensguard-arch.XXXXXX)
cleanup() {
    rm -rf -- "$work_dir"
}
trap cleanup EXIT

stage_root=$work_dir/root
"$repo_root/scripts/package/stage-system-package.sh" \
    --root "$stage_root" \
    --daemon-path /usr/lib/lensguard/camera-monitor
tar -C "$work_dir" -czf "$work_dir/lensguard-root.tar.gz" root
archive_sha256=$(sha256sum "$work_dir/lensguard-root.tar.gz" | awk '{ print $1 }')
sed \
    -e "s|@VERSION@|$version|g" \
    -e "s|@MIN_GNOME_SHELL@|$minimum_shell_version|g" \
    -e "s|@ARCHITECTURE@|$architecture|g" \
    -e "s|@SHA256@|$archive_sha256|g" \
    "$repo_root/packaging/arch/PKGBUILD.in" > "$work_dir/PKGBUILD"
install -m 0644 -- "$repo_root/packaging/arch/lensguard.install" \
    "$work_dir/lensguard.install"

(
    cd "$work_dir"
    PKGDEST="$PWD" makepkg --noconfirm --cleanbuild --nodeps
)
mkdir -p -- "$output_dir"
mapfile -t packages < <(find "$work_dir" -maxdepth 1 -type f \
    -name "lensguard-$version-*-$architecture.pkg.tar.*" ! -name '*.sig')
[[ ${#packages[@]} -eq 1 ]] || {
    printf 'package-arch.sh: expected one package, found %s\n' "${#packages[@]}" >&2
    exit 1
}
find "$output_dir" -maxdepth 1 -type f \
    \( -name "lensguard-$version-*.pkg.tar.*" \
    -o -name "lensguard-debug-$version-*.pkg.tar.*" \) -delete
install -m 0644 -- "${packages[0]}" "$output_dir/$(basename -- "${packages[0]}")"
install -m 0644 -- "$work_dir/PKGBUILD" "$output_dir/lensguard-$version-PKGBUILD"
install -m 0644 -- "$work_dir/lensguard.install" "$output_dir/lensguard.install"

service_work=$work_dir/service
service_stage_root=$service_work/root
"$repo_root/scripts/package/stage-system-package.sh" \
    --root "$service_stage_root" \
    --daemon-path /usr/lib/lensguard/camera-monitor \
    --package-name lensguard-service \
    --service-only
tar -C "$service_work" -czf "$service_work/lensguard-service-root.tar.gz" root
service_archive_sha256=$(sha256sum "$service_work/lensguard-service-root.tar.gz" | \
    awk '{ print $1 }')
sed \
    -e "s|@VERSION@|$version|g" \
    -e "s|@ARCHITECTURE@|$architecture|g" \
    -e "s|@SHA256@|$service_archive_sha256|g" \
    "$repo_root/packaging/arch/PKGBUILD.service.in" > "$service_work/PKGBUILD"
install -m 0644 -- "$repo_root/packaging/arch/lensguard.install" \
    "$service_work/lensguard-service.install"
(
    cd "$service_work"
    PKGDEST="$PWD" makepkg --noconfirm --cleanbuild --nodeps
)
mapfile -t service_packages < <(find "$service_work" -maxdepth 1 -type f \
    -name "lensguard-service-$version-*-$architecture.pkg.tar.*" ! -name '*.sig')
[[ ${#service_packages[@]} -eq 1 ]] || {
    printf 'package-arch.sh: expected one service package, found %s\n' \
        "${#service_packages[@]}" >&2
    exit 1
}
find "$output_dir" -maxdepth 1 -type f \
    \( -name "lensguard-service-$version-*.pkg.tar.*" \
    -o -name "lensguard-service-debug-$version-*.pkg.tar.*" \) -delete
install -m 0644 -- "${service_packages[0]}" \
    "$output_dir/$(basename -- "${service_packages[0]}")"
install -m 0644 -- "$service_work/PKGBUILD" \
    "$output_dir/lensguard-service-$version-PKGBUILD"
install -m 0644 -- "$service_work/lensguard-service.install" \
    "$output_dir/lensguard-service.install"
printf '%s\n' "Created full and service-only Arch packages in $output_dir"
