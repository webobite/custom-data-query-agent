#!/usr/bin/env bash
# Runs the Python server's test suite, unchanged, against the Rust services.
#   parity/run.sh split      # query and gateway as separate processes
#   parity/run.sh allinone   # one binary
# Build first: cargo build --bins (or set CDQ_BIN_DIR to a release build).
set -euo pipefail
cd "$(dirname "$0")/.."
mode="${1:-split}"
rm -rf parity/tests
cp -r mcp-server-python/tests parity/tests
# Prove the copies are byte-for-byte the originals.
diff -r mcp-server-python/tests parity/tests
cd parity
PARITY_MODE="$mode" python -m pytest -q -p no:cacheprovider tests
