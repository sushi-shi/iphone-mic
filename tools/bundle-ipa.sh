#!/usr/bin/env bash
# Builds the iOS app and packs an unsigned _build/iPhoneMic.ipa.
# Needs SDKROOT (or _sdk/iPhoneOS.sdk from tools/extract-sdk.sh).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
export SDKROOT=${SDKROOT:-$root/_sdk/iPhoneOS.sdk}
if [ ! -d "$SDKROOT" ]; then
    echo "no iOS SDK at $SDKROOT" >&2
    echo "download Xcode (see README) and run: just sdk ~/Downloads/Xcode_*.xip" >&2
    exit 1
fi
bundle_id=${BUNDLE_ID:-dev.iphonemic.app}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

cargo build --release --target aarch64-apple-ios -p iphone-mic-ios

app=_build/Payload/iPhoneMic.app
rm -rf _build/Payload _build/iPhoneMic.ipa
mkdir -p "$app"
cp target/aarch64-apple-ios/release/iPhoneMic "$app/"
sed -e "s/@BUNDLE_ID@/$bundle_id/" -e "s/@VERSION@/$version/" ios/Info.plist > "$app/Info.plist"
printf 'APPL????' > "$app/PkgInfo"
(cd _build && zip -qr iPhoneMic.ipa Payload)
echo "built _build/iPhoneMic.ipa ($(file -b "$app/iPhoneMic" | cut -c1-60))"
