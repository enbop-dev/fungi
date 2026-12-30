import hashlib
import json
import socket
import subprocess
import sys
import time
import unittest
from concurrent.futures import ThreadPoolExecutor, wait

from types import SimpleNamespace
from unittest.mock import patch

from client import exchange, invoke, request, route, run_cli


def query(term):
    return json.dumps({"name": "search_input", "arguments": {"term": term}}).encode()


class RequestTests(unittest.TestCase):
    def test_literal_and_limits(self):
        term = "0 .,_-" + "a" * 42
        raw = query(term).ljust(4096)
        self.assertEqual(request(raw), term)
        with self.assertRaises(ValueError):
            request(raw + b" ")
        for term in (None, False, 1, [], "", "-n", "a/b", "a;b", "a\n", "é", "a" * 49):
            with self.subTest(term=term), self.assertRaises(ValueError):
                request(query(term))

    def test_exact_utf8_object_and_unique_keys(self):
        raw = query("line")
        for bad in (
            b"[]", b"{}", raw + b"{}", raw + b"\xff", raw.decode().encode("utf-16"),
            raw.replace(b"search_input", b"exec"),
            raw.replace(b'"line"', b'"line","path":"other"'),
            raw.replace(b'"line"', b'"line","term":"line"'),
            b'{"name":"search_input",' + raw[1:],
            b'{"target":"other",' + raw[1:],
        ):
            with self.subTest(raw=bad), self.assertRaises(ValueError):
                request(bad)


LOCAL, TARGET = "A" * 52, "B" * 52
DEVICE = ("device", "get", TARGET)
INSPECT = ("service", "inspect", "tools@" + TARGET, "--verbose")
CONNECT = ("service", "connect", "tools@" + TARGET + "/main")
ENTRY = {"name": "main", "protocol": "/fungi/service-port/tools/main/0.1.0"}
SERVICE = {
    "name": "tools", "runtime": "wasmtime", "phase": "running", "entries": [ENTRY],
    "metadata": {"usage": {"kind": "raw", "path": None}, "icon_url": None},
}


class RouteTests(unittest.TestCase):
    def setUp(self):
        self.replies = {
            ("info", "rpc-address"): "127.0.0.1:5001",
            ("info", "id"): LOCAL,
            DEVICE: f"Device ID: {TARGET}\nName: example",
            INSPECT: json.dumps(SERVICE),
            CONNECT: "127.0.0.1:5002",
        }

    def cli(self, *args):
        return self.replies[args]

    def test_fixed_target_and_loopback_forward(self):
        self.assertEqual(route(self.cli, LOCAL, TARGET), 5002)
        for address in ("localhost:1", "0.0.0.0:1", "127.0.0.1:0", "127.0.0.1:65536",
                        "prefix 127.0.0.1:1", "127.0.0.1:1\n127.0.0.1:2"):
            self.replies[CONNECT] = address
            with self.subTest(address=address), self.assertRaises(ValueError):
                route(self.cli, LOCAL, TARGET)

    def test_validate_before_forwarding(self):
        del self.replies[CONNECT]
        for local, target in ((LOCAL[:8], TARGET), (LOCAL, "alias"), (LOCAL, "0" * 52),
                              (LOCAL, LOCAL)):
            with self.subTest(local=local, target=target), self.assertRaises(ValueError):
                route(self.cli, local, target)
        for command, value in (
            (("info", "rpc-address"), "0.0.0.0:5001"), (("info", "id"), TARGET),
            (DEVICE, ""), (DEVICE, f"Device ID: {LOCAL}\nDevice ID: {TARGET}"),
        ):
            original = self.replies[command]
            self.replies[command] = value
            with self.subTest(command=command, value=value), self.assertRaises(ValueError):
                route(self.cli, LOCAL, TARGET)
            self.replies[command] = original
        for change in (
            {"name": "other"}, {"runtime": "native"}, {"phase": "stopped"},
            {"entries": []}, {"entries": [ENTRY, ENTRY]},
            {"entries": [{**ENTRY, "protocol": "/other"}]},
        ):
            self.replies[INSPECT] = json.dumps({**SERVICE, **change})
            with self.subTest(change=change), self.assertRaises(ValueError):
                route(self.cli, LOCAL, TARGET)


