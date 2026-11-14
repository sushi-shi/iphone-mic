# iphone-mic

Use an iPhone as a Linux microphone. The phone app and the PC daemon are both
Rust and build entirely on Linux, with no Mac and no paid developer account.

Plug the phone in, open the app, and PipeWire gets a microphone called
**"iPhone Mic"** that any app can record from.

Tested over USB on an iPhone 13 mini with iOS 26.6.2. The app needs iOS 15 or
later. Wi-Fi, Jack and Bluetooth modes exist but haven't been tested on a real
phone yet.

## First-time setup

You need a NixOS machine, a free Apple ID, and a Lightning/USB cable. Run
everything from the repo checkout (`~/Projects/iphone-mic`) unless a step says
otherwise.

### 1. Enable the service on the PC

In your NixOS flake:

```nix
inputs.iphone-mic = {
  url = "git+file:///home/sheep/Projects/iphone-mic";
  inputs.nixpkgs.follows = "nixpkgs";
};
# ...in the system's modules:
inputs.iphone-mic.nixosModules.default
{ services.iphone-mic.enable = true; }   # usbmuxd + the daemon as a user service
```

Optionally, renew the app automatically (see [Keeping it working](#keeping-it-working)):

```nix
services.iphone-mic.renew = {
  enable = true;                                         # hourly user timer
  ipa = "~/Projects/iphone-mic/_build/iPhoneMic.ipa";    # built by `just install`
};
```

Then rebuild (`sudo nixos-rebuild switch --flake ...`). This runs `usbmuxd`,
which talks to the phone over USB, and the `iphone-mic` user service, which
starts with PipeWire. The first time, start the service by hand
(`systemctl --user start iphone-mic`) or log out and back in.

Don't also run `sudo usbmuxd` by hand: two copies conflict, and the service
fails with "Another instance is already running".

### 2. Get the iOS SDK

Download **Xcode 16.4** (`Xcode_16.4.xip`, about 3 GB) from
<https://developer.apple.com/download/all/>. Signing in with a free Apple ID
works. Xcode 26.x also works. Avoid 27+: its SDK needs a patch that `just sdk`
attempts but that hasn't been tested.

```sh
nix develop -c just sdk ~/Downloads/Xcode_16.4.xip   # keeps only _sdk/iPhoneOS.sdk (~200 MB)
```

You can delete the `.xip` afterwards.

### 3. Log in to Apple (once)

Run this in a normal terminal, because it asks for your password and a 2FA
code:

```sh
nix develop -c plumesign account login -u you@example.com
```

`plumesign` is the signing tool from
[Impactor](https://github.com/khcrysalis/Impactor). It isn't in nixpkgs, so
`nix/plumesign.nix` packages it, and it's on PATH inside `nix develop`. The
session is saved, so you only need to log in again when Apple expires it.

### 4. Pair the phone

Plug the phone in and unlock it. When **"Trust This Computer?"** appears, tap
**Trust** and enter your passcode. To check that it worked:

```sh
idevicepair validate        # → SUCCESS: Validated pairing with device ...
```

If the prompt doesn't appear, unplug the cable and plug it back in while the
phone is unlocked.

### 5. Install the app

```sh
nix develop -c just install
```

This builds the app, registers the phone and an app ID on your Apple account,
signs the app and installs it. It takes about a minute.

### 6. On the phone

1. **Developer Mode:** Settings → Privacy & Security → **Developer Mode** → On.
   The phone restarts; confirm **Turn On** after it boots. The option only
   appears once a developer-signed app is installed.
2. **Trust your Apple ID:** Settings → General → **VPN & Device Management** →
   your Apple ID → **Trust**.
3. Open **iPhoneMic** and allow the microphone.

The app's status should read "Microphone on, 48000 Hz", then "Streaming to the
computer (USB)". It also shows a **Level** line, which should jump when you
talk.

### 7. Check it works

```sh
just record                 # 10 s from the phone into iphone-mic.wav
pw-play iphone-mic.wav
```

## Everyday use

1. Plug the phone in and open iPhoneMic. It keeps running in the background,
   and the screen can lock.
2. In any app, pick **iPhone Mic** as the input. To make it the default
   input: `pactl set-default-source iphone_mic`.

The daemon reconnects by itself when you replug the cable or reopen the app.

## Keeping it working

| When | What | How |
|---|---|---|
| **Every 7 days** | The app expires and stops launching (a free Apple ID limit). | With `services.iphone-mic.renew.enable`, this is automatic: once the last renewal is 5 days old, the next hour the phone is plugged in it gets re-signed and reinstalled. That closes the app, so reopen it. Check with `journalctl --user -u iphone-mic-renew`. Without the timer: plug in and run `nix develop -c just install`. Settings and the mic permission are kept either way, and each install restarts the 7 days. |
| When plumesign says you're logged out | Apple expired the session. | Repeat step 3. |
| Yearly | The signing certificate expires. | Nothing to do: `just install` creates a new one. |
| After a phone reset, or "Trust" was removed | The pairing is gone. | Repeat step 4. |
| After an iOS update turns Developer Mode off | Sideloaded apps won't open. | Repeat step 6.1. |
| After changing the app's code | | `nix develop -c just install` |
| After changing the daemon's code | | Commit here, then in your system flake run `nix flake update iphone-mic` and rebuild. |
| Updating plumesign | | Change `version` and both hashes in `nix/plumesign.nix`. |

Free Apple ID limits: at most 3 sideloaded apps at a time and 10 new app IDs a
week. Renewing iPhoneMic reuses its app ID, so it doesn't count against the 10.

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| No "iPhone Mic" in `wpctl status` | The daemon isn't running: `systemctl --user status iphone-mic`. |
| Daemon log says "connection refused: is the iphone-mic app running" | Open the app on the phone. |
| Daemon log says "no iPhone on USB" | Check the cable, run `idevicepair validate`, and check `systemctl status usbmuxd`. |
| App won't open, or says "Untrusted Developer" | It expired (renew it) or isn't trusted (step 6.2). |
| Level in the app doesn't react to your voice | Check Voice Memos works, so the mic itself is fine, then reinstall the app. |
| Recording is only background hiss | You may be recording from the wrong device. `pw-record --target "iPhone Mic"` does **not** match, because PipeWire wants the node *name*, and it silently falls back to your default input. Use `--target iphone_mic`, or `just record`. |
| Cut-outs or jumps in a recording made with `pw-record file.wav` | That's `pw-record` itself: it writes the file on its realtime thread and sometimes drops whole buffers. Use `just record`, which reads through a pipe and reports any stalls. |
| Cut-outs or jumps in the audio | Check `journalctl --user -u iphone-mic -n 20`. "underrun" means audio arrived late; raise `services.iphone-mic.latencyMs` (default 40). "resync" in the middle of a stream means backlog was skipped. One resync when a recording *starts* is normal, because stale audio is discarded. |
| `just install` says "Device ID N not found" | Nothing is listening on usbmuxd, or the phone isn't plugged in. Check `python3 tools/usbmux-id.py`. |

## Modes

| Mode | Path | Latency | Linux side |
|---|---|---|---|
| **USB** | mic → app → TCP over usbmuxd → `iphone-mic` daemon → PipeWire source "iPhone Mic" | ~40 ms | the daemon |
| **Wi-Fi** | same stream over the LAN; phone found via mDNS | ~120 ms | `services.iphone-mic.wifi.enable` (opens UDP 5353) |
| **Jack** | mic → app → headphone jack → cable → PC line-in | ~10 ms | nothing |
| **Bluetooth** | mic → app → A2DP → PC acting as a speaker | ~200 ms | `services.iphone-mic.bluetooth.enable` |

USB and Wi-Fi are one mode in the app ("USB/Wi-Fi"):

- By default the phone only accepts connections through the cable.
- Turning on **Allow Wi-Fi** also opens the phone to the LAN and advertises it
  over Bonjour. Anyone on that network can then connect, so leave it off on
  untrusted networks.
- The daemon always prefers USB when the phone is plugged in.
- `iphone-mic --tcp <phone-ip>:50505` skips discovery.

Mode notes:

- **Jack:** use a **3-pole (TRS)** cable into **line-in**, and keep the phone's
  volume low. Don't charge the phone from the same PC while using the jack, or
  you get ground-loop hum. Phones without a jack need a Lightning or USB-C
  headphone adapter.
- **Bluetooth:** pair the PC and pick it as the output in Control Center. When
  the phone streams, PipeWire creates a `bluez_input.*` node. Whether it shows
  up directly as a source or needs a loopback into a stable "iPhone Mic" is
  still unverified. It also needs the bluetooth kernel modules to be allowed
  (not blacklisted).

## Development

```sh
nix develop
just check      # tests + clippy (daemon, and the iOS app type-checked)
just demo       # fake phone + daemon; `just record` then plays a 440 Hz tone
# Wi-Fi path: fake-phone --mdns "Test iPhone"  +  iphone-mic --wifi
just run        # the daemon in the foreground (stop the user service first)
just ipa        # unsigned _build/iPhoneMic.ipa only
just logs       # the app's log on the phone
```

### Layout

- `crates/protocol`: wire format (12-byte header, then s16le mono PCM).
- `daemon/`: Linux daemon (`iphone-mic`) plus `fake-phone`, a stand-in for the app.
  - `usbmux.rs`: minimal usbmuxd client (no `iproxy` needed).
  - `discovery.rs`: mDNS browser for Wi-Fi.
  - `jitter.rs`: ring buffer, drift-tracking resampler, glitch counters.
  - `output.rs`: the PipeWire `Audio/Source` node.
- `ios/`: the app (objc2 + AVAudioEngine + UIKit, no Swift/Xcode).
  - `audio.rs`: session and engine per mode.
  - `server.rs`: TCP stream.
  - `app.rs`: UI, level meter and interruption handling.
- `nix/`: daemon and `plumesign` packages, NixOS module.
- `tools/`: SDK extraction, IPA bundling, usbmuxd device-ID lookup.

### Design notes

- The audio session uses iOS's **Default** mode, as Telegram does for voice
  messages. That avoids voice-call processing such as echo cancellation and
  noise suppression. Measurement mode would be flatter, but on an iPhone 13
  mini it leaves speech about 19 dB quieter, barely above the noise floor.
- Clock drift between phone and PC is absorbed by a ±0.5% adaptive resampler.
  It was tested at 2000 ppm with no dropouts; a real phone's clock is
  typically off by under 100 ppm.
- plumesign's `--udid` flag actually takes usbmuxd's numeric device ID, which
  changes on every reconnect. `just install` looks it up with
  `tools/usbmux-id.py`.
