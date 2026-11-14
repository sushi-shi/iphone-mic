set shell := ["bash", "-eu", "-o", "pipefail", "-c"]

default:
    @just --list

# Unit tests (daemon + protocol) and a type-check of the iOS app.
check:
    cargo test
    cargo clippy --all-targets -- -D warnings
    cargo clippy -p iphone-mic-ios --target aarch64-apple-ios -- -D warnings

# Run the Linux daemon against a USB-attached phone.
run *args:
    cargo run --release -p iphone-mic-daemon --bin iphone-mic -- {{args}}

# Whole Linux side without a phone: fake phone + daemon; record from "iPhone Mic".
demo:
    cargo build --release -p iphone-mic-daemon
    trap 'kill 0' EXIT; \
      ./target/release/fake-phone & \
      sleep 0.5; ./target/release/iphone-mic --tcp 127.0.0.1:50505

# Extract iPhoneOS.sdk from a downloaded Xcode .xip into _sdk/.
sdk xip:
    tools/extract-sdk.sh {{quote(xip)}}

# Build the unsigned app bundle (_build/iPhoneMic.ipa).
ipa:
    tools/bundle-ipa.sh

# Sign with your (free) Apple ID and install on the connected phone.
# One-time: `plumesign account login -u you@example.com`. Re-run weekly:
# free-account profiles expire after 7 days.
# `device` is usbmuxd's numeric device ID (1 for the first phone plugged in),
# not the UDID, despite plumesign's flag name; passing it skips the prompt.
install device="1": ipa
    plumesign sign -p _build/iPhoneMic.ipa --apple-id --register-and-install --udid {{device}}

# Follow the app's logs on the phone.
logs:
    idevicesyslog -p iPhoneMic
