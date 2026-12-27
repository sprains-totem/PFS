#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -x .local-dev/cargo/bin/cargo ]]; then
  export CARGO_HOME="$PWD/.local-dev/cargo" RUSTUP_HOME="$PWD/.local-dev/rustup"
  export PATH="$CARGO_HOME/bin:$PATH"
fi
base="dist/PFS.app/Contents"
mkdir -p "$base/MacOS" "$base/Resources" target/swift-cache target/PFS.iconset
export MACOSX_DEPLOYMENT_TARGET=13.0
cargo build --locked --release -p pfs
cp target/release/pfs "$base/MacOS/pfs-engine"
cp apps/desktop/Info.plist "$base/"
swift -module-cache-path target/swift-cache scripts/icon.swift target/PFS.iconset "$base/Resources/PFS.icns"
swiftc -module-cache-path target/swift-cache -O -o "$base/MacOS/PFS" apps/desktop/*.swift
codesign -f -s - "$base/MacOS/pfs-engine"
codesign -f -s - dist/PFS.app
codesign --verify --strict --deep dist/PFS.app
"$base/MacOS/pfs-engine" describe
