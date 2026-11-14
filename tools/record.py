#!/usr/bin/env python3
"""Record the iPhone Mic source to a WAV file and report what arrived.

pw-record writing a WAV itself does the file I/O on its realtime thread and
intermittently drops buffers (seconds of audio missing, heard as "clips").
Reading its raw output through a pipe and writing the file here avoids that.

Usage: tools/record.py FILE [SECONDS] [NODE]
"""
import math
import subprocess
import sys
import time
import wave

RATE = 48_000


def main():
    path = sys.argv[1] if len(sys.argv) > 1 else "iphone-mic.wav"
    seconds = float(sys.argv[2]) if len(sys.argv) > 2 else 10.0
    node = sys.argv[3] if len(sys.argv) > 3 else "iphone_mic"
    # --target needs the node *name*: the description "iPhone Mic" doesn't
    # match, and pw-record then silently records the default input instead.
    cmd = ["pw-record", "--target", node, "--channels", "1", "--rate", str(RATE),
           "--format", "s16", "--raw", "-"]
    want = int(seconds * RATE) * 2
    got = 0
    peak = 0
    stalls = []
    with wave.open(path, "wb") as out, subprocess.Popen(cmd, stdout=subprocess.PIPE) as rec:
        out.setnchannels(1)
        out.setsampwidth(2)
        out.setframerate(RATE)
        start = last = time.monotonic()
        try:
            while got < want:
                chunk = rec.stdout.read1(min(65536, want - got))
                if not chunk:
                    break
                now = time.monotonic()
                if got and now - last > 0.1:
                    stalls.append(f"{now - start:.1f}s ({(now - last) * 1000:.0f} ms)")
                last = now
                chunk = chunk[: len(chunk) - len(chunk) % 2]
                out.writeframes(chunk)
                got += len(chunk)
                peak = max(peak, max(abs(int.from_bytes(chunk[i:i + 2], "little", signed=True))
                                     for i in range(0, len(chunk), 2)))
        except KeyboardInterrupt:
            pass
        finally:
            rec.terminate()
    secs = got / 2 / RATE
    print(f"recorded {secs:.2f} s to {path}, peak {20 * math.log10(max(peak, 1) / 32767):.0f} dBFS")
    if stalls:
        print("audio stalled at: " + ", ".join(stalls))
    if peak == 0:
        print(f"only silence: is the app open on the phone and the '{node}' source present?")
    print(f"play it with: pw-play {path}")


if __name__ == "__main__":
    main()
