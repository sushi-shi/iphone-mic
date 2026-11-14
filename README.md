# iphone-mic

Use an iPhone (built for the SE 1st gen, iOS 15) as a Linux microphone. All in
Rust, built entirely on Linux.

| Mode | Path | Latency | Linux side |
|---|---|---|---|
| **USB** | mic → app → TCP over usbmuxd → `iphone-mic` daemon → PipeWire source "iPhone Mic" | ~40 ms | the daemon |
| **Wi-Fi** | same stream over the LAN; phone found via mDNS | ~120 ms | `iphone-mic --wifi` |
| **Jack** | mic → app → headphone jack → cable → PC line-in | ~10 ms | nothing |
| **Bluetooth** | mic → app → A2DP → PC acting as a speaker | ~200 ms | Bluetooth + A2DP sink role |

USB and Wi-Fi are one mode in the app ("USB/Wi-Fi"):

- By default the phone only accepts connections through the cable.
- Turning on **Allow Wi-Fi** also opens it to the LAN and advertises it over
  Bonjour. Anyone on that network can then connect, so leave it off on
  untrusted networks.
- The daemon always prefers USB when the phone is plugged in.
- `--tcp <phone-ip>:50505` skips discovery.

## Layout

- `crates/protocol`: wire format (12-byte header, then s16le mono PCM).
- `daemon/`: Linux daemon (`iphone-mic`) plus `fake-phone`, a stand-in for the app.
  - `usbmux.rs`: minimal usbmuxd client (no `iproxy` needed).
  - `discovery.rs`: mDNS browser for Wi-Fi.
  - `jitter.rs`: ring buffer and drift-tracking resampler.
  - `output.rs`: the PipeWire `Audio/Source` node.
- `ios/`: the app (objc2 + AVAudioEngine + UIKit, no Swift/Xcode).
  - `audio.rs`: session and engine per mode.
  - `server.rs`: TCP stream.
  - `app.rs`: UI and interruption handling.
- `nix/`: daemon and `plumesign` packages, NixOS module.
- `tools/`: SDK extraction and IPA bundling.

## Linux side

```sh
nix develop
just check      # tests + clippy (daemon, and the iOS app type-checked)
just demo       # fake phone + daemon; record from "iPhone Mic" to hear a 440 Hz tone
# Wi-Fi path: fake-phone --mdns "Test iPhone"  +  iphone-mic --wifi
just run        # the real thing, waiting for a USB-attached phone
just record     # 10 s from the phone into iphone-mic.wav
```

System config (in your NixOS flake):

```nix
inputs.iphone-mic.url = "git+file:///home/sheep/Projects/iphone-mic";
# ...
imports = [ inputs.iphone-mic.nixosModules.default ];
services.iphone-mic.enable = true;            # usbmuxd + user service
services.iphone-mic.wifi.enable = true;       # also find the phone on Wi-Fi (opens UDP 5353)
# services.iphone-mic.bluetooth.enable = true; # later; needs hardening.nix's BT blacklist lifted
```

## iPhone side (one-time tooling)

1. **SDK.** Download **Xcode 16.4** (or 26.x) from
   <https://developer.apple.com/download/all/>; a free Apple ID works. Avoid
   Xcode 27+: its SDK needs a `.tbd` patch that `just sdk` attempts, but it's
   untested. Then run:
   ```sh
   just sdk ~/Downloads/Xcode_16.4.xip   # → _sdk/iPhoneOS.sdk (~few hundred MB kept)
   just ipa                              # → _build/iPhoneMic.ipa (unsigned)
   ```
2. **Signing tool.** `plumesign` from [Impactor](https://github.com/khcrysalis/Impactor)
   isn't in nixpkgs, so `nix/plumesign.nix` packages its release binary
   (v2.7.2). It's on PATH in `nix develop`, or run `nix run .#plumesign`.
3. **Install:**
   ```sh
   plumesign account login -u you@example.com   # once; handles 2FA
   just install                                 # sign + register device + install
   ```
   Free Apple ID limits: the app expires after **7 days** (re-run `just install`),
   max 3 sideloaded apps, 10 app IDs a week.
4. On the phone: Settings → General → VPN & Device Management → trust your
   Apple ID. Open the app and allow the microphone.

## Notes

- **Jack mode:** use a **3-pole (TRS)** cable into **line-in**, and keep the
  phone's volume low. Don't charge the phone from the same PC while using the
  jack, or you get ground-loop hum.
- **Bluetooth mode:** pair the PC and pick it as the output in Control Center.
  When the phone streams, PipeWire creates a `bluez_input.*` node. Whether it
  shows up directly as a source or needs a loopback into a stable
  "iPhone Mic" still has to be verified once Bluetooth is on.
- Clock drift between phone and PC is absorbed by a ±0.5% adaptive resampler.
  It was tested at 2000 ppm with no dropouts; a real phone's clock is
  typically off by under 100 ppm.
