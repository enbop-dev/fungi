"""Run one structured search on an operator-selected Fungi tool service."""

import argparse
import json
import os
import re
import select
import socket
import subprocess
import sys
import time

from report import TERM, report, save


MAX_CALL = 4096
MAX_DATA = 65536
TIMEOUT = 60
ENTRY = {"name": "main", "protocol": "/fungi/service-port/tools/main/0.1.0"}
TOOL = {
    "type": "function",
    "function": {
        "name": "search_input",
        "description": "Count non-overlapping literal matches in the approved input.",
        "parameters": {
            "type": "object",
            "properties": {"term": {"type": "string", "pattern": "^" + TERM + "$"}},
            "required": ["term"],
            "additionalProperties": False,
        },
    },
}


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError
    return obj


def request(raw):
    if len(raw) > MAX_CALL:
        raise ValueError
    call = json.loads(raw.decode("utf-8"), object_pairs_hook=unique)
    if not isinstance(call, dict) or call.keys() != {"name", "arguments"}:
        raise ValueError
    args = call["arguments"]
    if call["name"] != "search_input" or not isinstance(args, dict) or args.keys() != {"term"}:
        raise ValueError
    term = args["term"]
    if not isinstance(term, str) or not re.fullmatch(TERM, term):
        raise ValueError
    return term


def loopback(address):
    match = re.fullmatch(r"127\.0\.0\.1:([1-9][0-9]{0,4})", address)
    if not match or int(match[1]) > 65535:
        raise ValueError
    return int(match[1])


def check_ids(local, target):
    if local == target or not all(re.fullmatch("[1-9A-HJ-NP-Za-km-z]{40,80}", peer)
                                  for peer in (local, target)):
        raise ValueError


def route(cli, local, target):
    check_ids(local, target)
    loopback(cli("info", "rpc-address"))
    if cli("info", "id") != local:
        raise ValueError
    if cli("device", "get", target).partition("\n")[0] != "Device ID: " + target:
        raise ValueError
    service = "tools@" + target
    info = json.loads(cli("service", "inspect", service, "--verbose"), object_pairs_hook=unique)
    if (not isinstance(info, dict) or info.get("name") != "tools"
            or info.get("runtime") != "wasmtime" or info.get("phase") != "running"
            or info.get("entries") != [ENTRY]):
        raise ValueError
    return loopback(cli("service", "connect", service + "/main"))


def remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError
    return seconds


def read_bounded(fd, limit, deadline):
    data = bytearray()
    while len(data) <= limit:
        if not select.select([fd], [], [], remaining(deadline))[0]:
            raise TimeoutError
        try:
            part = os.read(fd, min(8192, limit + 1 - len(data)))
        except BlockingIOError:
            continue
        if not part:
            return bytes(data)
        data.extend(part)
    raise ValueError


def run_cli(config, deadline, *args):
    command = [config.fungi, "--fungi-dir", config.node, *args]
    with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as child:
        try:
            data = read_bounded(child.stdout.fileno(), MAX_DATA, deadline)
            if child.wait(timeout=remaining(deadline)):
                raise ValueError
        finally:
            if child.poll() is None:
                child.kill()
    return data.decode("utf-8").removesuffix("\n")


def exchange(port, op, deadline):
    if op not in ("cat", "wc"):
        raise ValueError
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as client:
        client.settimeout(remaining(deadline))
        client.connect(("127.0.0.1", port))
        client.settimeout(remaining(deadline))
        client.sendall((op + " input.txt\n").encode("ascii"))
        # The service cancels on early EOF. Keep the write half open.
        client.setblocking(False)
        response = read_bounded(client.fileno(), MAX_DATA + len(b"OK 65536\n"), deadline)
    header, newline, data = response.partition(b"\n")
    if not newline or len(data) > MAX_DATA or header != b"OK %d" % len(data):
        raise ValueError
    return data


def invoke(config, deadline):
    stage = "invalid_call"
    try:
        term = request(read_bounded(sys.stdin.fileno(), MAX_CALL, deadline))
        stage = "target_unavailable"
        port = route(lambda *args: run_cli(config, deadline, *args), config.local, config.target)
        stage = "service_failed"
        data = exchange(port, "cat", deadline)
        count = exchange(port, "wc", deadline)
        stage = "input_mismatch"
        result = report(data, count, term)
        if result["sha256"] != config.sha256:
            raise ValueError
        remaining(deadline)
        if config.save_dir is not None:
            stage = "save_failed"
            save(config.save_dir, result)
        return {"ok": True, "result": result, "saved": config.save_dir is not None}
    except (TimeoutError, subprocess.TimeoutExpired):
        return {"ok": False, "error": "deadline"}
    except (ValueError, RecursionError, OSError):
        return {"ok": False, "error": stage}


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--fungi", required=True, help="absolute path to a trusted executable")
    parser.add_argument("--node", required=True, help="absolute path of the dedicated client node")
    parser.add_argument("--local", required=True, help="expected client peer ID")
    parser.add_argument("--target", required=True, help="approved tool server peer ID")
    parser.add_argument("--sha256", required=True, help="approved input digest in lowercase hex")
    parser.add_argument("--save-dir", help="create result.json once in this private local directory")
    parser.add_argument("--capabilities", action="store_true", help="show configured policy and tools")
    config = parser.parse_args()
    try:
        check_ids(config.local, config.target)
    except ValueError:
        parser.error("supply distinct full peer IDs")
    if not all(os.path.isabs(p) for p in (config.fungi, config.node)):
        parser.error("supply absolute executable and node paths")
    if not re.fullmatch("[0-9a-f]{64}", config.sha256):
        parser.error("invalid input digest")
    if config.capabilities:
        print(json.dumps({
            "local": config.local, "target": config.target, "service": "tools/main",
            "read": "/data/input.txt", "sha256": config.sha256, "commands": ["cat", "wc -c"],
            "local_create": "result.json" if config.save_dir is not None else None,
            "request_bytes": MAX_CALL, "file_bytes": MAX_DATA, "command_output_bytes": MAX_DATA,
            "response_bytes": 256, "deadline_seconds": TIMEOUT, "tools": [TOOL],
        }))
        return 0
    reply = invoke(config, time.monotonic() + TIMEOUT)
    print(json.dumps(reply, separators=(",", ":")))
    return 0 if reply["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
