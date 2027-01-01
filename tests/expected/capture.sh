#!/bin/bash
# Record the reference `go`'s stdout for the named parity-scripts programs, which
# tests/expected_output.rs compares go-rs against without needing a toolchain.
#   Usage: bash tests/expected/capture.sh name...     (GORS_PARITY_GO picks the go)
set -eu
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
for name in "$@"; do
  "${GORS_PARITY_GO:-go}" run "$ROOT/parity-scripts/$name.go" >"$ROOT/tests/expected/$name.txt"
done
