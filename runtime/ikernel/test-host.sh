#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# The fileport tests adapt inside isolated children. Keep the inherited
# limits here so this launcher and a direct cargo test exercise the same code.
echo "ikernel host tests: RLIMIT_NOFILE soft=$(ulimit -Sn) hard=$(ulimit -Hn)"
exec cargo test --locked --manifest-path "$ROOT/Cargo.toml" "$@"
