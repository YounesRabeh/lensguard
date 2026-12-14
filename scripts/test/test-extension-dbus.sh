#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)

test_root=$(mktemp -d --tmpdir lensguard-extension-dbus.XXXXXX)
cleanup() {
    rm -rf -- "$test_root"
}
trap cleanup EXIT

mkdir -p -- \
    "$test_root/home" \
    "$test_root/config" \
    "$test_root/data" \
    "$test_root/system-data"

# The fake service owns its name directly. Omit service directories so this
# session cannot activate an installed LensGuard daemon or desktop services.
bus_config=$test_root/session.conf
cat > "$bus_config" <<'EOF'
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

env \
    HOME="$test_root/home" \
    XDG_CONFIG_HOME="$test_root/config" \
    XDG_DATA_HOME="$test_root/data" \
    XDG_DATA_DIRS="$test_root/system-data" \
    dbus-run-session --config-file="$bus_config" -- \
    gjs -m "$repo_root/extension/tests/dbusClient.integration.js"
