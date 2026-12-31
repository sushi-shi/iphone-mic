#!/usr/bin/env python3
"""Print usbmuxd's numeric DeviceID for a USB-attached iPhone.

plumesign's `--udid` flag takes this number, not the UDID, and the number
changes every time the phone reconnects (replug, reboot).

Usage: tools/usbmux-id.py [UDID]   (default: the first USB device)
"""
import plistlib
import socket
import struct
import sys

SOCKET = "/var/run/usbmuxd"
TIMEOUT = 10  # seconds; a stuck usbmuxd accepts connections and never answers
NOT_ATTACHED = 3  # exit status, apart from real errors, for the renew script


def list_devices():
    request = plistlib.dumps(
        {"MessageType": "ListDevices", "ProgName": "iphone-mic", "ClientVersionString": "iphone-mic"}
    )
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(TIMEOUT)
        s.connect(SOCKET)
        # Header: total length, version 1, message type 8 (plist), tag.
        s.sendall(struct.pack("<IIII", 16 + len(request), 1, 8, 1) + request)
        header = recv_exact(s, 16)
        length = struct.unpack("<I", header[:4])[0]
        reply = plistlib.loads(recv_exact(s, length - 16))
    return reply.get("DeviceList", [])


def recv_exact(s, n):
    data = b""
    while len(data) < n:
        chunk = s.recv(n - len(data))
        if not chunk:
            raise ConnectionError("usbmuxd closed the connection")
        data += chunk
    return data


def main():
    wanted = sys.argv[1].replace("-", "").upper() if len(sys.argv) > 1 else None
    try:
        devices = list_devices()
    except TimeoutError:
        sys.exit("usbmuxd isn't answering; try: sudo systemctl restart usbmuxd")
    except OSError as e:
        sys.exit(f"usbmuxd not reachable at {SOCKET}: {e}")
    for d in devices:
        props = d.get("Properties", {})
        if props.get("ConnectionType") != "USB":
            continue
        serial = props.get("SerialNumber", "").replace("-", "").upper()
        if wanted is None or serial == wanted:
            print(d["DeviceID"])
            return
    print("no iPhone attached over USB" + (f" with UDID {sys.argv[1]}" if wanted else ""), file=sys.stderr)
    sys.exit(NOT_ATTACHED)


if __name__ == "__main__":
    main()
