"""Upgrade or roll back one dedicated Linux shell worker and its WASI components."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time

from client import call

FILES = ("bin/fungi-shell-worker", "components/shell.wasm", "components/http.wasm", "components/coreutils.wasm")


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def syncdir(directory):
    desc = os.open(directory, os.O_DIRECTORY)
    try:
        os.fsync(desc)
    finally:
        os.close(desc)


def replace_file(source, dest):
    with tempfile.NamedTemporaryFile(dir=dest.parent, delete=False) as temp:
        tmp = Path(temp.name)
    try:
        shutil.copy2(source, tmp)
        with tmp.open("rb") as stream:
            os.fsync(stream.fileno())
        os.replace(tmp, dest)
        syncdir(dest.parent)
    finally:
        tmp.unlink(missing_ok=True)


def record(path, value):
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as stream:
        json.dump(value, stream)
        stream.flush()
        os.fsync(stream.fileno())
        tmp = stream.name
    os.replace(tmp, path)
    syncdir(path.parent)


def content_id(files):
    return hashlib.sha256("".join(sha(p) for p in files).encode()).hexdigest()


def snapshot(root, sources):
    revision = content_id(sources)
    dest = root / revision
    if not dest.exists():
        with tempfile.TemporaryDirectory(dir=root) as temp:
            stage = Path(temp) / "snapshot"
            stage.mkdir()
            for name, source in zip(FILES, sources, strict=True):
                replace_file(source, stage / Path(name).name)
            if content_id([stage / Path(n).name for n in FILES]) != revision:
                raise ValueError("release changed during snapshot")
            stage.rename(dest)
            syncdir(root)
    return revision


def manage(home, fungi, action, package=None):
    home = home.resolve()
    # The worker must be adjacent to the actual daemon executable.
    fungi = fungi.resolve(strict=True)
    bundle = home / "shell-service"
    root = bundle / "releases"
    root.mkdir(mode=0o700, exist_ok=True)
    destinations = [fungi.with_name("fungi-shell-worker")] + [bundle / Path(n).name for n in FILES[1:]]
    recipe = bundle / "shell.fungi.md"
    ports = re.findall(r"^      port: (\d+)$", recipe.read_text(), re.M)
    port, = ports
    token = (bundle / "token").read_text().strip()
    state_path = root / "state.json"

    def service(*args):
        subprocess.run([fungi, "--fungi-dir", home, "service", *args], check=True, timeout=90,
                       stdout=subprocess.PIPE, text=True)

    def activate(revision):
        sources = [root / revision / Path(n).name for n in FILES]
        if content_id(sources) != revision:
            raise ValueError("snapshot checksum mismatch")
        service("stop", "wasi-shell")
        for src, dst in zip(sources, destinations, strict=True):
            replace_file(src, dst)
        service("apply", "wasi-shell", recipe, "--start", "--yes")
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            try:
                code, result = call(f"http://127.0.0.1:{port}", token, "/eval", "true")
                if code == 200 and result.get("status") == 0:
                    return
            except (OSError, EOFError):
                pass
            time.sleep(.25)
        raise TimeoutError("service failed the authenticated readiness check")

    with (root / ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        state = json.loads(state_path.read_text()) if state_path.exists() else {}
        if state.get("pending"):
            activate(state["active"])
            state.pop("pending")
            record(state_path, state)
        if action == "recover":
            return
        active = snapshot(root, destinations)
        if state and state["active"] != active:
            raise ValueError("installed artifacts differ from the recorded revision")
        if action == "upgrade":
            manifest = {}
            for line in (package / "SHA256SUMS").read_text().splitlines():
                checksum, filename = line.split("  ", 1)
                manifest[filename] = checksum
            sources = [package / n for n in FILES]
            target = snapshot(root, sources)
            if any(sha(root / target / Path(n).name) != manifest[n] for n in FILES):
                raise ValueError("package checksum mismatch")
        else:
            target = state.get("previous")
            if not target:
                raise ValueError("no previous release")
        if active == target:
            return
        old = dict(state, active=active)
        record(state_path, dict(old, pending=target))
        try:
            activate(target)
        except Exception:
            activate(active)
            record(state_path, old)
            raise
        record(state_path, {"active":target, "previous":active})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("upgrade", "rollback", "recover"))
    parser.add_argument("--home", type=Path, required=True)
    parser.add_argument("--fungi", type=Path, required=True)
    parser.add_argument("--package", type=Path)
    opts = parser.parse_args()
    if opts.action == "upgrade" and opts.package is None:
        parser.error("upgrade requires --package")
    manage(opts.home, opts.fungi, opts.action, opts.package)
