# Shared by run.sh and verify.sh: the namespace topology and the case matrix.
# Sourced, not run.  Everything it creates lives in network namespaces whose
# names start with the caller's $N (unique per run and slot); interface names
# exist only inside those namespaces, so nothing appears in the host's `ip link`.
#
#   ${N}c  client      c0 10.213.1.2/24
#   ${N}a  router A    a0 10.213.1.1/24   a1 10.213.2.1/24
#   ${N}b  router B    b0 10.213.2.2/24   b1 10.213.3.1/24
#   ${N}s  server      s0 10.213.3.2/24
#
#   client c0 ---- a0 [A] a1 ---- b0 [B] b1 ---- s0 server
#
# Forward (client -> server) data crosses, in order:
#   a0 ingress   where the default policer sits
#   a1 egress    where the qdisc under test sits (tbf, netem loss, netem rate)
#   b0 ingress   where a second policer sits (shaper-then-policer, huge burst)
# The fixed delay is netem on a0 EGRESS, i.e. on the return path only, so the
# round-trip time is DELAY ms while the forward one-way delay starts near zero.

SUDO="${SUDO:-sudo -n}"
SERVER_IP=10.213.3.2
NS_ROLES="c a b s"

# in <role> cmd...   run a command as root inside one of this run's namespaces
in_ns() { local r=$1; shift; $SUDO ip netns exec "${N}${r}" "$@"; }
# as_user <role> cmd...   the same, but as the invoking user (the binary under test)
as_user() { local r=$1; shift; $SUDO ip netns exec "${N}${r}" $SUDO -u "#$(id -u)" -- "$@"; }

# ns_add <role>: record the name BEFORE creating it, so cleanup can never
# delete a namespace this harness did not make, and never leaves one behind.
ns_add() {
    local name="${N}$1"
    if [ -e "/run/netns/$name" ]; then echo "namespace $name already exists; refusing" >&2; return 1; fi
    : > "$REG/$name"
    $SUDO ip netns add "$name"
    $SUDO ip -n "$name" link set lo up
}

# ns_teardown: kill what runs inside OUR namespaces (found by namespace, never
# by name pattern), then delete them.  Safe to call twice.
ns_teardown() {
    local f name pids
    for f in "$REG"/"${N}"?; do
        [ -e "$f" ] || continue
        name=$(basename "$f")
        if [ -e "/run/netns/$name" ]; then
            pids=$($SUDO ip netns pids "$name" 2>/dev/null | tr '\n' ' ')
            [ -n "${pids// /}" ] && $SUDO kill $pids 2>/dev/null
            sleep 0.2
            pids=$($SUDO ip netns pids "$name" 2>/dev/null | tr '\n' ' ')
            [ -n "${pids// /}" ] && $SUDO kill -9 $pids 2>/dev/null
            $SUDO ip netns delete "$name" 2>/dev/null
        fi
        rm -f "$f"
    done
}

no_offload() { in_ns "$1" ethtool -K "$2" tso off gso off gro off >/dev/null 2>&1 || \
               in_ns "$1" ethtool -K "$2" tso off gso off gro off; }

# topo_up <delay_ms> [off|on]: the four namespaces, three veth pairs, routes,
# delay.  Offloads are turned off on every veth end unless the second argument
# is "on": with them on, tc sees 64 KB super-packets, not what a wire carries.
topo_up() {
    local delay=$1 offload=${2:-off} r
    for r in $NS_ROLES; do ns_add "$r" || return 1; done
    $SUDO ip -n "${N}c" link add c0 type veth peer name a0 netns "${N}a"
    $SUDO ip -n "${N}a" link add a1 type veth peer name b0 netns "${N}b"
    $SUDO ip -n "${N}b" link add b1 type veth peer name s0 netns "${N}s"
    $SUDO ip -n "${N}c" addr add 10.213.1.2/24 dev c0
    $SUDO ip -n "${N}a" addr add 10.213.1.1/24 dev a0
    $SUDO ip -n "${N}a" addr add 10.213.2.1/24 dev a1
    $SUDO ip -n "${N}b" addr add 10.213.2.2/24 dev b0
    $SUDO ip -n "${N}b" addr add 10.213.3.1/24 dev b1
    $SUDO ip -n "${N}s" addr add 10.213.3.2/24 dev s0
    for r in c:c0 a:a0 a:a1 b:b0 b:b1 s:s0; do
        $SUDO ip -n "${N}${r%%:*}" link set "${r##*:}" up
        [ "$offload" = on ] || no_offload "${r%%:*}" "${r##*:}"
    done
    $SUDO ip -n "${N}c" route add default via 10.213.1.1
    $SUDO ip -n "${N}s" route add default via 10.213.3.1
    $SUDO ip -n "${N}a" route add 10.213.3.0/24 via 10.213.2.2
    $SUDO ip -n "${N}b" route add 10.213.1.0/24 via 10.213.2.1
    in_ns a sysctl -qw net.ipv4.ip_forward=1        # namespaced: only this router
    in_ns b sysctl -qw net.ipv4.ip_forward=1
    # return-path delay.  The limit is large on purpose: at multi-Gbit/s the
    # ACK stream alone would overflow netem's default 1000-packet queue.
    in_ns a tc qdisc add dev a0 root netem delay "${delay}ms" limit 200000
}

