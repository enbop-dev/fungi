import hashlib
import json
import os
import stat
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier
from unittest.mock import patch

from report import report, save


class ReportTests(unittest.TestCase):
    def test_binary_and_non_overlapping_matches(self):
        data = b"\x00\xffaa aaaaa"
        self.assertEqual(
            report(data, b"10\n", "aa"),
            {"bytes": 10, "matches": 3, "sha256": hashlib.sha256(data).hexdigest()},
        )
        self.assertEqual(report(b"", b"0\n", "x")["matches"], 0)
        self.assertEqual(report(b"a" * 65536, b"65536\n", "a" * 48)["matches"], 1365)

    def test_limits_and_exact_count(self):
        for count in (b"2\n", b"01\n", b"1", b"1\r\n", b" 1\n", b"1\n\n"):
            with self.subTest(count=count), self.assertRaises(ValueError):
                report(b"x", count, "x")
        for term in ("", "-n", " a", "a\n", "a/..", "a$()", "é", "a" * 49):
            with self.subTest(term=term), self.assertRaises(ValueError):
                report(b"x", b"1\n", term)
        with self.assertRaises(ValueError):
            report(b"x" * 65537, b"65537\n", "x")


class SaveTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.out = self.root / "out"
        self.out.mkdir(mode=0o700)
        self.file = self.out / "result.json"
        self.result = report(b"sample", b"6\n", "a")

    def test_reject_invalid_path_permissions_and_extra_data(self):
        path = str(self.out)
        for bad in ("out", path + "/.", path + "/../out", path + "/", "/" + path):
            with self.subTest(path=bad), self.assertRaises(ValueError):
                save(bad, self.result)
        with self.assertRaises(ValueError):
            save(path, {**self.result, "data": "sample"})
        with patch("report.os.geteuid", return_value=os.geteuid() + 1):
            with self.assertRaises(ValueError):
                save(path, self.result)
        self.out.chmod(0o755)
        with self.assertRaises(ValueError):
            save(path, self.result)
        self.assertFalse(self.file.exists())

    def test_reject_symlink_at_each_level(self):
        alias = self.root / "alias"
        alias.symlink_to(self.root)
        for path in (alias, alias / "out"):
            with self.assertRaises(OSError):
                save(str(path), self.result)
        target = self.root / "unexpected"
        self.file.symlink_to(target)
        with self.assertRaises(FileExistsError):
            save(str(self.out), self.result)
        self.assertFalse(target.exists())

    def test_only_one_writer_wins(self):
        barrier = Barrier(4)

        def write(term):
            result = report(b"aaabbb", b"6\n", term)
            barrier.wait(timeout=5)
            try:
                save(str(self.out), result)
            except FileExistsError:
                return None
            return result

        with ThreadPoolExecutor(max_workers=4) as pool:
            winners = [result for result in pool.map(write, ("a", "ab", "x", "b")) if result]
        self.assertEqual(winners, [json.loads(self.file.read_bytes())])
        self.assertEqual(stat.S_IMODE(self.file.stat().st_mode), 0o600)
        with self.assertRaises(FileExistsError):
            save(str(self.out), self.result)
        self.assertEqual(json.loads(self.file.read_bytes()), winners[0])


if __name__ == "__main__":
    unittest.main()
