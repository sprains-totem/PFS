#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d "$PWD/target/desktop-check.XXXXXX")
mkdir -p "$tmp/旅行影像" "$tmp/Smoke.app/Contents/MacOS"
exe="$tmp/Smoke.app/Contents/MacOS"
cp dist/PFS.app/Contents/Info.plist "$tmp/Smoke.app/Contents/"
cp dist/PFS.app/Contents/MacOS/pfs-* "$exe/"
for f in 杭州西湖.jpg 山间.png 合影.heic 住宿发票.pdf 演出片段.mov 现场录音.wav 报销记录.xlsx; do
  printf '%s' "$f" > "$tmp/旅行影像/$f"
done
cp target/PFS.iconset/icon_256x256.png "$tmp/旅行影像/杭州西湖.jpg"
cp "$tmp/旅行影像/住宿发票.pdf" "$tmp/旅行影像/住宿发票-副本.pdf"
"$exe/pfs-engine" --home "$tmp/index" add "$tmp/旅行影像"
swiftc -module-cache-path target/swift-cache -o "$exe/PFS" apps/desktop/{Library,Model,Inspector,History,Preview,Archive}.swift scripts/DesktopSmoke.swift
"$exe/PFS" "$tmp/index" "$PWD/target/desktop-preview.png"
