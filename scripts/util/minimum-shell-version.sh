#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
jq -er '."shell-version" | map(tonumber) | min' "$repo_root/extension/metadata.json"
