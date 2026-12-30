"""Check a fresh Brush service fixture via its loopback or forwarded TCP port."""

import socket
import sys


def request(port, command):
    with socket.create_connection(("127.0.0.1", port), timeout=60) as client:
        client.sendall(command.encode("ascii") + b"\n")
        with client.makefile("rb") as response:
            return response.read(4096 + 32)


def check(port):
    for command, expected in [
        ('NAME=Fungi; echo "hello $NAME"', b"OK 12\nhello Fungi\n"),
        ("echo $NAME", b"ERR denied\n"),
        ("cat ../input.txt", b"ERR denied\n"),
        ("echo $(id)", b"ERR denied\n"),
        ("cat < input.txt | head -n 2 | wc -l > result.txt", b"OK 0\n"),
        ("echo overwrite > result.txt", b"ERR output\n"),
        ("cat result.txt", b"OK 2\n2\n"),
    ]:
        if request(port, command) != expected:
            raise SystemExit(f"unexpected reply for {command!r}")
        print(f"passed: {command}")


if __name__ == "__main__":
    check(int(sys.argv[1]))
