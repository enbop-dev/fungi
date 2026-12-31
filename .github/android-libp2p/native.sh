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
old_identity=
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
./legacy -f "$work/build-old" info build --json > "$work/build-old.json"
grep -Fq "\"commit\":\"$2\"" "$work/build-old.json"
timeout 270 ./dns_smoke "$PWD/fungi" "$work" native
./android_ci_probe

# libtest succeeds on zero matches. Require one passing test for every filter.
native_test() {
    timeout 60 "./$1-tests" "$2" --exact --test-threads=1 > "$work/result" || {
        tail -15 "$work/result"
        exit 1
    }
    grep -Fq 'test result: ok. 1 passed; 0 failed;' "$work/result"
    echo "PASS $1 $2"
}
native_test swarm libp2p::dns::tests::dns_requires_configured_address_and_peer
native_test swarm libp2p::dns::tests::device_dns_revocation_blocks_stale_plans_and_cache_restore
native_test swarm libp2p::dns::tests::removing_device_preserves_independent_manual_grants
native_test swarm state::connectivity::tests::replacing_device_addresses_keeps_unrelated_ip_candidates
native_test swarm libp2p::dns::android::tests::typed_answers_keep_transport_port_and_peer
native_test swarm libp2p::dns::android::tests::native_dns_authenticates_tcp_and_quic
native_test swarm libp2p::dns::android::tests::txt_is_unsupported_and_timeout_releases_pending_tcp
native_test swarm libp2p::relay::listener::tests::only_the_host_can_change_and_only_within_the_dns_family
native_test swarm libp2p::relay::loopback::cancellation_releases_pending_listener
native_test swarm libp2p::relay::loopback::rejects_wrong_dial_identity
native_test swarm libp2p::relay::loopback::rejects_wrong_advertised_relay_peer
native_test swarm libp2p::relay::loopback::closing_duplicate_connection_preserves_reservation
native_test swarm libp2p::relay::loopback::tcp_and_quic_relay_reservations
native_test swarm libp2p::relay::loopback::ip_only_tcp_and_quic_relay_reservations
native_test swarm libp2p::relay::loopback::falls_back_from_dns_to_ip_for_same_peer
native_test daemon devices::tests::device_dns_follows_successful_directory_changes

cli() {
    timeout 8 ./fungi -f "$dir" "$@"
}

# Fresh default config and identity per case. Never start with community relays.
start_daemon() {
    dir="$work/$1/fungi"
    echo "Starting $1"
    ./legacy -f "$dir" init > /dev/null
    sed -i -e 's/^use_community_relays = true$/use_community_relays = false/' \
        -e "s/^relay_enabled = true$/relay_enabled = $2/" \
        -e "s|^custom_relay_addresses = \\[\\]$|custom_relay_addresses = [$3]|" "$dir/config.toml"
    grep -Fxq 'use_community_relays = false' "$dir/config.toml"
    grep -Fxq "relay_enabled = $2" "$dir/config.toml"
    grep -Fxq "custom_relay_addresses = [$3]" "$dir/config.toml"
    if [ "$1" = disabled ]; then
        ./legacy -f "$dir" daemon > "$dir/old.log" 2>&1 &
        daemon=$!
        for _ in $(seq 1 30); do
            if [ -s "$dir/daemon.endpoint" ] && timeout 8 ./legacy -f "$dir" info id > "$dir/old-id" 2>/dev/null; then
                break
            fi
            sleep 1
        done
        grep -Eq '^16Uiu2[[:alnum:]]+$' "$dir/old-id"
        old_identity=$(sha256sum "$dir/.keys/keypair")
        stop_daemon
    fi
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
    exit 1
}

stop_daemon() {
    kill "$daemon"
    wait "$daemon"
    daemon=
    test ! -e "$dir/daemon.endpoint"
}

start_relay() {
    ./legacy -f "$work/relay" daemon relay-server --public-ip 127.0.0.1 \
        --tcp-listen-port 31001 --udp-listen-port 31002 > "$work/relay.log" 2>&1 &
    relay=$!
    for _ in $(seq 1 20); do
        grep -q '^/ip4/127.0.0.1/udp/31002/quic-v1/p2p/' "$work/relay.log" && break
        kill -0 "$relay"
        sleep 1
    done
    peer=$(sed -n 's/^Local peer id: //p' "$work/relay.log")
    echo "$peer" | grep -Eq '^[[:alnum:]]{40,64}$'
}

# Android mksh uses 32-bit integers. Check strict ordering of epoch milliseconds
# with numeric sort, which can compare the full timestamps.
newer_ms() {
    [ -n "$1" ] && [ "$1" != "$2" ] && printf '%s\n' "$2" "$1" | sort -nc
}

