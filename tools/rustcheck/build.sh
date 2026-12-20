#!/usr/bin/env bash
# Builds rattcp with plain rustc, for checking its logic without a Rattle compiler.
#
# rattcp's source is in Rattle's Rust dialect, which rustc accepts except for three
# things from Rattle's standard library: `std::os::linux` (one thin wrapper for each
# system call), `std::signal` (a signalfd) and `std::io::write_all`. This copies the
# source, points those three at shim.rs, which makes the same system calls, and
# compiles the result. The binary it writes is NOT the product: only a Rattle build is.
#
#   tools/rustcheck/build.sh        ->  build/rustcheck/rattcp-rs

set -euo pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="$REPO/build/rustcheck"
rm -rf "$OUT/src"
mkdir -p "$OUT/src"
cp "$REPO"/src/*.rs "$OUT/src/"
cp "$REPO/tools/rustcheck/shim.rs" "$OUT/src/shim.rs"
sed -i 's/std::os::linux/crate::shim::linux/g; s/std::signal/crate::shim::signal/g; s/std::io::write_all(/crate::shim::write_all(/g' "$OUT"/src/*.rs
sed -i 's/^mod args;/mod shim;\nmod args;/' "$OUT/src/main.rs"
# Overflow checks and abort-on-panic mirror Rattle, where both end the process.
rustc --edition 2024 -O -C overflow-checks=on -C panic=abort -A warnings "$OUT/src/main.rs" -o "$OUT/rattcp-rs"
echo "built $OUT/rattcp-rs (rustc; not a Rattle build)"
