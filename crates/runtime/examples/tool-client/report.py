"""Summarize tool output and optionally save a new local report on Linux."""

import hashlib
import json
import os
import re
import stat


TERM = r"[A-Za-z0-9][A-Za-z0-9 .,_-]{0,47}"


def report(data: bytes, count: bytes, term: str) -> dict:
    """Check wc -c against cat and count non-overlapping literal matches."""
    if not isinstance(data, bytes) or len(data) > 65536:
        raise ValueError("invalid input data")
    if not isinstance(count, bytes) or count != f"{len(data)}\n".encode("ascii"):
        raise ValueError("unexpected byte count")
    if not isinstance(term, str) or not re.fullmatch(TERM, term):
        raise ValueError("invalid search term")
    return {
        "bytes": len(data),
        "matches": data.count(term.encode("ascii")),
        "sha256": hashlib.sha256(data).hexdigest(),
    }


def save(directory: str, result: dict) -> None:
    """Write one summary to an existing private directory chosen by the operator."""
    if not isinstance(result, dict) or result.keys() != {"bytes", "matches", "sha256"}:
        raise ValueError("invalid report fields")
    size, matches, digest = result["bytes"], result["matches"], result["sha256"]
    if type(size) is not int or type(matches) is not int or not 0 <= matches <= size <= 65536:
        raise ValueError("invalid report counts")
    if not isinstance(digest, str) or not re.fullmatch("[0-9a-f]{64}", digest):
        raise ValueError("invalid report digest")

    if not isinstance(directory, str) or not directory.startswith("/"):
        raise ValueError("expected an absolute output directory")
    parts = directory.split("/")[1:]
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError("invalid output path component")

    # Pin each directory as we walk it. O_NOFOLLOW alone checks only the last name.
    flags = os.O_DIRECTORY | os.O_NOFOLLOW | os.O_RDONLY
    parent = os.open("/", flags)
    try:
        for part in parts:
            child = os.open(part, flags, dir_fd=parent)
            os.close(parent)
            parent = child
        info = os.fstat(parent)
        if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
            raise ValueError("output directory must be owned by the current user with mode 0700")
        create = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
        fd = os.open("result.json", create, 0o600, dir_fd=parent)
        with os.fdopen(fd, "w", encoding="ascii") as output:
            os.fchmod(fd, 0o600)
            json.dump(result, output, sort_keys=True)
            output.write("\n")
    finally:
        os.close(parent)
