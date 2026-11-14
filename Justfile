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

# Record from the phone to a WAV file. Targets the node *name*: PipeWire
# doesn't match the description "iPhone Mic" and would silently fall back to
# the default input.
record file="iphone-mic.wav" seconds="10":
    timeout {{seconds}} pw-record --target iphone_mic --channels 1 {{quote(file)}} || [ $? = 124 ]
    @echo "recorded {{file}}; play it with: pw-play {{file}}"

# Extract iPhoneOS.sdk from a downloaded Xcode .xip into _sdk/.
sdk xip:
    tools/extract-sdk.sh {{quote(xip)}}

# Build the unsigned app bundle (_build/iPhoneMic.ipa).
ipa:
    tools/bundle-ipa.sh

# Sign with your (free) Apple ID and install on the connected phone.
# One-time: `plumesign account login -u you@example.com`. Re-run weekly:
# free-account profiles expire after 7 days.
# `device` is usbmuxd's numeric device ID, not the UDID, despite plumesign's
# flag name. It changes on every reconnect, so look it up; passing it also
# skips plumesign's device prompt.
install device=`python3 tools/usbmux-id.py`: ipa
    plumesign sign -p _build/iPhoneMic.ipa --apple-id --register-and-install --udid {{device}}
    @# Tell the NixOS renew timer (services.iphone-mic.renew) the clock restarted.
    @mkdir -p "${XDG_STATE_HOME:-$HOME/.local/state}/iphone-mic" && touch "${XDG_STATE_HOME:-$HOME/.local/state}/iphone-mic/renewed"

# Follow the app's logs on the phone.
logs:
    idevicesyslog -p iPhoneMic
