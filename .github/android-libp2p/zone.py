"""Loopback-only emulator DNS. Never forward queries or log unrelated names."""
import socket
import struct
import time
import sys
from pathlib import Path

NAMES = {
    f"{case}.{context}.test"
    for case in ("tcp", "quic", "generic")
    for context in ("native", "app")
}


def reply(packet):
    if len(packet) < 17:
        return None
    ident, flags, count = struct.unpack_from("!HHH", packet)
    if count != 1 or flags & 0xF800:
        return None
    labels, pos = [], 12
    while pos < len(packet):
        size = packet[pos]
        pos += 1
        if not size:
            break
        if size > 63 or pos + size > min(len(packet), 266):
            return None
        labels.append(packet[pos:pos + size])
        pos += size
    if pos + 4 > len(packet):
        return None
    name = b".".join(labels).lower().decode("ascii", errors="replace")
    kind, cls = struct.unpack_from("!HH", packet, pos)
    valid = name in NAMES and cls == 1
    answer = b""
    if valid and kind == 1:
        answer = struct.pack("!HHHIH4B", 0xc00c, 1, 1, 0, 4, 127, 0, 0, 1)
        print("A", name, flush=True)
    if name in ("unsupported.test", "_dnsaddr.unsupported.test", "learned.test",
                "relay.test", "_dnsaddr.relay.test"):
        print("UNEXPECTED", name, flush=True)
    header = struct.pack("!6H", ident, 0x8180 if valid else 0x8183, 1, bool(answer), 0, 0)
    return header + packet[12:pos + 4] + answer


if __name__ == "__main__":
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server:
        server.bind(("127.0.0.1", 53))
        server.settimeout(1)
        deadline = time.monotonic() + 1500
        print("READY", flush=True)
        while time.monotonic() < deadline and not Path(sys.argv[1]).exists():
            try:
                data, sender = server.recvfrom(4096)
            except socket.timeout:
                continue
            result = reply(data)
            if result:
                server.sendto(result, sender)
