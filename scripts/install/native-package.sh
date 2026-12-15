#!/usr/bin/env bash

native_package_type() {
    # Packaging tools can coexist. Ask which database owns the base system.
    local path
    for path in /usr/lib/os-release /usr/bin/bash /bin/bash; do
        if rpm -qf "$path" &>/dev/null; then
            echo rpm
        elif dpkg-query -S "$path" &>/dev/null; then
            echo deb
        elif pacman -Qo "$path" &>/dev/null; then
            echo arch
        else
            continue
        fi
        return 0
    done
    return 1
}

check_package_tools() {
    local tool
    local -a tools
    case $1 in
        rpm) tools=(rpmbuild rpm dnf) ;;
        deb) tools=(dpkg-deb dpkg-query apt-get) ;;
        arch) tools=(makepkg pacman) ;;
    esac
    for tool in sudo jq "${tools[@]}"; do
        if ! command -v "$tool" >/dev/null; then
            printf 'Cannot install the %s package. Missing command: %s\n' "$1" "$tool" >&2
            return 1
        fi
    done
}

installed_version() {
    case $1 in
        rpm) rpm -q --qf '%{VERSION}-%{RELEASE}.%{ARCH}' lensguard ;;
        deb) dpkg-query -W -f='${Version}' lensguard ;;
        arch) pacman -Q lensguard | awk '{print $2}' ;;
    esac
}

install_native_package() {
    local before candidate after package_type=$1 output_dir=$2 version=$3
    local -a packages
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
        return 1
    fi

    local file=${packages[0]}
    case $package_type in
        rpm) candidate=$(rpm -qp --qf '%{VERSION}-%{RELEASE}.%{ARCH}' "$file") ;;
        deb) candidate=$(dpkg-deb -f "$file" Version) ;;
        arch) candidate=$(pacman -Qp "$file" | awk '{print $2}') ;;
    esac
    if [[ -z $candidate ]]; then
        printf 'Could not read the package version from %s.\n' "$file" >&2
        return 1
    fi
    before=$(installed_version "$package_type" 2>/dev/null || true)
    printf 'LensGuard package: installed %s, built %s\n' "${before:-none}" "$candidate"
    case $package_type in
        rpm)
            if [[ $before == "$candidate" ]]; then
                # The RPM was built locally. Keep digest checks for this reinstall.
                sudo rpm -U --replacepkgs --nosignature "$file"
            else
                sudo dnf --setopt=localpkg_gpgcheck=0 install "$file"
            fi
            ;;
        deb) sudo apt-get install --reinstall "$file" ;;
        arch) sudo pacman -U "$file" ;;
    esac
    after=$(installed_version "$package_type" || true)
    if [[ $after != "$candidate" ]]; then
        printf 'Expected LensGuard %s after installation, found %s.\n' "$candidate" "${after:-none}" >&2
        return 1
    fi
    printf 'Installed LensGuard %s\n' "$after"
}