class InvocationTests(unittest.TestCase):
    def test_only_verified_input_can_produce_a_report(self):
        config = SimpleNamespace(local=LOCAL, target=TARGET, sha256="0" * 64, save_dir="private")
        with (patch("client.sys.stdin"), patch("client.read_bounded", return_value=query("a")),
              patch("client.route", return_value=5002), patch("client.save") as save,
              patch("client.exchange", side_effect=[b"abc", b"3\n"] * 3)):
            deadline = time.monotonic() + 5
            self.assertEqual(invoke(config, deadline), {"ok": False, "error": "input_mismatch"})
            save.assert_not_called()
            config.sha256 = hashlib.sha256(b"abc").hexdigest()
            config.save_dir = None
            reply = invoke(config, deadline)
            self.assertTrue(reply["ok"])
            self.assertFalse(reply["saved"])
            save.assert_not_called()
            config.save_dir = "private"
            save.side_effect = FileExistsError
            self.assertEqual(invoke(config, deadline), {"ok": False, "error": "save_failed"})
            save.assert_called_once_with("private", reply["result"])


class ProcessTests(unittest.TestCase):
    def test_cli_is_reaped_after_deadline_or_oversized_output(self):
        config = SimpleNamespace(fungi="fungi", node="/node")
        launch = subprocess.Popen
        for size, error in [(0, TimeoutError), (65537, ValueError)]:
            children = []

            def fixture(command, **kwargs):
                self.assertEqual(command, ["fungi", "--fungi-dir", "/node", "info", "id"])
                code = f"import time; print('x' * {size}, flush=True); time.sleep(8)"
                child = launch([sys.executable, "-I", "-c", code], **kwargs)
                children.append(child)
                return child

            with self.subTest(size=size), patch("client.subprocess.Popen", fixture):
                with self.assertRaises(error):
                    run_cli(config, time.monotonic() + (3 if size else 0.5), "info", "id")
                self.assertIsNotNone(children[0].returncode)


class ExchangeTests(unittest.TestCase):
    def transact(self, response, op="cat", eof=True):
        with socket.socket() as listener, ThreadPoolExecutor(1) as pool:
            listener.bind(("127.0.0.1", 0))
            listener.listen(1)
            listener.settimeout(3)
            deadline = time.monotonic() + (3 if eof else 0.5)
            client = pool.submit(exchange, listener.getsockname()[1], op, deadline)
            with listener.accept()[0] as peer:
                peer.settimeout(3)
                with peer.makefile("rb") as stream:
                    self.assertEqual(stream.readline(64), f"{op} input.txt\n".encode())
                peer.sendall(response)
                if eof:
                    peer.shutdown(socket.SHUT_WR)
                self.assertTrue(wait([client], timeout=4).done)
                return client

    def test_binary_payload_and_fixed_commands(self):
        data = bytes(range(256)) * 256
        self.assertEqual(self.transact(b"OK 65536\n" + data).result(), data)
        self.assertEqual(self.transact(b"OK 2\n3\n", "wc").result(), b"3\n")
        with self.assertRaises(ValueError):
            exchange(0, "cat other.txt\nwc", time.monotonic())

    def test_bad_frames(self):
        for reply in (b"ERR denied\n", b"OK 3", b"OK -1\n", b"OK 03\nabc",
                      b"OK 3\nab", b"OK 3\nabcd", b"OK 65537\n" + b"x" * 65537):
            with self.subTest(header=reply[:12]):
                client = self.transact(reply)
                with self.assertRaises(ValueError):
                    client.result()

    def test_deadline_includes_eof(self):
        client = self.transact(b"OK 3\nabc", eof=False)
        with self.assertRaises(TimeoutError):
            client.result()


if __name__ == "__main__":
    unittest.main()
