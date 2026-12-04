#!/usr/bin/env python3
"""Send one shell operation to the client's Fungi forwarding endpoint."""
import argparse
import json
from pathlib import Path
import sys
import re
import select
import time
import uuid

from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener
from urllib.parse import urlsplit


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def call(base, token, path, script=""):
    url = urlsplit(base)
    if (url.scheme != "http" or url.hostname != "127.0.0.1" or url.username is not None
            or not url.port or url.path or url.query or url.fragment):
        raise ValueError("use the http://127.0.0.1:PORT address from fungi service connect")
    opener = build_opener(ProxyHandler({}), NoRedirect())
    request = Request(base + path, data=script.encode(), method="POST")
    if token:
        request.add_header("Authorization", "Bearer " + token)
    try:
        with opener.open(request, timeout=55) as response:
            return response.status, json.load(response)
    except HTTPError as error:
        body = error.read()
        return error.code, json.loads(body) if body.startswith(b"{") else {}


def follow(base, token, run):
    """Line-oriented terminal with reconnectable output and foreground input."""
    prefix = f"/runs/{run}"
    shown = {"stdout": 0, "stderr": 0}
    eof = False
    while True:
        try:
            code, state = call(base, token, prefix + "/status")
            if code not in (200, 202):
                raise RuntimeError(f"run lookup returned HTTP {code}")
            for name, stream in [("stdout", sys.stdout), ("stderr", sys.stderr)]:
                value = state.get(name, "")
                stream.write(value[shown[name]:])
                stream.flush()
                shown[name] = max(len(value), shown[name])
            if state["state"] != "running":
                if state.get("error"):
                    print(state["error"], file=sys.stderr)
                if state.get("truncated"):
                    print("[output truncated]", file=sys.stderr)
                return state.get("status", 1)
            if eof:
                time.sleep(.12)
            elif select.select([sys.stdin], [], [], .12)[0]:
                line = sys.stdin.readline()
                code, _ = call(base, token, prefix + ("/stdin" if line else "/eof"), line)
                if code not in (200, 409):
                    print(f"input rejected (HTTP {code})", file=sys.stderr)
                eof = not line
        except KeyboardInterrupt:
            call(base, token, prefix + "/cancel")


def terminal(base, token, attach):
    if attach:
        return follow(base, token, attach)
    while True:
        try:
            script = input("fungi$ ")
        except EOFError:
            return 0
        except KeyboardInterrupt:
            print()
            continue
        if not script.strip():
            continue
        run = uuid.uuid4().hex
        print(f"[run {run}]", file=sys.stderr, flush=True)
        code, _ = call(base, token, f"/runs/{run}/interactive", script)
        if code != 202:
            print(f"submit returned HTTP {code}", file=sys.stderr)
            continue
        status = follow(base, token, run)
        if status:
            print(f"[exit {status}]", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", help="HTTP URL printed by fungi service connect")
    parser.add_argument("token_file", type=Path)
    parser.add_argument("operation", choices=("eval", "cancel", "catalog", "argv", "submit", "status", "term"))
    parser.add_argument("--id", help="32 lowercase hexadecimal digits; use the same ID to retry or attach")
    args = parser.parse_args()
    if args.id and not re.fullmatch("[a-f0-9]{32}",args.id):
        parser.error("invalid run ID")
    if args.operation in ("submit", "status") and not args.id:
        parser.error("submit and status require --id")
    base, token = args.base.rstrip("/"), args.token_file.read_text().strip()
    if args.operation == "term":
        return terminal(base, token, args.id)
    path = f"/runs/{args.id}/{args.operation}" if args.operation in ("submit","status") else "/" + args.operation
    body = sys.stdin.read() if args.operation in ("eval","argv","submit") else ""
    code, result = call(base, token, path, body)
    print(json.dumps({"http":code, **result},ensure_ascii=False))
    if result.get("state") in ("unknown","failed"):
        return 1
    return result.get("status",0) if 200 <= code < 300 else 1


if __name__ == "__main__":
    raise SystemExit(main())
