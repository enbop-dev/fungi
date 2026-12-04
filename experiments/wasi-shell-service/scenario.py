#!/usr/bin/env python3
"""Run an AI-driven shell task through disposable Fungi peers."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import http.client
from urllib.parse import urlsplit
import functools
import json
import os
from pathlib import Path
import re
import socket
import sys
from http.client import HTTPException
from provision import provision
import shutil
import subprocess
import tempfile
import time
import uuid
from release import manage
from terminal_acceptance import exercise_terminal
from client import call
from acceptance import exercise, interactive_cancel, until


def cli(*args):
    result = subprocess.run(args, capture_output=True, text=True, timeout=90)
    if result.returncode:
        raise RuntimeError(f"{args}: {result.stderr or result.stdout}")
    return result.stdout


def investigate(base, token):
    def evaluate(script, code=0):
        http, result = call(base, token, "/eval", script)
        assert http == 200 and result["status"] == code and not result["truncated"], (http, result)
        return result["stdout"]

    assert call(base, None, "/eval", "printf unauthorized")[0] == 401
    sample = evaluate('export CASE=api-triage; IFS= read -r line < events.log; printf "%s\\n" "$line"')
    print("First log row:", sample.rstrip(), flush=True)
    assert sample.startswith("INFO "), sample

    # The caller chooses the delimiter and severity filter from the sample.
    assert evaluate(r'''while IFS=' ' read -r level detail; do
        if [[ $level == ERROR ]]; then printf '%s\n' "$detail"; fi
    done < events.log > errors.log''') == ""
    count = int(evaluate("wc -l < errors.log").strip())
    first = evaluate("head -n 1 < errors.log").strip()
    assert count == 2 and first == "api database timeout", (count, first)
    report = f"case=api-triage errors={count} first={first}"
    assert re.fullmatch(r"[a-z0-9 =-]+", report)
    saved = evaluate(f"printf '%s\\n' '{report}' > report.txt; "
                     'IFS= read -r result < report.txt; printf "%s\\n" "$result"')
    assert saved.strip() == report, saved
    print("Report retrieved:", saved.rstrip(), flush=True)

    # Exercise a real finite pipe and both permission boundaries.
    assert evaluate("printf '%s\\n' abc | wc -c") == "4\n"
    assert evaluate("printf '%0131072d' 0 | wc -c > bytes; head -n 1 < bytes") == "131072\n"
    assert evaluate("printf '%0131072d' 0 | wc -c | wc -c") == "7\n"
    early = evaluate("printf '%0131072d' 0 | head -c 1; printf ':%s' \"${PIPESTATUS[*]}\"")
    assert re.fullmatch(r"0:(?:1|141) 0", early), early
    assert evaluate("set -o pipefail; false | wc -l; printf '%s/%s' \"$?\" \"${PIPESTATUS[*]}\"; set +o pipefail") == "0\n1/1 0"
    assert evaluate("printf ignored | wc -l < events.log") == "6\n"
    assert re.fullmatch(r"(?:1|141) 0", evaluate(
        "printf '%0131072d' 0 | true; printf '%s' \"${PIPESTATUS[*]}\"")), "buffered pipe overflow"
    assert evaluate("printf '%016384d' 0 > long-line") == ""
    code, oversized = call(base, token, "/eval", "head -n 1 < long-line")
    assert code == 200 and oversized["status"] != 0 and not oversized["stdout"], oversized
    print("128 KiB streaming, three-stage pipeline, early reader close, pipefail and redirects verified", flush=True)
    assert evaluate("wc -l /outside-catalog", code=126) == ""
    assert evaluate("test ! -r /etc/passwd") == ""
    assert call(base, token, "/eval", "x" * 4097)[0] == 413
    http, result = call(base, token, "/eval", "printf '%016384d' 0")
    assert http == 200 and result["status"] == 0 and result["truncated"]
    assert len(result["stdout"]) == 8192

    with ThreadPoolExecutor(max_workers=1) as thread:
        run = thread.submit(call, base, token, "/eval", "printf '%0131072d' 0 | sleep 30")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if call(base, token, "/cancel")[0] == 202:
                break
            time.sleep(0.05)
        else:
            raise AssertionError("foreground WASI task never became cancellable")
        http, result = run.result()
        assert (http, result["status"]) == (200, 130), (http, result)

    assert call(base, token, "/cancel")[0] == 409
    assert evaluate('printf "%s %s\\n" "$PWD" "$CASE"') == "/work api-triage\n"
    print("Cancellation: HTTP 202, exit 130, then same /work session", flush=True)
    return saved


def wait_port(port, opened, timeout=240):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        with socket.socket() as sock:
            sock.settimeout(0.25)
            if (sock.connect_ex(("127.0.0.1", port)) == 0) == opened:
                return
        time.sleep(0.1)
    raise TimeoutError(f"port {port} expected open={opened}")


def scenarios(base, token, workspace):
    saved = investigate(base, token)
    assert (workspace / "report.txt").read_text() == saved

    def run(script):
        status, result = call(base, token, "/eval", script)
        assert (status, result["status"], result["truncated"]) == (200, 0, False), result
        return result["stdout"]

    # Discover the input files through the remote client, then use their actual contents.
    files = run("printf '%s\\n' project/*").splitlines()
    assert files == ["project/README", "project/settings"], files
    read_files = run('for f in project/*; do IFS= read -r val < "$f"; printf "%s\\n" "$val"; done')
    title, setting = read_files.splitlines()
    assert (title, setting) == ("Metrics collector", "interval=60")
    summary = run("IFS= read -r title < project/README; IFS= read -r setting < project/settings; "
                  "printf '%s (%s)\\n' \"$title\" \"$setting\" > summary.txt; head -n 1 < summary.txt")
    assert summary == f"{title} ({setting})\n"
    patch = run('IFS= read -r old < project/settings; [[ $old == interval=60 ]] && '
                'printf "interval=30\\n" > project/settings && IFS= read -r new < project/settings && '
                'printf -- "-%s\\n+%s\\n" "$old" "$new"')
    assert patch == "-interval=60\n+interval=30\n" and (workspace / "project/settings").read_text() == "interval=30\n"
    print("Project summary and conditional config edit verified through client B", flush=True)


def community_nodes(stack, lab, status, fungi):
    # Reuse the lab's ephemeral identities and one-way trust. Its restart command
    # reinstalls the local relay settings, so own the two replacement daemons here.
    for label in ("node_a", "node_b"):
        api = functools.partial(cli, fungi, "--fungi-dir", status[label]["dir"])
        for address in status["relay_addresses"]:
            api("relay", "remove", address)
        api("relay", "use-community", "on")
    lab("stop")

    def stop(proc):
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=8)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()

    for label, other in (("node_a", "node_b"), ("node_b", "node_a")):
        node = status[label]
        peer = status[other]["peer_id"]
        api = functools.partial(cli, fungi, "--fungi-dir", node["dir"])
        log = stack.enter_context(Path(node["log"]).open("a"))
        proc = subprocess.Popen([fungi, "--fungi-dir", node["dir"], "daemon"],
                                stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        stack.callback(stop, proc)
        deadline = time.monotonic() + 45
        while proc.poll() is None and time.monotonic() < deadline:
            try:
                if node["peer_id"] in api("info", "id"):
                    break
            except RuntimeError:
                pass
            time.sleep(0.25)
        else:
            raise RuntimeError(f"community-mode {label} failed to start")
        api("device", "address", "remove", peer, status["relay_addresses"][0] + "/p2p-circuit/p2p/" + peer)
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            report = api("connection", "relay-status", "--verbose")
            # Read the address from the running daemon's built-in relay configuration.
            ready = re.search(r"^\S+\s+yes\s+.*?(/[^\s]+)\n  peer_id=.*?(?:established_at|accepted_at)=[1-9]", report, re.M)
            if ready:
                api("device", "address", "add", peer, ready[1] + "/p2p-circuit/p2p/" + peer)
                print(f"{label} community relay reservation {ready[1]}", flush=True)
                break
            time.sleep(0.5)
        else:
            raise RuntimeError(f"{label} community relay reservation unavailable: {report}")


def run_lab(args):
    with tempfile.TemporaryDirectory(prefix="fungi-shell-e2e-") as directory, ExitStack() as processes:
        temp = Path(directory)
        binaries = temp / "bin"
        binaries.mkdir()
        fungi = binaries / "fungi"
        previous = args.previous_package
        worker = previous / "bin/fungi-shell-worker" if previous else args.worker
        for src, dest in [(args.fungi, fungi), (worker, binaries / "fungi-shell-worker")]:
            try:
                os.link(src, dest)
            except OSError:
                shutil.copy2(src, dest)
        lab_root = temp / "lab"
        lab = functools.partial(cli, args.lab, "--lab-dir", lab_root)
        host = None
        port = None
        applied = False
        try:
            lab("start", "--fungi-bin", fungi, "--trust", "a-trusts-b")
            status = json.loads(lab("status", "--json"))
            a, b = status["node_a"], status["node_b"]
            assert a["peer_id"] != b["peer_id"]
            host = functools.partial(cli, fungi, "--fungi-dir", a["dir"])
            client = functools.partial(cli, fungi, "--fungi-dir", b["dir"])
            if args.community_relay:
                community_nodes(processes, lab, status, fungi)
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = sock.getsockname()[1]
            components = ([previous / "components" / n for n in ("shell.wasm","http.wasm","coreutils.wasm")]
                          if previous else [args.shell,args.http,args.uutils])
            bundle = provision(Path(a["dir"]), *components, port)
            token_file = bundle / "token"
            token = token_file.read_text().strip()
            recipe = bundle / "shell.fungi.md"
            host("service", "apply", "wasi-shell", recipe, "--dry-run")
            began = time.monotonic()
            host("service", "apply", "wasi-shell", recipe, "--start", "--yes")
            applied = True
            wait_port(port, True)
            print(f"Cold worker ready in {time.monotonic() - began:.2f}s", flush=True)
            assert "listening 127.0.0.1:" in host("service", "logs", "wasi-shell", "--tail", "20")
            workspace, = (Path(a["dir"]) / "appdata/services").iterdir()
            (workspace / "events.log").write_text(
                "INFO api ready\nERROR api database timeout\nINFO cache warm\n"
                "WARN api retry scheduled\nERROR api upstream unavailable\nINFO api recovered\n")
            (workspace / "project").mkdir()
            (workspace / "project/README").write_text("Metrics collector\n")
            (workspace / "project/settings").write_text("interval=60\n")
            remote = f"wasi-shell@{a['peer_id']}"

            def connect():
                attached = client("service", "connect", remote, "api").strip().splitlines()[-1]
                assert re.fullmatch(r"127\.0\.0\.1:\d+", attached) and attached != f"127.0.0.1:{port}", attached
                return "http://" + attached

            base = connect()
            print(f"Fungi target {remote}, forwarding {base}", flush=True)
            if args.manual:
                print(f"client={base} token_file={token_file}", flush=True)
                input("Press Enter to stop the disposable lab.\n")
                return
            if previous:
                assert call(base,token,"/catalog")[0] == 404
                manage(Path(a["dir"]), fungi, "upgrade", args.candidate_package)
            exercise_terminal(base,token_file)
            receipt = exercise(base, token)
            interactive_cancel(base, token)
            scenarios(base, token, workspace)
            client("service", "disconnect", remote)
            wait_port(int(base.rsplit(":", 1)[1]), False)
            base = connect()
            assert call(base, token, "/eval", 'printf "%s" "$CASE"')[1]["stdout"] == "api-triage"
            interrupted = uuid.uuid4().hex
            payload = "printf 'claim\\n' >> affected; printf 'started\\n'; sleep 30"
            assert call(base,token,f"/runs/{interrupted}/submit",payload)[0] == 202
            until(base,token,interrupted,lambda result: result.get("stdout")=="started\n")
            endpoint=urlsplit(base)
            link=http.client.HTTPConnection(endpoint.hostname,endpoint.port,timeout=10)
            try:
                link.request("POST",f"/runs/{interrupted}/status",b"",{"Authorization":"Bearer "+token})
                response=link.getresponse()
                assert response.status==202
                response.read()
                route = client("connection", "overview", "--peer-id", a["peer_id"], "--protocol-name",
                               "/fungi/service-port/wasi-shell/api/0.1.0", "--verbose")
                print(route, flush=True)
                assert re.search(r"total_streams=[1-9]", route), route
            finally:
                link.close()
            host("service","stop","wasi-shell")
            wait_port(port, False)
            began = time.monotonic()
            host("service", "start", "wasi-shell")
            wait_port(port, True)
            assert call(base,token,f"/runs/{interrupted}/submit",payload)[1]["state"] == "unknown"
            assert call(base,token,"/eval","wc -l < affected")[1]["stdout"] == "1\n"
            assert until(base, token, receipt, lambda r: r["state"] == "done")["status"] == 0
            print(f"Restarted worker ready in {time.monotonic() - began:.2f}s", flush=True)
            code, result = call(base, token, "/eval",
                                'IFS= read -r summary < summary.txt; printf "%s|%s|%s" "$PWD" "$CASE" "$summary"')
            assert (code, result["status"], result["stdout"]) == (200, 0, "/work||Metrics collector (interval=60)"), result
            print("Reconnect retained variables. Restart during sleep ended the task, retained files and reset variables.", flush=True)
            if previous:
                manage(Path(a["dir"]),fungi,"rollback")
                assert call(base,token,"/catalog")[0] == 404
                assert call(base,token,"/eval","head -n 1 < project/settings")[1]["stdout"] == "interval=30\n"
                manage(Path(a["dir"]),fungi,"upgrade",args.candidate_package)
                assert call(base,token,f"/runs/{receipt}/status")[1]["state"] == "done"
                print("Previous release upgraded, rolled back, and upgraded again; token, files and receipts retained",flush=True)
            if args.check_deadline:
                code, result = call(base, token, "/eval", "sleep 30; sleep 30")
                assert code == 422 and "deadline" in result["error"], (code, result)
                assert call(base, token, "/eval", "true")[0] == 503
                host("service", "stop", "wasi-shell")
                wait_port(port, False)
                host("service", "start", "wasi-shell")
                wait_port(port, True)
                assert call(base, token, "/eval", "head -n 1 < project/settings")[1]["stdout"] == "interval=30\n"
                print("40s evaluation deadline, ended-session response and managed recovery verified", flush=True)
        except BaseException:
            if applied:
                print(host("service", "inspect", "wasi-shell"), file=sys.stderr)
                print(host("service", "logs", "wasi-shell", "--tail", "20"), file=sys.stderr)
            raise
        finally:
            try:
                if applied:
                    host("service", "stop", "wasi-shell")
                    wait_port(port, False)
            finally:
                processes.close()
                if (lab_root / "state.json").exists():
                    lab("stop")
                    stopped = json.loads(lab("status", "--json"))
                    assert not any(stopped[node]["running"] for node in ("relay", "node_a", "node_b"))
                    print("Service worker, two nodes and local relay stopped", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fungi", default=shutil.which("fungi"), type=Path)
    parser.add_argument("--community-relay", action="store_true", help="stop the local relay and use the built-in community relay")
    parser.add_argument("--check-deadline", action="store_true", help="exercise the real 40-second evaluation deadline and recover")
    parser.add_argument("--manual", action="store_true", help="keep the lab open on stdin for a client")
    parser.add_argument("--lab", default=shutil.which("fungi-lab"), type=Path)
    for option in ("worker", "shell", "http", "uutils"):
        parser.add_argument("--" + option, required=True, type=Path)
    parser.add_argument("--previous-package", type=Path, help="unpacked M1 package for upgrade and rollback acceptance")
    parser.add_argument("--candidate-package", type=Path, default=Path(__file__).resolve().parent)
    args = parser.parse_args()
    if args.fungi is None or args.lab is None:
        parser.error("provide --fungi and --lab or put both executables on PATH")
    run_lab(args)
