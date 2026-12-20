#!/usr/bin/env bash
# Ground-truth test matrix for `rattcp --diagnose`.
#
# Each run builds its own client - router - router - server topology in network
# namespaces, applies one known limiter with tc, runs `rattcp --diagnose`
# across it, and compares the tool's last output line
#
#   DIAG verdict=<slug> confidence=<...> rate_bps=<n> burst_bytes=<n> qdelay_us=<n> flow=<...>
#
# with what was configured.  See README.md for the cases and their caveats.
#
#   ./run.sh                       every case once
#   ./run.sh -n 20 -j 8            20 runs per case, 8 at a time (the acceptance matrix)
#   ./run.sh -c policer -c shaper  only these cases (repeatable; shell patterns allowed)
#   ./run.sh --list                the cases, with ground truth and expected verdicts
#   ./run.sh --dry                 no namespaces, no root: run the stub (or -b BINARY)
#                                  directly, to test the harness itself
#
# Options:
#   -b, --bin FILE        rattcp binary (default ../../build/rattcp; with --dry: ./stub.sh)
#   -c, --case PATTERN    case filter, repeatable
#   -n, --repeat N        runs per case (default 1)
#   -j, --jobs N          runs in parallel (default 4)
#   -o, --out DIR         output directory (default ./out/<timestamp>)
#   -t, --timeout SECS    per-run limit for the client (default 180)
#       --max-rate RATE   passed to the client as --diagnose-max-rate
#       --layer ip|payload   which bytes the tool's rate_bps and burst_bytes count:
#                         ip (default) = whole IP packets; payload = UDP payload only
#       --datagram LEN    UDP payload bytes per probe datagram (default 1200), used
#                         to convert each limiter's configured rate to that layer
#       --keep            on failure leave that run's namespaces up and print how to enter them
#       --dry             see above
#       --list            see above
#
# Needs root through `sudo -n` (not with --dry).  Namespaces are named
# rd<pid>x<slot>{c,a,b,s}; their interfaces exist only inside them.  Everything
# is removed on exit, including on Ctrl-C.
# Exit status: 0 all passed (skips allowed), 1 a run failed or errored, 2 usage.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$HERE/lib.sh"

BIN=; OUT=; REPEAT=1; JOBS=4; TMO=180; MAXRATE=; KEEP=0; DRY=0; LIST=0; FILTERS=(); LAYER=ip; DGRAM=1200
usage() { sed -n '2,40p' "$0" | sed 's/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
    case $1 in
        -b|--bin) BIN=$2; shift 2 ;;
        -c|--case) FILTERS+=("$2"); shift 2 ;;
        -n|--repeat) REPEAT=$2; shift 2 ;;
        -j|--jobs) JOBS=$2; shift 2 ;;
        -o|--out) OUT=$2; shift 2 ;;
        -t|--timeout) TMO=$2; shift 2 ;;
        --max-rate) MAXRATE=$2; shift 2 ;;
        --layer) LAYER=$2; shift 2 ;;
        --datagram) DGRAM=$2; shift 2 ;;
        --keep) KEEP=1; shift ;;
        --dry) DRY=1; shift ;;
        --list) LIST=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "run.sh: unknown argument '$1' (try --help)" >&2; exit 2 ;;
    esac
done
case "$REPEAT$JOBS$TMO$DGRAM" in *[!0-9]*|'') echo "run.sh: -n, -j, -t and --datagram take whole numbers" >&2; exit 2 ;; esac
case $LAYER in ip|payload) ;; *) echo "run.sh: --layer is ip or payload" >&2; exit 2 ;; esac
[ "$REPEAT" -ge 1 ] && [ "$JOBS" -ge 1 ] || { echo "run.sh: -n and -j must be at least 1" >&2; exit 2; }

# A limiter configured for RATE bit/s counts (IP packet + RATE_OVH) bytes per
# packet.  truth VALUE OVH -> the same quantity in the layer the tool reports,
# for probe datagrams of DGRAM payload bytes (IPv4 + UDP headers = 28 bytes).
truth() { awk -v v="$1" -v o="$2" -v l="$DGRAM" -v layer="$LAYER" \
    'BEGIN { n = (layer == "payload") ? l : l + 28; printf "%d", v * n / (l + 28 + o) }'; }

