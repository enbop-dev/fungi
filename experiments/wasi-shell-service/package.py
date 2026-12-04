"""Build a standalone Linux pilot archive from the four locked builds and official uutils."""
import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile

from provision import UUTILS_SHA256
from release import sha

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]


def package(args):
    if sha(args.uutils) != UUTILS_SHA256:
        raise ValueError("unexpected uutils component")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output.parent) as tmp:
        root = Path(tmp) / "fungi-wasi-shell-linux-x86_64"
        for name in ("bin","components","licenses","source"):
            (root / name).mkdir(parents=True)
        for key, dest in [("fungi","bin/fungi"), ("lab","bin/fungi-lab"), ("worker","bin/fungi-shell-worker"),
                          ("shell","components/shell.wasm"), ("http","components/http.wasm"), ("uutils","components/coreutils.wasm")]:
            shutil.copy2(getattr(args,key),root/dest)
        for name in ("client.py","release.py","acceptance.py","terminal_acceptance.py","provision.py",
                     "scenario.py","shell.fungi.md.in","README.md"):
            shutil.copy2(HERE/name,root/name)
        (root/"run-lab").write_text(
            '#!/bin/sh\nset -eu\ncd "$(dirname "$0")"\n'
            'exec python3 ./scenario.py --fungi ./bin/fungi --lab ./bin/fungi-lab --worker ./bin/fungi-shell-worker '
            '--shell ./components/shell.wasm --http ./components/http.wasm --uutils ./components/coreutils.wasm "$@"\n')
        (root/"run-lab").chmod(0o755)
        shutil.copy2(REPO/"LICENSE",root/"licenses/Fungi")
        shutil.copy2(args.uutils.with_name("LICENSE"),root/"licenses/uutils")
        cache=Path(os.environ.get("CARGO_HOME",Path.home()/".cargo"))/"registry/src"
        for crate in ("brush-core-0.6.0","brush-builtins-0.3.0","wasmtime-48.0.9"):
            license_file=next(cache.glob("*/"+crate+"/LICENSE"))
            shutil.copy2(license_file,root/"licenses"/crate)
        def git(*cmd):
            return subprocess.check_output(["git",*cmd],cwd=REPO)
        (root/"source/BASE").write_bytes(git("rev-parse","HEAD"))
        patch=git("diff","--binary","HEAD","--","crates/daemon")
        for name in git("ls-files","--others","--exclude-standard","--","crates/daemon").decode().splitlines():
            diff=subprocess.run(["git","diff","--no-index","--","/dev/null",name],cwd=REPO,capture_output=True)
            if diff.returncode != 1:
                raise RuntimeError(f"failed to include {name}")
            patch+=diff.stdout
        (root/"source/fungi-daemon.patch").write_bytes(patch)
        for name in git("ls-files","--cached","--others","--exclude-standard","--","experiments/wasi-shell-service").decode().splitlines():
            dest=root/"source"/name
            dest.parent.mkdir(exist_ok=True,parents=True)
            shutil.copy2(REPO/name,dest,follow_symlinks=False)
        (root/"SHA256SUMS").write_text("".join(f"{sha(p)}  {p.relative_to(root)}\n"
                                      for p in sorted(root.rglob("*")) if p.is_file()))
        archive=Path(tmp)/"packed.tar.gz"
        with tarfile.open(archive,"w:gz",compresslevel=2) as tar:
            tar.add(root,arcname=root.name)
        os.replace(archive,args.output)


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    for key in ("fungi","lab","worker","shell","http","uutils","output"):
        parser.add_argument("--"+key,required=True,type=Path)
    package(parser.parse_args())
