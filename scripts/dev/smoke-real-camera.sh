#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
archive=${1:-$repo_root/dist/lensguard@younesrabeh.github.io.shell-extension.zip}
daemon=/usr/libexec/lensguard/camera-monitor
if [[ ! -x $daemon ]]; then
    daemon=/usr/lib/lensguard/camera-monitor
fi
test_dir=$(mktemp -d --tmpdir lensguard-real-camera.XXXXXX)
log_file=$test_dir/shell.log
trap 'rm -rf -- "$test_dir"' EXIT

if [[ ! -x $daemon ]]; then
    printf '%s\n' 'Install the full native LensGuard package with make install-local first.' >&2
    exit 1
fi

if [[ ! -s $archive ]]; then
    printf '%s\n' "extension archive not found: $archive" >&2
    exit 1
fi

version=$("$repo_root/scripts/util/project-version.sh")
if [[ $("$daemon" --version) != "camera-monitor $version" ]]; then
    printf 'Install the native LensGuard %s package before testing this checkout.\n' "$version" >&2
    exit 1
fi

# Keep the test daemon on a private bus without system D-Bus service activation.
cat > "$test_dir/session.conf" <<'EOF'
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
EOF

# shellcheck disable=SC2016 # The inner bash process expands these expressions.
dbus-run-session --config-file="$test_dir/session.conf" -- bash -c '
    set -euo pipefail
    daemon=$1
    archive=$2
    test_script=$3
    log_file=$4

    "$daemon" --log-level info run &
    daemon_pid=$!
    # shellcheck disable=SC2016 # daemon_pid belongs to the inner bash process.
    trap '\''kill -TERM "$daemon_pid" 2>/dev/null || true; wait "$daemon_pid" 2>/dev/null || true'\'' EXIT

    env GSETTINGS_BACKEND=memory gnome-shell-test-tool \
        --headless \
        --disable-animations \
        --extension "$archive" \
        "$test_script" 2>&1 | tee "$log_file"
' lensguard-real-camera \
    "$daemon" \
    "$archive" \
    "$repo_root/extension/tests/gnomeRealCameraSmoke.js" \
    "$log_file"

if rg -q 'Script failed:|Failed to load extension|Extension lensguard.*: Error|Extension .* had error' "$log_file"; then
    printf '%s\n' 'GNOME real-camera log contains an extension or automation failure.' >&2
    exit 1
fi

if ! rg -q 'LENSGUARD_REAL_CAMERA_ACTIVE' "$log_file" ||
    ! rg -q 'LENSGUARD_REAL_CAMERA_INACTIVE' "$log_file"; then
    printf '%s\n' 'GNOME real-camera test did not observe both camera transitions.' >&2
    exit 1
fi

printf '%s\n' 'GNOME Shell real-camera smoke test passed.'