CASES=()
for c in $ALL_CASES; do
    if [ ${#FILTERS[@]} -eq 0 ]; then CASES+=("$c"); continue; fi
    for f in "${FILTERS[@]}"; do case $c in $f) CASES+=("$c"); break ;; esac; done
done
[ ${#CASES[@]} -gt 0 ] || { echo "run.sh: no case matches; see --list" >&2; exit 2; }

if [ "$LIST" = 1 ]; then
    printf '%-20s %-10s %-8s %-9s %-9s %-30s %s\n' CASE RATE BURST QDELAY_US FLOW 'ACCEPTED VERDICTS' 'GROUND TRUTH'
    for c in "${CASES[@]}"; do
        load_case "$c"
        tr=0; tb=0; [ "$RATE" != 0 ] && tr=$(truth "$RATE" "$RATE_OVH"); [ "$BURST" != 0 ] && tb=$(truth "$BURST" 0)
        printf '%-20s %-10s %-8s %-9s %-9s %-30s %s%s\n' "$c" "$tr" "$tb" "$QDELAY" "${FLOW:--}" "$EXPECT" "$WHY" \
            "${NEEDS:+ [needs tcp_$NEEDS loaded]}"
    done
    echo; echo "rate and burst are at the $LAYER layer for ${DGRAM}-byte datagrams (--layer, --datagram)"
    echo "tolerances: rate ${RATE_TOL}%, burst ${BURST_TOL}%, queue delay ${QDELAY_TOL}%; 0 = not checked"
    exit 0
fi

[ -n "$BIN" ] || { [ "$DRY" = 1 ] && BIN="$HERE/stub.sh" || BIN="$HERE/../../build/rattcp"; }
BIN="$(readlink -f "$BIN")"
[ -x "$BIN" ] || { echo "run.sh: $BIN is not an executable file (build rattcp, or pass -b)" >&2; exit 2; }
if [ "$DRY" = 0 ]; then
    $SUDO true 2>/dev/null || { echo "run.sh: needs root through '$SUDO' (or use --dry)" >&2; exit 2; }
    for t in ip tc ethtool; do command -v $t >/dev/null || { echo "run.sh: $t not found" >&2; exit 2; }; done
fi
OUT="${OUT:-$HERE/out/$(date +%Y%m%d-%H%M%S)}"
mkdir -p "$OUT" || exit 2
OUT="$(readlink -f "$OUT")"; REG="$OUT/.ns"; mkdir -p "$REG"
RES="$OUT/results.tsv"
printf 'case\trep\tstatus\tverdict\tconfidence\trate_bps\tburst_bytes\tqdelay_us\tflow\tsecs\treason\tlog\n' > "$RES"

# ------------------------------------------------------------------ judging

# within VALUE TRUTH PERCENT
within() { awk -v v="$1" -v t="$2" -v p="$3" 'BEGIN { d = v - t; if (d < 0) d = -d; exit !(d * 100 <= t * p) }'; }

# judge LOG RC -> sets ST and the parsed fields.  ST: PASS, FAIL or ERROR.
judge() {
    local log=$1 rc=$2 line kv ok=0 e
    V=- CONF=- R=- B=- Q=- F=- REASON=
    line=$(grep -v '^[[:space:]]*$' "$log" | tail -1)
    case $line in
        "DIAG "*) ;;
        *) ST=ERROR
           if [ "$rc" = 124 ] || [ "$rc" = 137 ]; then REASON="timed out after ${TMO}s"
           else REASON="no DIAG line last (exit $rc)"; fi
           return ;;
    esac
    for kv in ${line#DIAG }; do
        case $kv in
            verdict=*) V=${kv#*=} ;; confidence=*) CONF=${kv#*=} ;;
            rate_bps=*) R=${kv#*=} ;; burst_bytes=*) B=${kv#*=} ;;
            qdelay_us=*) Q=${kv#*=} ;; flow=*) F=${kv#*=} ;;
        esac
    done
    case "$V" in policer|shaper|shallow|rwnd-limited|sndbuf-limited|app-limited|host-limited|locally-paced|congestion|random-loss|variable|no-limit|inconclusive) ;;
        *) ST=ERROR REASON="unknown verdict '$V'"; return ;; esac
    case "$CONF" in high|moderate|consistent|inconclusive) ;; *) ST=ERROR REASON="unknown confidence '$CONF'"; return ;; esac
    case "$R$B$Q" in *[!0-9]*|'') ST=ERROR REASON="rate, burst or qdelay is not a whole number"; return ;; esac
    case "$F" in per-flow|aggregate|unknown) ;; *) ST=ERROR REASON="unknown flow '$F'"; return ;; esac
    if [ "$rc" != 0 ]; then ST=ERROR REASON="DIAG line printed but exit status $rc"; return; fi
    for e in $EXPECT; do [ "$e" = "$V" ] && ok=1; done
    if [ $ok = 0 ]; then ST=FAIL REASON="verdict $V, expected: $EXPECT"; return; fi
    ST=PASS
    local tr tb
    case $V in policer|shaper|shallow)
        if [ "$RATE" != 0 ]; then tr=$(truth "$RATE" "$RATE_OVH")
            within "$R" "$tr" "$RATE_TOL" || { ST=FAIL REASON="rate $R not within ${RATE_TOL}% of $tr ($LAYER layer)"; }; fi ;;
    esac
    if [ $ST = PASS ] && [ "$V" = policer ] && [ "$BURST" != 0 ]; then tb=$(truth "$BURST" 0)
        within "$B" "$tb" "$BURST_TOL" || { ST=FAIL REASON="burst $B not within ${BURST_TOL}% of $tb ($LAYER layer)"; }; fi
    if [ $ST = PASS ] && [ "$V" = shaper ] && [ "$QDELAY" != 0 ] && ! within "$Q" "$QDELAY" "$QDELAY_TOL"; then
        ST=FAIL REASON="queue delay $Q us not within ${QDELAY_TOL}% of $QDELAY"; fi
    if [ $ST = PASS ] && [ -n "$FLOW" ] && [ "$F" != "$FLOW" ]; then
        ST=FAIL REASON="flow $F, expected $FLOW"; fi
}

