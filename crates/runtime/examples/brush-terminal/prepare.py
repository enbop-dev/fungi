"""Prepare a self-contained xterm.js page. No npm install or package scripts."""

import base64
import hashlib
import io
from pathlib import Path
import tarfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parent
OUT = ROOT / "generated"


def assets(name, version, digest, *files):
    url = f"https://registry.npmjs.org/@xterm/{name}/-/{name}-{version}.tgz"
    with urlopen(url, timeout=30) as response:
        data = response.read(4 * 1024 * 1024)
    if hashlib.sha512(data).digest() != base64.b64decode(digest):
        raise ValueError(f"bad npm integrity for {name}-{version}")
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        return [archive.extractfile("package/" + file).read().decode() for file in files]


def main():
    xterm, css, license_xterm = assets(
        "xterm", "6.0.0",
        "TQwDdQGtwwDt+2cgKDLn0IRaSxYu1tSUjgKarSDkUM0ZNiSRXFpjxEsvc/Zgc5kq5omJ+V0a8/kIM2WD3sMOYg==",
        "lib/xterm.js", "css/xterm.css", "LICENSE",
    )
    fit, license_fit = assets(
        "addon-fit", "0.11.0",
        "jYcgT6xtVYhnhgxh3QgYDnnNMYTcf8ElbxxFzX0IZo+vabQqSPAjC3c1wJrKB5E19VwQei89QCiZZP86DCPF7g==",
        "lib/addon-fit.js", "LICENSE",
    )
    script = "\n;\n".join([xterm, fit, (ROOT / "terminal.js").read_text("utf-8")])
    script = script.replace("\r\n", "\n").replace("\r", "\n")
    if "</script" in script.lower():
        raise ValueError("unexpected script terminator")
    page = (ROOT / "index.html").read_text("utf-8")
    page = page.replace("/* xterm.css */", css).replace("/* terminal.js */", script)
    page += f"\n<!-- @xterm/xterm\n{license_xterm}\n@xterm/addon-fit\n{license_fit}\n-->"
    OUT.mkdir(exist_ok=True)
    (OUT / "index.html").write_bytes(page.encode())
    (OUT / "script.sha256").write_bytes(base64.b64encode(hashlib.sha256(script.encode()).digest()))


if __name__ == "__main__":
    main()
