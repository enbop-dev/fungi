"""Materialize the verified Brush release and apply the pilot's pipe extension."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parent
CRATE = "brush-core-0.6.0"
SHA256 = "396ad7b0278bde970da6598d0d2c11eac2516d2b17bae188d1e7ba8ab9a5e886"


def main():
    patch = ROOT / "brush-core.patch"
    vendor = ROOT / "vendor"
    vendor.mkdir(exist_ok=True)
    dest = vendor / "brush-core"
    stamp = hashlib.sha256(patch.read_bytes()).hexdigest()
    if dest.exists():
        if (dest / ".fungi-patch").read_text() == stamp:
            return
        raise RuntimeError(f"remove the generated directory {dest} and rerun after a patch change")
    with tempfile.TemporaryDirectory(dir=vendor) as tmp:
        tmp = Path(tmp)
        cache = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "registry/cache"
        archive = next(cache.glob(f"*/{CRATE}.crate"), None)
        if archive is None:
            archive = tmp / "brush.crate"
            with urlopen(f"https://static.crates.io/crates/brush-core/{CRATE}.crate", timeout=30) as src:
                with archive.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
        if hashlib.sha256(archive.read_bytes()).hexdigest() != SHA256:
            raise ValueError("Brush release checksum mismatch")
        with tarfile.open(archive) as tar:
            tar.extractall(tmp, filter="data")
        src = tmp / CRATE
        subprocess.run(["patch", "-p1", "-i", str(patch)], cwd=src, check=True)
        (src / ".fungi-patch").write_text(stamp)
        src.rename(dest)


if __name__ == "__main__":
    main()
