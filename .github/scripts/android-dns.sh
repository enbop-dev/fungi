#!/system/bin/sh
# Run in one adb shell so the test owns its processes and their temporary homes.
set -eu
umask 077
test "$(getprop ro.build.version.sdk)" = 35
test "$(getprop ro.product.cpu.abi)" = x86_64
test "$(getprop ro.boot.qemu)" = 1 || test "$(getprop ro.kernel.qemu)" = 1
echo "Android emulator API 35 x86_64"

work=$(mktemp -d /data/local/tmp/fungi-dns.XXXXXX)
export HOME="$work" TMPDIR="$work" RUST_LOG=warn
daemon=
relay=
cleanup() {
    for pid in "$daemon" "$relay"; do
        if [ -n "$pid" ]; then
            kill "$pid" 2>/dev/null || :
            wait "$pid" 2>/dev/null || :
        fi
    done
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

./fungi -f "$work/build" info build --json > "$work/build.json"
grep -Fq "\"commit\":\"$1\"" "$work/build.json"
./android_ci_probe

cli() {
    timeout 8 ./fungi -f "$dir" "$@"
}

# Fresh default config and identity per case. Never start with community relays.
start_daemon() {
    dir="$work/$1/fungi"
    echo "Starting $1"
    cli init > /dev/null
    sed -i -e 's/^use_community_relays = true$/use_community_relays = false/' \
        -e "s/^relay_enabled = true$/relay_enabled = $2/" \
        -e "s|^custom_relay_addresses = \\[\\]$|custom_relay_addresses = [$3]|" "$dir/config.toml"
    grep -Fxq 'use_community_relays = false' "$dir/config.toml"
    grep -Fxq "relay_enabled = $2" "$dir/config.toml"
    grep -Fxq "custom_relay_addresses = [$3]" "$dir/config.toml"
    ./fungi -f "$dir" daemon > "$dir/daemon.log" 2>&1 &
    daemon=$!
    for _ in $(seq 1 30); do
        if [ -s "$dir/daemon.endpoint" ] && cli info id > "$dir/id" 2>/dev/null &&
            grep -Eq '^[[:alnum:]]{40,64}$' "$dir/id"; then
            echo "PASS $1 daemon, Swarm and gRPC info id"
            return
        fi
        kill -0 "$daemon" 2>/dev/null || break
        sleep 1
    done
    echo "FAIL $1 startup"
    grep -Ei 'panic|error|failed|resolv' "$dir/daemon.log" | tail -10
    exit 1
}

stop_daemon() {
    kill "$daemon"
    wait "$daemon"
    daemon=
    test ! -e "$dir/daemon.endpoint"
}

start_daemon disabled false ''
cli connection relay-status --verbose > "$dir/status"
grep -Fxq 'No relay endpoints tracked' "$dir/status"
stop_daemon

./fungi -f "$work/relay" daemon relay-server --public-ip 127.0.0.1 \
    --tcp-listen-port 31001 --udp-listen-port 31002 > "$work/relay.log" 2>&1 &
relay=$!
for _ in $(seq 1 20); do
    grep -q '^/ip4/127.0.0.1/udp/31002/quic-v1/p2p/' "$work/relay.log" && break
    kill -0 "$relay"
    sleep 1
done
peer=$(sed -n 's/^Local peer id: //p' "$work/relay.log")
echo "$peer" | grep -Eq '^[[:alnum:]]{40,64}$'

# One transport per process. A live carrier alone does not prove a reservation.
reservation() {
    addr="$2/p2p/$peer"
    start_daemon "$1" true "\"$addr\""
    for _ in $(seq 1 45); do
        kill -0 "$relay"
        cli connection relay-status --verbose > "$dir/status"
        if [ "$(grep -c 'peer_id=' "$dir/status")" = 1 ] &&
            grep -Eq "^$3[[:space:]]+yes[[:space:]]" "$dir/status" &&
            grep -Fq "$addr" "$dir/status" &&
            grep -Eq "peer_id=$peer direct_conn=[0-9]+ .*accepted_at=[1-9][0-9]* established_at=[1-9][0-9]* " "$dir/status"; then
            echo "PASS $1 loopback reservation accepted and established"
            stop_daemon
            return
        fi
        sleep 1
    done
    echo "FAIL $1 reservation"
    tail -4 "$dir/status"
    exit 1
}

reservation tcp /ip4/127.0.0.1/tcp/31001 tcp
reservation quic /ip4/127.0.0.1/udp/31002/quic-v1 udp

# A readable file would leave the missing resolv.conf case untested.
if [ -r /etc/resolv.conf ]; then
    echo 'FAIL /etc/resolv.conf readable, missing-file regression not exercised'
    exit 1
fi
echo 'PASS IP-only startup and reservations with no readable /etc/resolv.conf'
