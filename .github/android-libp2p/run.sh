#!/usr/bin/env bash
set -euo pipefail
umask 077
[[ ${GITHUB_ACTIONS:-} == true ]]
[[ $SOURCE_COMMIT =~ ^[0-9a-f]{40}$ && $SOURCE_BASE =~ ^[0-9a-f]{40}$ ]]
mapfile -t devices < <(adb devices | awk 'NR>1 && NF {print $1}')
[[ ${#devices[@]} == 1 && ${devices[0]} =~ ^emulator-[0-9]+$ ]]
serial=${devices[0]}
droid() { adb -s "$serial" "$@"; }
prop() { droid shell getprop "$1" | tr -d '\r'; }
[[ $(prop ro.boot.qemu) == 1 || $(prop ro.kernel.qemu) == 1 ]]
[[ $(prop ro.product.cpu.abi) == x86_64 && $(prop ro.build.version.sdk) == 35 ]]
pkg=org.example.fungidnssmoke
existing=$(droid shell pm list packages "$pkg" | tr -d '\r')
[[ -z $existing ]]
tmp=$(mktemp -d "${RUNNER_TEMP:?}/fungi-app.XXXXXXXX")
remote=''
installed=0
cleanup() {
    if ((installed)); then droid uninstall "$pkg" >/dev/null || true; fi
    if [[ $remote =~ ^/data/local/tmp/fungi[[:alnum:]]{8}$ ]]; then
        droid shell rm -rf "$remote" || true
    fi
    rm -rf -- "$tmp"
}
trap cleanup EXIT
check_queries() {
    for name in tcp quic generic; do
        grep -Fx "A $name.$1.test" "$RUNNER_TEMP/dns.log"
    done
    if grep -q '^UNEXPECTED ' "$RUNNER_TEMP/dns.log"; then
        echo "Unexpected DNS lookup" >&2
        exit 1
    fi
}

remote=$(droid shell mktemp -d /data/local/tmp/fungiXXXXXXXX | tr -d '\r')
[[ $remote =~ ^/data/local/tmp/fungi[[:alnum:]]{8}$ ]]
droid push "$RUNNER_TEMP/fungi-ci/"* "$remote/"
droid shell "cd $remote && chmod 700 fungi legacy dns_smoke android_ci_probe swarm-tests daemon-tests"
if ! timeout 720 adb -s "$serial" shell "cd $remote && sh native.sh $SOURCE_COMMIT $SOURCE_BASE" >"$tmp/native" 2>&1; then
    grep -E '^(PASS |FAIL |SKIP |Error:|Starting |FUNGI_|test result:)' "$tmp/native" || true
    exit 1
fi
tr -d '\r' < "$tmp/native" > "$tmp/results"
grep -E '^(Android emulator|/etc/resolv.conf|PASS |SKIP |FUNGI_)' "$tmp/results"
for marker in FUNGI_NATIVE_IP_GRPC_OK FUNGI_DNS_SMOKE_OK FUNGI_ANDROID_NATIVE_VERIFIED; do
    grep -Fxq "$marker" "$tmp/results"
done
check_queries native

bt="$ANDROID_SDK_ROOT/build-tools/35.0.1"
TEMP_SIGN_PASS=$(openssl rand -hex 24)
export TEMP_SIGN_PASS
keytool -genkeypair -alias ci -dname CN=LocalTest -keyalg RSA -keysize 2048 -validity 2 \
    -keystore "$tmp/test.p12" -storepass:env TEMP_SIGN_PASS -keypass:env TEMP_SIGN_PASS
"$bt/apksigner" sign --ks "$tmp/test.p12" --ks-pass env:TEMP_SIGN_PASS \
    --out "$tmp/fixture.apk" "$RUNNER_TEMP/app/aligned.apk"
unset TEMP_SIGN_PASS
"$bt/apksigner" verify "$tmp/fixture.apk"
droid install -t "$tmp/fixture.apk"
installed=1
timeout 300 adb -s "$serial" shell am instrument -w -r "$pkg/.Smoke" | tr -d '\r' | tee "$tmp/instrument"
grep -Fxq 'INSTRUMENTATION_RESULT: result=FUNGI_DNS_APP_OK' "$tmp/instrument"
grep -Fxq 'INSTRUMENTATION_CODE: -1' "$tmp/instrument"
check_queries app
echo FUNGI_ANDROID_DNS_VERIFIED
