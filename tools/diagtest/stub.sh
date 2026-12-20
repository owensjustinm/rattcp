#!/usr/bin/env bash
# Stand-in for rattcp, to test the harness without the --diagnose feature.
# As a server (-S) it just waits.  As a client it prints a canned report whose
# last line is a DIAG line for the case named in $DIAGTEST_CASE.
#
#   STUB_MODE=good     (default) the right answer for the case
#   STUB_MODE=wrong    a wrong verdict, given with high confidence
#   STUB_MODE=offrate  the right verdict with the rate 10% off
#   STUB_MODE=garbage  no DIAG line
#   STUB_MODE=fail     a DIAG line, but exit status 1
#   STUB_MODE=hang     never finishes (tests the timeout)
#   STUB_MODE=mixed    wrong on every third repeat ($DIAGTEST_REP)
for a in "$@"; do [ "$a" = -S ] && exec sleep 100000; done
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SUDO=true . "$HERE/lib.sh"
load_case "${DIAGTEST_CASE:-policer}" || { echo "stub: unknown case" >&2; exit 2; }
mode=${STUB_MODE:-good}
[ "$mode" = mixed ] && { [ $(( ${DIAGTEST_REP:-1} % 3 )) = 0 ] && mode=wrong || mode=good; }
# the answer at the IP layer for 1200-byte datagrams, as run.sh expects by default
r=$(( RATE * 1228 / (1228 + RATE_OVH) ))
v=${EXPECT%% *} conf=high b=$BURST q=$QDELAY f=${FLOW:-unknown}
case $mode in
    wrong) [ "$v" = policer ] && v=shaper || v=policer ;;
    offrate) r=$(( r * 11 / 10 )) ;;
    garbage) echo "Diagnosis: something went wrong"; exit 0 ;;
    hang) sleep 100000 ;;
esac
echo "rattcp (stub) diagnose: $*"
echo "Diagnosis (client -> server, case ${DIAGTEST_CASE:-policer})"
echo "  Verdict: $v ($conf confidence)"
echo
echo "DIAG verdict=$v confidence=$conf rate_bps=$r burst_bytes=$b qdelay_us=$q flow=$f"
[ "$mode" = fail ] && exit 1
exit 0