# One transport per case. A live carrier alone does not prove a reservation.
wait_reservation() {
    for _ in $(seq 1 45); do
        kill -0 "$relay"
        cli connection relay-status --verbose > "$dir/status"
        if [ "$(grep -c 'peer_id=' "$dir/status")" = 1 ] &&
            grep -Eq "^$1[[:space:]]+yes[[:space:]]" "$dir/status" &&
            grep -Fq "$addr" "$dir/status" &&
            grep -Eq "peer_id=$peer direct_conn=[0-9]+ .*accepted_at=[1-9][0-9]* established_at=[1-9][0-9]* " "$dir/status"; then
            conn=$(sed -n 's/.* direct_conn=\([0-9]*\) .*/\1/p' "$dir/status")
            accepted=$(sed -n 's/.* accepted_at=\([0-9]*\) .*/\1/p' "$dir/status")
            if [ -n "$conn" ] && [ "$conn" != "$2" ] && newer_ms "$accepted" "$3"; then
                echo "PASS $1 loopback reservation accepted and established"
                return
            fi
        fi
        sleep 1
    done
    echo "FAIL $1 reservation"
    exit 1
}

start_relay
addr="/ip4/127.0.0.1/tcp/31001/p2p/$peer"
start_daemon tcp true "\"$addr\""
wait_reservation tcp - 0
old_peer=$peer
kill "$relay"
wait "$relay" || :
relay=
for _ in $(seq 1 15); do
    cli connection relay-status --verbose > "$dir/status"
    grep -Eq "peer_id=$peer direct_conn=- .*closed_at=[1-9]" "$dir/status" && break
    sleep 1
done
grep -Eq "peer_id=$peer direct_conn=- .*closed_at=[1-9]" "$dir/status"
start_relay
test "$peer" = "$old_peer"
wait_reservation tcp "$conn" "$accepted"
echo 'PASS TCP re-reservation with same relay identity and new carrier'
stop_daemon

addr="/ip4/127.0.0.1/udp/31002/quic-v1/p2p/$peer"
start_daemon quic true "\"$addr\""
wait_reservation udp - 0
stop_daemon

# Android getaddrinfo cannot resolve DNSADDR TXT. No literal relay is configured.
addr="/dnsaddr/unsupported.test/tcp/31001/p2p/$peer"
start_daemon dnsaddr true "\"$addr\""
for _ in $(seq 1 25); do
    kill -0 "$relay"
    cli connection relay-status --verbose > "$dir/status"
    grep -Fq "$addr" "$dir/status"
    grep -Eq '^tcp[[:space:]]+no[[:space:]]' "$dir/status"
    grep -Eq "peer_id=$peer direct_conn=- .*accepted_at=0 established_at=0 renewed_at=0 closed_at=0 " "$dir/status"
    grep -Eq ' error=[^-]' "$dir/status" && break
    sleep 1
done
grep -Eq ' error=[^-]' "$dir/status"
cli info id > /dev/null
echo 'PASS DNSADDR has no reservation, RPC still live'
stop_daemon

# Compare the live Swarm address records with changes made via gRPC.
start_daemon disabled false ''
cmp "$dir/id" "$dir/old-id"
test "$(sha256sum "$dir/.keys/keypair")" = "$old_identity"
echo 'PASS candidate retained previous key and Peer ID'
cli connection relay-status --verbose > "$dir/status"
grep -Fxq 'No relay endpoints tracked' "$dir/status"

a=/dns4/a.invalid/tcp/4001
b=/dns4/b.invalid/tcp/4001
cli device add fixture "$peer" --addr "$a"
cli connection peer-addresses --peer-id "$peer" --verbose > "$dir/addresses"
grep -Fq "$a" "$dir/addresses"
cli device address add "$peer" "$b"
cli device address remove "$peer" "$a"
cli device address list "$peer" > "$dir/manual"
test "$(cat "$dir/manual")" = "$b"
cli connection peer-addresses --peer-id "$peer" --verbose > "$dir/addresses"
grep -Fq "$b" "$dir/addresses"
if grep -Fq "$a" "$dir/addresses"; then
    echo 'FAIL stale DNS after address removal'
    exit 1
fi
cli device remove "$peer"
cli connection peer-addresses --peer-id "$peer" --verbose > "$dir/addresses"
grep -Fxq "No learned peer addresses for peer $peer" "$dir/addresses"
echo 'PASS device DNS A to B and device removal'
stop_daemon
echo FUNGI_ANDROID_NATIVE_VERIFIED
