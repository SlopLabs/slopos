#!/usr/bin/env bash
set -euo pipefail

# Hold the Go toolchain to what `tools/run_tests/` needs. Go is the host's
# own: scripts/host_tools.sh names what installs it and installs nothing.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

"$SCRIPT_DIR/host_tools.sh" require ensure_go go

# Pre-download module dependencies so the first `go build` is offline-friendly.
# Cheap when cache is warm.
( cd "${REPO_ROOT}/tools/run_tests" && go mod download ) || {
    echo "ensure_go: \`go mod download\` failed in tools/run_tests" >&2
    exit 1
}