# ------------------------------------------------------------------ one run
run_one() {     # run_one CASE REP SLOT
    local c=$1 rep=$2 t0=$SECONDS rc=0 host=$SERVER_IP srvrole=s run=as_user
    N="rd$$x$3"; LOGBASE="$OUT/$c.$rep"; local log="$LOGBASE.client.log"
    load_case "$c"
    local args=(--diagnose --plain)
    [ -n "$MAXRATE" ] && args+=(--diagnose-max-rate "$MAXRATE")
    # shellcheck disable=SC2206
    args+=($CLIENT_ARGS)
    if [ "$NEEDS" = bbr ] && [ "$DRY" = 0 ] && ! have_bbr; then
        printf '%s\t%s\tSKIP\t-\t-\t-\t-\t-\t-\t0\ttcp_bbr is not loaded (the harness never loads it)\t-\n' "$c" "$rep" >> "$RES"
        return
    fi
    if [ "$DRY" = 1 ]; then
        DIAGTEST_CASE=$c DIAGTEST_REP=$rep timeout "$TMO" "$BIN" "${args[@]}" "$host" > "$log" 2>&1; rc=$?
    else
        trap 'ns_teardown; exit 130' INT TERM
        # bbr is not in tcp_allowed_congestion_control, so only root may select it
        [ "$NEEDS" = bbr ] && run=in_ns
        if [ "$TOPO" = loopback ]; then topo_loopback > "$LOGBASE.setup.log" 2>&1; host=127.0.0.1; srvrole=c
        else { topo_up "$DELAY" "$OFFLOAD" && case_setup; } > "$LOGBASE.setup.log" 2>&1; fi
        if [ -s "$LOGBASE.setup.log" ]; then       # tc and ip are silent when they succeed
            ns_teardown
            printf '%s\t%s\tERROR\t-\t-\t-\t-\t-\t-\t%s\tsetup failed: %s\t%s\n' "$c" "$rep" $((SECONDS-t0)) \
                "$(head -1 "$LOGBASE.setup.log" | tr '\t' ' ')" "$LOGBASE.setup.log" >> "$RES"
            return
        fi
        $run $srvrole "$BIN" -S --plain > "$LOGBASE.server.log" 2>&1 &
        local i; for i in $(seq 1 50); do
            in_ns $srvrole ss -Hltn 2>/dev/null | grep -q ':5100 ' && break; sleep 0.1; done
        declare -F case_bg >/dev/null && case_bg
        $run c env DIAGTEST_CASE="$c" DIAGTEST_REP="$rep" STUB_MODE="${STUB_MODE:-good}" timeout "$TMO" "$BIN" "${args[@]}" "$host" > "$log" 2>&1; rc=$?
        { echo "### a1 qdisc"; in_ns a tc -s qdisc show dev a1
          echo "### a0 ingress"; in_ns a tc -s filter show dev a0 ingress
          echo "### b0 ingress"; in_ns b tc -s filter show dev b0 ingress; } > "$LOGBASE.tc.log" 2>&1
    fi
    judge "$log" "$rc"
    if [ "$DRY" = 0 ]; then
        if [ "$KEEP" = 1 ] && [ "$ST" != PASS ]; then
            echo "kept: $c run $rep -> sudo ip netns exec ${N}c bash   (also ${N}a ${N}b ${N}s)" >&2
            rm -f "$REG/${N}"?         # forget them, so the exit cleanup leaves them alone
        else ns_teardown; fi
    fi
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$c" "$rep" "$ST" "$V" "$CONF" "$R" "$B" "$Q" "$F" \
        $((SECONDS-t0)) "$REASON" "$log" >> "$RES"
    printf '  %-20s #%-3s %-5s %s %s %s\n' "$c" "$rep" "$ST" "$V" "$CONF" "${REASON:+- $REASON}"
}