# topo_loopback: one namespace with only lo, for the loopback case.
topo_loopback() { ns_add c; }

# ---------------------------------------------------------------- limiters
# police <role> <dev> <rate> <burst>: token-bucket policer on a device's ingress,
# dropping what exceeds it.  `mtu 2k`: act_police drops any packet larger than
# its mtu (default 2040 bytes) regardless of tokens, so it is stated, and
# offloads are off so that no packet is larger.
police() {
    in_ns "$1" tc qdisc add dev "$2" handle ffff: ingress
    in_ns "$1" tc filter add dev "$2" parent ffff: protocol ip prio 1 matchall \
        action police rate "$3" burst "$4" mtu 2k conform-exceed drop
}

# police_per_flow <role> <dev> <rate> <burst>: 256 independent policers, chosen
# by the low byte of the TCP/UDP source port, so that flows with different
# source ports (all of a test's parallel streams, bar collisions) each get
# their own token bucket.  `match ip sport` assumes a 20-byte IP header.
police_per_flow() {
    local i f; f=$(mktemp)
    for i in $(seq 0 255); do
        echo "filter add dev $2 parent ffff: protocol ip prio 1 u32 match ip sport $i 0x00ff action police rate $3 burst $4 mtu 2k conform-exceed drop"
    done > "$f"
    in_ns "$1" tc qdisc add dev "$2" handle ffff: ingress
    $SUDO ip netns exec "${N}$1" tc -b - < "$f"; rm -f "$f"
}

# ---------------------------------------------------------------- the cases
# Each case sets:
#   DELAY        return-path delay in ms (RTT)            default 10
#   EXPECT       accepted verdict slugs (space separated)
#   RATE         the limiter's configured rate in bit/s, checked (within RATE_TOL %)
#                when the verdict is policer, shaper or shallow     0 = no check
#   RATE_OVH     bytes per packet that the limiter counts beyond the IP packet:
#                0 for `police` on ingress (it sees IP bytes), 14 for tbf and
#                netem on egress (they also count the Ethernet header)
#   OFFLOAD      off (default) | on
#   BURST        ground-truth burst in bytes, checked (BURST_TOL %) when the
#                verdict is policer                                 0 = no check
#   QDELAY       the most a packet can wait in the limiter's queue, in us, checked
#                (QDELAY_TOL %) when the verdict is shaper          0 = no check
#   FLOW         per-flow | aggregate, checked when set
#   CLIENT_ARGS  extra client options
#   NEEDS        "bbr" when the case needs tcp_bbr already loaded
#   WHY          one line: what this case is ground truth for
# and defines case_setup (applies the limiter) and optionally case_bg (starts
# background work inside the namespaces; teardown kills it).
ALL_CASES="unlimited policer policer-smallburst policer-hugeburst shaper shaper-shallow shaper-fqcodel loss-random loss-burst cross-traffic variable shaper-then-policer policer-aggregate policer-perflow rwnd bbr-policer loopback"
RATE_TOL=3 BURST_TOL=20 QDELAY_TOL=25

