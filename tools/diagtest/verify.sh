#!/usr/bin/env bash
# Checks that each case's limiter really does what lib.sh claims, using only
# rattcp's ordinary TCP and UDP tests (no --diagnose needed), ping, and tc's own
# counters.  Prints the evidence; judging it is left to the reader (README.md
# records one verified run).
#
#   ./verify.sh [-b BINARY] [-o OUTDIR] [-u UDP_RATE] [-p PROBE_BPS] [case ...]   default: every case
#
# For each case it prints: the round-trip time by ping; udpprobe.py's own
# measurement (bytes delivered before the first loss, rate after it, one-way
# delay), which does not involve rattcp at all; rattcp's ordinary UDP test at
# UDP_RATE and TCP tests with 1 and 4 streams; and tc's counters.
#
# Needs root through `sudo -n`.  Creates only namespaces named rv<pid>x<n>{c,a,b,s}
# and removes them on exit.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$HERE/lib.sh"
BIN="$HERE/../../build/rattcp"; OUT=; UDP_RATE=100m; PROBE_RATE=100000000
while getopts b:o:u:p: o; do case $o in b) BIN=$OPTARG;; o) OUT=$OPTARG;; u) UDP_RATE=$OPTARG;; p) PROBE_RATE=$OPTARG;; *) exit 2;; esac; done
shift $((OPTIND-1))
BIN="$(readlink -f "$BIN")"; [ -x "$BIN" ] || { echo "no binary: $BIN" >&2; exit 2; }
OUT="${OUT:-$(mktemp -d)}"; mkdir -p "$OUT"; REG="$OUT/.ns"; mkdir -p "$REG"
CASES="${*:-$ALL_CASES}"
cleanup() { for f in "$REG"/*; do [ -e "$f" ] || continue; n=$(basename "$f"); N="${n%?}" ns_teardown; done; }
trap 'cleanup; exit 130' INT TERM; trap cleanup EXIT

one() {     # one <case> <slot>
    local c=$1; N="rv$$x$2"; LOGBASE="$OUT/$c"
    load_case "$c" || { echo "unknown case $c"; return; }
    echo "=== $c: $WHY"
    if [ "$NEEDS" = bbr ] && ! have_bbr; then echo "SKIP: tcp_bbr is not loaded"; return; fi
    local host=$SERVER_IP
    if [ "$TOPO" = loopback ]; then topo_loopback; host=127.0.0.1
    else topo_up "$DELAY" "$OFFLOAD" || return; case_setup; fi
    as_user "$([ "$TOPO" = loopback ] && echo c || echo s)" "$BIN" -S --plain > "$LOGBASE.srv.log" 2>&1 &
    sleep 0.7
    declare -F case_bg >/dev/null && case_bg
    if [ "$TOPO" != loopback ]; then
        echo "--- ping (expect about ${DELAY} ms round trip)"
        in_ns c ping -c 5 -i 0.2 -q "$host" | tail -2
    fi
    if [ "$TOPO" != loopback ]; then
        # the independent probe goes first, while any token bucket is still full
        echo "--- independent probe (udpprobe.py), ${PROBE_RATE} bit/s of IP bytes for 5 s"
        as_user s python3 -I "$HERE/udpprobe.py" recv 6000 8 > "$LOGBASE.probe.out" & local rp=$!
        sleep 0.5; as_user c python3 -I "$HERE/udpprobe.py" send "$host" 6000 "$PROBE_RATE" 5
        wait $rp 2>/dev/null; tr ' ' '\n' < "$LOGBASE.probe.out" | grep -v '^PROBE$' | paste -sd' ' | fold -s -w 150
        sleep 3
    fi
    echo "--- UDP offered $UDP_RATE for 4 s"
    as_user c "$BIN" --plain -u -R "$UDP_RATE" -T 4 -i 1 "$host" 2>&1 | tail -5
    sleep 3     # let a token bucket refill
    echo "--- TCP 1 stream, 6 s ${CLIENT_ARGS:+($CLIENT_ARGS)}"
    as_user c "$BIN" --plain -T 6 -i 1 ${CLIENT_ARGS/-C bbr/} "$host" 2>&1 | tail -7
    sleep 3
    echo "--- TCP 4 streams, 5 s"
    as_user c "$BIN" --plain -T 5 -i 5 -N 4 "$host" 2>&1 | tail -1
    if [ "$TOPO" != loopback ]; then
        echo "--- tc counters"
        in_ns a tc -s qdisc show dev a1 | sed -n 1,6p
        in_ns a tc -s filter show dev a0 ingress 2>/dev/null | grep -A6 police | grep -E 'police|Sent' | head -4
        in_ns b tc -s filter show dev b0 ingress 2>/dev/null | grep -A6 police | grep -E 'police|Sent' | head -4
    fi
    ns_teardown
}
i=0
for c in $CASES; do i=$((i+1)); ( one "$c" "$i" ) > "$OUT/$c.txt" 2>&1 & done
wait
for c in $CASES; do cat "$OUT/$c.txt"; echo; done
echo "evidence kept in $OUT"
