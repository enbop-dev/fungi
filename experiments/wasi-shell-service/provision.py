"""Provision a new per-node shell bundle before applying the service recipe."""
import argparse
import hashlib
from pathlib import Path
import secrets
import shutil
import tempfile

UUTILS_SHA256 = "22dfca8a882031b7c507bc5db981129eab642611baa3cf0a9b05866f63bbbc33"


def provision(home, shell, http, uutils, port):
    if not 1 <= port <= 65535:
        raise ValueError("choose a TCP port between 1 and 65535")
    bundle = home / "shell-service"
    if bundle.exists():
        raise FileExistsError(f"bundle already provisioned: {bundle}")
    with tempfile.TemporaryDirectory(dir=home, prefix=".shell-install-") as parent:
        stage = Path(parent) / "bundle"
        stage.mkdir(mode=0o700)
        for source, name in [(shell, "shell.wasm"), (http, "http.wasm"), (uutils, "coreutils.wasm")]:
            shutil.copyfile(source, stage / name)
        with (stage / "coreutils.wasm").open("rb") as component:
            if hashlib.file_digest(component, "sha256").hexdigest() != UUTILS_SHA256:
                raise ValueError("expected the official uutils 0.12.0 WASIp2 component")
        token = stage / "token"
        token.touch(mode=0o600)
        token.write_text(secrets.token_hex(32) + "\n")
        template = Path(__file__).with_name("shell.fungi.md.in").read_text()
        (stage / "shell.fungi.md").write_text(template.replace("@PORT@", str(port)))
        stage.rename(bundle)
    return bundle


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("home", "shell", "http", "uutils"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--port", required=True, type=int)
    bundle = provision(**vars(parser.parse_args()))
    print(bundle / "shell.fungi.md")
