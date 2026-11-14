#!/usr/bin/env bash
# Extracts iPhoneOS.sdk from an Xcode .xip (download it with your Apple ID from
# https://developer.apple.com/download/all/ — Xcode 16.4 or 26.x; see README).
# Usage: tools/extract-sdk.sh ~/Downloads/Xcode_16.4.xip   → _sdk/iPhoneOS.sdk
set -euo pipefail

xip=${1:?usage: $0 path/to/Xcode_*.xip}
root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/_sdk
work=$(mktemp -d "$root/_sdk.work.XXXXXX")
trap 'rm -rf "$work"' EXIT

echo "unpacking $xip (the full archive is ~3 GB; only the iOS SDK is kept)"
xar -xf "$xip" -C "$work"
(
    cd "$work"
    pbzx -n Content | cpio -idm --quiet '*/Platforms/iPhoneOS.platform/Developer/SDKs/*'
)
# Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk
sdk=$(find "$work" -maxdepth 9 -type d -name 'iPhoneOS*.sdk' | head -1)
if [ -z "$sdk" ]; then
    echo "no iPhoneOS.sdk in $xip; extracted:" >&2
    find "$work" -maxdepth 9 -type d -path '*SDKs*' | head >&2
    exit 1
fi

version=$(sed -n 's/.*"Version"[[:space:]]*:[[:space:]]*"\([0-9.]*\)".*/\1/p' "$sdk/SDKSettings.json" | head -1)
mkdir -p "$out"
rm -rf "$out/iPhoneOS.sdk"
mv "$sdk" "$out/iPhoneOS.sdk"
echo "installed $out/iPhoneOS.sdk (iOS SDK ${version:-unknown})"

# Xcode 27+ stubs declare an arm64e.x1 target that lld cannot parse yet
# (xtool-org/xtool#269); drop that target from the .tbd files.
if grep -rqs 'arm64e.x1-ios' "$out/iPhoneOS.sdk/usr/lib" 2>/dev/null; then
    echo "patching arm64e.x1 targets out of .tbd stubs (Xcode 27+ SDK)"
    find "$out/iPhoneOS.sdk" -name '*.tbd' -exec sed -i 's/, *arm64e\.x1-ios//g; s/arm64e\.x1-ios, *//g' {} +
fi
