#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -x .local-dev/cargo/bin/cargo ]]; then
  export CARGO_HOME="${CARGO_HOME:-$PWD/.local-dev/cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$PWD/.local-dev/rustup}"
  export PATH="$PWD/.local-dev/cargo/bin:$PATH"
fi
if [[ -x .local-dev/android/jdk/zulu-17.jdk/Contents/Home/bin/java ]]; then
  d="$PWD/.local-dev/android"
  export JAVA_HOME="${JAVA_HOME:-$d/jdk/zulu-17.jdk/Contents/Home}"
  export ANDROID_HOME="${ANDROID_HOME:-$d/sdk}" ANDROID_USER_HOME="${ANDROID_USER_HOME:-$d/user}"
  export GRADLE_USER_HOME="${GRADLE_USER_HOME:-$d/gradle-home}"
  GRADLE="${GRADLE:-$d/gradle/gradle-8.12.1/bin/gradle}"
fi
: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK}"
ndk="${ANDROID_NDK_HOME:-$ANDROID_HOME/ndk/27.2.12479018}"
case "$(uname -s)" in
  Darwin) host=darwin-x86_64 ;;
  Linux) host=linux-x86_64 ;;
  *) printf 'Unsupported build host\n' >&2; exit 1 ;;
esac
tools="$ndk/toolchains/llvm/prebuilt/$host/bin"
jni="$PWD/apps/mobile/android/app/build/pfsJni"
variant="${1:-debug}"
if [[ "$#" -gt 1 || ( "$variant" != debug && "$variant" != release ) ]]; then
  printf 'Usage: ./scripts/build-android.sh [debug|release] (builds arm64-v8a and x86_64)\n' >&2
  exit 2
fi
for abi in arm64-v8a x86_64; do
  case "$abi" in
    arm64-v8a) triple=aarch64-linux-android; linker=CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER ;;
    x86_64) triple=x86_64-linux-android; linker=CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER ;;
    *) printf 'Unsupported Android ABI %s\n' "$abi" >&2; exit 1 ;;
  esac
  export "$linker=$tools/${triple}26-clang"
  # 16 KiB devices require aligned ELF load segments as well as aligned APK entries.
  flags="CARGO_TARGET_$(printf '%s' "$triple" | tr '[:lower:]-' '[:upper:]_')_RUSTFLAGS"
  export "$flags=${!flags:-} -C link-arg=-Wl,-z,max-page-size=16384"
  cargo build --locked --target-dir "$PWD/target" --release --target "$triple" -p pfs-android
  mkdir -p "$jni/$abi"
  cp "target/$triple/release/libpfs_android.so" "$jni/$abi/"
done
case "$variant" in
  debug) task=assembleDebug; input=app-debug.apk; output=PFS-Android-debug.apk ;;
  release) task=assembleRelease; input=app-release-unsigned.apk; output=PFS-Android-unsigned.apk ;;
esac
"${GRADLE:-gradle}" --no-daemon --project-dir apps/mobile/android ":app:$task"
apk="apps/mobile/android/app/build/outputs/apk/$variant/$input"
scripts/verify-android-apk.sh "$variant" "$apk"
mkdir -p dist
cp "$apk" "dist/$output"
