#!/usr/bin/env bash
# Proves the crate, proves and runs its tests, and proves the self-checking program.
#
#   RATTLE_HOME=/path/to/rattle-checkout/rattle ./check.sh
#
# RATTLE_HOME is the rattle/ folder of a Rattle checkout whose compiler has been
# bootstrapped (it holds build/rattle). Needs Bazelisk on PATH as `bazel`.
# Exit status 0 means that every contract, invariant, lemma and test checked.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
home="${RATTLE_HOME:?set RATTLE_HOME to the rattle/ folder of your Rattle checkout}"
[ -x "$home/build/rattle" ] || { echo "check.sh: $home/build/rattle not found; bootstrap Rattle first" >&2; exit 1; }
rc=()
[ -f "$home/user.bazelrc" ] && rc=(--bazelrc="$home/user.bazelrc")
bazel "${rc[@]}" test --override_module=rattle="$home" //:diagmath //:diagmath_test //selfcheck
bazel-bin/selfcheck/selfcheck
echo "check.sh: all proofs checked, tests passed, selfcheck exited $?"