cleanup_all() {
    local f n
    trap '' INT TERM
    [ "$DRY" = 1 ] && return
    for n in $(jobs -p); do kill "$n" 2>/dev/null; done
    wait 2>/dev/null
    for f in "$REG"/*; do [ -e "$f" ] || continue; n=$(basename "$f"); N="${n%?}" ns_teardown; done
}
trap 'cleanup_all; exit 130' INT TERM
trap cleanup_all EXIT

echo "rattcp --diagnose matrix: ${#CASES[@]} case(s) x $REPEAT, $JOBS at a time, binary $BIN"
echo "output: $OUT"
slot=0
for rep in $(seq 1 "$REPEAT"); do
    for c in "${CASES[@]}"; do
        while [ "$(jobs -rp | wc -l)" -ge "$JOBS" ]; do wait -n; done
        slot=$((slot+1))
        run_one "$c" "$rep" "$slot" &
    done
done
wait

# ------------------------------------------------------------------ summary
echo
awk -F'\t' -v OFS='\t' -v ord="${CASES[*]}" 'BEGIN { k = split(ord, order, " ") }
    NR > 1 {
        n[$1]++; s[$1, $3]++
        if ($3 == "FAIL" && $5 == "high") hw[$1]++
        if ($3 != "PASS" && $3 != "SKIP") bad++
        if ($3 == "FAIL" && $5 == "high") hwt++
        v[$1] = v[$1] ? v[$1] : ""; cnt[$1, $4]++; if (!(($1, $4) in vs)) { vs[$1, $4]; v[$1] = v[$1] " " $4 }
    }
    END {
        printf "%-20s %4s %4s %4s %5s %4s %10s  %s\n", "CASE", "RUNS", "PASS", "FAIL", "ERROR", "SKIP", "HIGH-WRONG", "VERDICTS"
        for (i = 1; i <= k; i++) { c = order[i]; vv = ""
            m = split(v[c], a, " "); for (j = 1; j <= m; j++) vv = vv a[j] "x" cnt[c, a[j]] " "
            printf "%-20s %4d %4d %4d %5d %4d %10d  %s\n", c, n[c], s[c, "PASS"], s[c, "FAIL"], s[c, "ERROR"], s[c, "SKIP"], hw[c], vv }
        printf "\nwrong verdicts given with high confidence: %d (acceptance: 0)\n", hwt
        for (i = 1; i <= k; i++) { c = order[i]
            if (c ~ /^(policer|shaper)/ && n[c] - s[c, "SKIP"] > 0) {
                p = 100 * s[c, "PASS"] / (n[c] - s[c, "SKIP"])
                printf "%-20s %5.1f%% correct (acceptance: 90%%)%s\n", c, p, p < 90 ? "  <-- below" : "" } }
        exit bad ? 1 : 0
    }' "$RES" | tee "$OUT/summary.txt"
rc=${PIPESTATUS[0]}
echo; echo "results: $RES"
exit "$rc"
