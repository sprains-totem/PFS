#!/usr/bin/env bash
set -euo pipefail
if [[ "$#" != 2 || ( "$1" != debug && "$1" != release && "$1" != signed ) ]]; then
  printf 'Usage: verify-android-apk.sh {debug|release|signed} APK\n' >&2
  exit 2
fi
mode="$1"
apk="$2"
: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK}"
: "${JAVA_HOME:?Set JAVA_HOME to JDK 17}"
tools="$ANDROID_HOME/build-tools/35.0.0"
for binary in aapt apksigner zipalign; do
  test -x "$tools/$binary"
done
"$tools/zipalign" -c -P 16 4 "$apk"
manifest=$("$tools/aapt" dump xmltree "$apk" AndroidManifest.xml)
grep -Fq 'A: package="org.pfs.mobile"' <<< "$manifest"
grep -Eq 'android:minSdkVersion.*0x1a$' <<< "$manifest"
grep -Eq 'android:targetSdkVersion.*0x23$' <<< "$manifest"
grep -Eq 'android:allowBackup.*0x0$' <<< "$manifest"
grep -Eq 'android:usesCleartextTraffic.*0x0$' <<< "$manifest"
if grep -Eq 'android:networkSecurityConfig|android:testOnly.*0xffffffff$' <<< "$manifest"; then
  echo 'Unexpected test-only network policy in public APK' >&2
  exit 1
fi
if [[ "$mode" == debug ]]; then
  grep -Eq 'android:debuggable.*0xffffffff$' <<< "$manifest"
else
  if grep -Eq 'android:debuggable.*0xffffffff$' <<< "$manifest"; then
    echo 'Release APK must not be debuggable' >&2
    exit 1
  fi
fi
if [[ "$mode" == release ]]; then
  if "$tools/apksigner" verify "$apk" >/dev/null 2>&1; then
    echo 'Expected an unsigned release APK' >&2
    exit 1
  fi
else
  signature=$("$tools/apksigner" verify --verbose "$apk")
  grep -Fxq 'Verified using v2 scheme (APK Signature Scheme v2): true' <<< "$signature"
fi
python3 - "$apk" "$mode" <<'PY'
import struct
import sys
from zipfile import ZIP_STORED, ZipFile

libraries = {
    "lib/arm64-v8a/libpfs_android.so": 183,  # EM_AARCH64
    "lib/x86_64/libpfs_android.so": 62,  # EM_X86_64
}
with ZipFile(sys.argv[1]) as apk:
    names = apk.namelist()
    assert len(names) == len(set(names)), "Duplicate ZIP members"
    assert {name for name in names if name.startswith("lib/")} == libraries.keys(), "Unexpected ABI set"
    if sys.argv[2] == "release":
        assert not any(name.upper().startswith("META-INF/") and name.upper().endswith(
            (".RSA", ".DSA", ".EC", ".SF")) for name in names), "Unexpected v1 signature"
        # v2/v3 signing blocks end immediately before the central directory.
        apk.fp.seek(max(0, apk.start_dir - 16))
        assert apk.fp.read(16) != b"APK Sig Block 42", "Unexpected APK signing block"
    for name, machine in libraries.items():
        assert apk.getinfo(name).compress_type == ZIP_STORED, name
        elf = apk.read(name)
        assert elf[:6] == b"\x7fELF\x02\x01" and struct.unpack_from("<H", elf, 18)[0] == machine, name
        table = struct.unpack_from("<Q", elf, 32)[0]
        stride, count = struct.unpack_from("<HH", elf, 54)
        assert stride == 56 and table + count * stride <= len(elf), name
        loads = 0
        for i in range(count):
            kind, _, offset, addr, _, _, _, align = struct.unpack_from("<II6Q", elf, table + stride * i)
            if kind == 1:  # PT_LOAD
                loads += 1
                assert align >= 16384 and (offset - addr) % 16384 == 0, name
        assert loads > 0, name
        print(f"Verified {name}, {loads} aligned load segments")
PY
printf 'Verified Android APK (%s) %s\n' "$mode" "$apk"
