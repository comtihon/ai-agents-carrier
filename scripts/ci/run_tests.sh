#!/usr/bin/env bash
# run_tests.sh <least> <cargo test arguments>
#
# Runs tests that must not be skipped: fails unless at least <least> of them
# passed. `cargo test` itself is content when a filter matches nothing, as it
# does for a test that is compiled for another platform only.
set -euo pipefail

least=$1
shift
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo test --locked "$@" 2>&1 | tee "$log"
passed=$(awk '/^test result: ok\./ { n += $4 } END { print n + 0 }' "$log")
if [ "$passed" -lt "$least" ]; then
    echo "::error::only $passed of at least $least tests ran: cargo test $*"
    exit 1
fi
