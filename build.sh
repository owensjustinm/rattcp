#!/usr/bin/env bash
# Builds rattcp with `rattle build --unproved`, without Bazel for rattcp itself.
#
#   ./build.sh          release build (-O3)  -> build/rattcp
#   ./build.sh dev      quick dev build      -> build/rattcp
#
# RATTLE_HOME is Rattle's folder (the one holding build/rattle and library/).
# The standard library's .rti files are built once with Bazel if missing.
#
# Note: --unproved checks no proofs, so none of Rattle's guarantees apply.

set -euo pipefail

die() { echo "build.sh: error: $*" >&2; exit 1; }

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RATTLE_HOME="${RATTLE_HOME:?set RATTLE_HOME to the rattle/ folder of your Rattle checkout (it holds build/rattle and library/)}"
CRATES=(core os access heap global alloc std)

mode="${1:-release}"
case "$mode" in
    release) level=(-O3) ;;
    dev) level=() ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) die "unknown mode '$mode' (expected 'dev' or nothing)" ;;
esac

[ -d "$RATTLE_HOME" ] || die "RATTLE_HOME=$RATTLE_HOME is not a folder; set RATTLE_HOME to Rattle's checkout"
RATTLE="$RATTLE_HOME/build/rattle"
[ -x "$RATTLE" ] || die "$RATTLE not found; bootstrap the Rattle compiler first (see Rattle's README, 'Building from source')"
[ -f "$REPO/src/main.rs" ] || die "$REPO/src/main.rs not found"

LIB="$RATTLE_HOME/bazel-bin/library"
if [ ! -f "$LIB/std/std.rti" ]; then
    command -v bazel >/dev/null 2>&1 \
        || die "the library's .rti files are missing and 'bazel' is not on PATH; install Bazelisk as 'bazel'"
    echo "build.sh: building the Rattle library's code (once; this checks no proofs)..." >&2
    targets=()
    for c in "${CRATES[@]}"; do targets+=("//library/$c"); done
    (cd "$RATTLE_HOME" && bazel build --output_groups=code "${targets[@]}") \
        || die "bazel failed to build the library"
fi

inputs=()
for c in "${CRATES[@]}"; do
    [ -f "$LIB/$c/$c.rti" ] || die "$LIB/$c/$c.rti is missing after the library build"
    inputs+=("$c=$LIB/$c/$c.rti")
done
library_crates="$(IFS=,; echo "${CRATES[*]}")"

mkdir -p "$REPO/build"
echo "build.sh: compiling rattcp ($mode)..." >&2
"$RATTLE" build --unproved ${level[@]+"${level[@]}"} \
    --crate-name rattcp --output "$REPO/build/rattcp" \
    --library-crates "$library_crates" \
    "${inputs[@]}" \
    "rattcp=$REPO/src/main.rs,core,std"
echo "build.sh: built $REPO/build/rattcp" >&2
