#!/usr/bin/env bash
# Build the isolated instrumentation fixture. No device access.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
bin=$(realpath "$1")
build=$(realpath "$2")
bt="$ANDROID_SDK_ROOT/build-tools/35.0.1"
api="$ANDROID_SDK_ROOT/platforms/android-35/android.jar"
mkdir -p "$build/classes" "$build/lib/x86_64"
cd "$build"
java com.sun.tools.javac.Main -source 11 -target 11 -classpath "$api" -d classes "$here/Smoke.java"
"$bt/d8" --min-api 24 --lib "$api" --output . classes/org/example/fungidnssmoke/Smoke.class
"$bt/aapt2" link -I "$api" --manifest "$here/AndroidManifest.xml" -o base.apk
cp "$bin/fungi" lib/x86_64/libfungi.so
cp "$bin/examples/dns_smoke" lib/x86_64/libsmoke.so
python3 - <<'PY'
from zipfile import ZipFile, ZIP_DEFLATED
with ZipFile('base.apk','a',compression=ZIP_DEFLATED) as apk:
    for name in ('classes.dex','lib/x86_64/libfungi.so','lib/x86_64/libsmoke.so'):
        apk.write(name)
PY
"$bt/zipalign" -f 4 base.apk aligned.apk