load_case() {
    DELAY=10 EXPECT= RATE=0 RATE_OVH=0 BURST=0 QDELAY=0 FLOW= CLIENT_ARGS= NEEDS= WHY= TOPO=routed OFFLOAD=off
    case_setup() { :; }
    unset -f case_bg 2>/dev/null
    case "$1" in
    unlimited)
        # Offloads stay on and the delay is 1 ms.  With them off, veth forwarding
        # drops packets at the host's per-CPU backlog above about 2 Gbit/s (a real
        # shallow-buffer bottleneck); with 10 ms of delay the kernel's default
        # 6 MB receive-buffer ceiling caps one stream near 3 Gbit/s (truly
        # receiver-limited).  Any verdict that does not blame the network passes.
        WHY="no limiter on the path: the hosts are the only limit"
        DELAY=1 OFFLOAD=on
        EXPECT="no-limit host-limited app-limited rwnd-limited sndbuf-limited" ;;
    policer)
        WHY="token-bucket policer, 50 Mbit/s, 512000-byte bucket, drops with no queue"
        EXPECT="policer" RATE=50000000 BURST=512000
        case_setup() { police a a0 50mbit 500k; } ;;
    policer-smallburst)
        WHY="policer with a 16 KiB bucket: indistinguishable from a link with almost no buffer"
        EXPECT="shallow policer" RATE=50000000
        case_setup() { police a a0 50mbit 16k; } ;;
    policer-hugeburst)
        WHY="policer whose 400 MiB bucket this test cannot empty, behind a 100 Mbit/s link"
        EXPECT="shaper no-limit" RATE=100000000 RATE_OVH=14
        case_setup() { in_ns a tc qdisc add dev a1 root netem rate 100mbit limit 400
                       police b b0 50mbit 400m; } ;;
    shaper)
        WHY="token-bucket shaper, 50 Mbit/s, queue worth 210 ms (tbf latency 200 ms + its 64 KiB burst)"
        EXPECT="shaper" RATE=50000000 RATE_OVH=14 QDELAY=210000
        case_setup() { in_ns a tc qdisc add dev a1 root tbf rate 50mbit burst 64k latency 200ms; } ;;
    shaper-shallow)
        WHY="shaper with a 15 KiB queue (about 2.4 ms): looks like a small-burst policer"
        EXPECT="shallow policer" RATE=50000000 RATE_OVH=14
        case_setup() { in_ns a tc qdisc add dev a1 root tbf rate 50mbit burst 16k limit 15k; } ;;
    shaper-fqcodel)
        WHY="50 Mbit/s shaper whose queue is managed by fq_codel (AQM)"
        EXPECT="shaper" RATE=50000000 RATE_OVH=14
        case_setup() { in_ns a tc qdisc add dev a1 root handle 1: tbf rate 50mbit burst 64k latency 200ms
                       in_ns a tc qdisc add dev a1 parent 1:1 handle 10: fq_codel; } ;;
    loss-random)
        WHY="independent random loss of 0.1% on the forward path, no rate limit"
        EXPECT="random-loss"
        case_setup() { in_ns a tc qdisc add dev a1 root netem loss 0.1% limit 200000; } ;;
    loss-burst)
        WHY="bursty loss (Gilbert-Elliott: mean burst 3.3 packets, about 0.66% overall)"
        EXPECT="random-loss inconclusive"
        case_setup() { in_ns a tc qdisc add dev a1 root netem loss gemodel 0.2% 30% 100% 0% limit 200000; } ;;
    cross-traffic)
        WHY="a 100 Mbit/s link shared with two competing TCP flows"
        EXPECT="congestion"
        case_setup() { in_ns a tc qdisc add dev a1 root netem rate 100mbit limit 400; }
        case_bg() {     # a second rattcp pair on other ports, for the whole run
            as_user s "$BIN" -S --plain -P 5300 -p 5301 > "$LOGBASE.cross-srv.log" 2>&1 &
            sleep 0.7
            as_user c "$BIN" --plain -T 600 -N 2 -P 5300 -p 5301 "$SERVER_IP" > "$LOGBASE.cross-cli.log" 2>&1 &
            sleep 2
        } ;;
    variable)
        WHY="a link whose rate jumps between 20 and 80 Mbit/s every 200 ms"
        EXPECT="variable"
        case_setup() { in_ns a tc qdisc add dev a1 root tbf rate 50mbit burst 64k latency 100ms; }
        case_bg() {
            in_ns a bash -c 'while :; do for r in 20 60 35 80 25 50; do
                tc qdisc change dev a1 root tbf rate ${r}mbit burst 64k latency 100ms; sleep 0.2; done; done' &
        } ;;
    shaper-then-policer)
        WHY="a 40 Mbit/s shaper upstream of a 50 Mbit/s policer: only the tighter one shows"
        EXPECT="shaper" RATE=40000000 RATE_OVH=14 QDELAY=213000
        case_setup() { in_ns a tc qdisc add dev a1 root tbf rate 40mbit burst 64k latency 200ms
                       police b b0 50mbit 500k; } ;;
    policer-aggregate)
        WHY="one 50 Mbit/s policer shared by every flow"
        EXPECT="policer" RATE=50000000 BURST=512000 FLOW=aggregate
        case_setup() { police a a0 50mbit 500k; } ;;
    policer-perflow)
        WHY="a separate 50 Mbit/s policer per flow (by source port)"
        EXPECT="policer" RATE=50000000 BURST=512000 FLOW=per-flow
        case_setup() { police_per_flow a a0 50mbit 500k; } ;;
    rwnd)
        WHY="64 KiB socket buffers on a 40 ms path: the window, not the network, is the limit"
        DELAY=40 EXPECT="rwnd-limited sndbuf-limited" CLIENT_ARGS="-w 64k" ;;
    bbr-policer)
        WHY="the 50 Mbit/s policer, with BBR as the TCP congestion control"
        EXPECT="policer" RATE=50000000 BURST=512000 CLIENT_ARGS="-C bbr" NEEDS=bbr
        case_setup() { police a a0 50mbit 500k; } ;;
    loopback)
        WHY="loopback inside one namespace: the CPU is the only limit"
        TOPO=loopback EXPECT="host-limited app-limited" ;;
    *) return 1 ;;
    esac
}

have_bbr() { grep -qw bbr /proc/sys/net/ipv4/tcp_available_congestion_control; }
