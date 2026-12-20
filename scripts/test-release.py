"""Offline checks for the release command. Every GitHub call is a test double."""

import hashlib
import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch

release = runpy.run_path(str(Path(__file__).with_name("release.py")))


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.dist = Path(scratch.name)
        for host in ("macos-arm64", "linux-arm64", "linux-x64"):
            file = self.dist / f"finch-{host}.tar.gz"
            file.write_bytes(host.encode())
            digest = hashlib.sha256(file.read_bytes()).hexdigest()
            (self.dist / f"{file.name}.sha256").write_text(f"{digest}  {file.name}\n")
        self.env = {
            "GITHUB_REPOSITORY": "example/finch", "GITHUB_SHA": "abcd",
            "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/tags/1.0",
        }

    def test_accepted_tags(self):
        for tag in ("1.0", "1.0.0", "v1.0", "v1.0.0"):
            self.assertEqual(release["version"](tag), "1.0.0")
        self.assertEqual(release["version"]("v12.10.11"), "12.10.11")
        for tag in ("1", "v1.0-rc.1", "01.0", "1.0.1.2", "1.0.x", "main", "1.0\n"):
            with self.assertRaises(ValueError):
                release["version"](tag)

    def test_only_tested_files_are_attached_to_existing_tag(self):
        with patch.dict(os.environ, self.env), patch("subprocess.run") as run, \
                patch("subprocess.check_output", return_value="abcd\n") as resolve:
            release["publish"](self.dist)
        self.assertIn("repos/example/finch/commits/tags/1.0", resolve.call_args.args[0])
        run.assert_called_once()
        args = run.call_args.args[0]
        self.assertEqual(args[:4], ["gh", "release", "create", "1.0"])
        self.assertIn("--verify-tag", args)
        self.assertIn("Finch 1.0.0", args)
        self.assertCountEqual(args[-6:], [str(p) for p in self.dist.iterdir()])
        self.assertTrue(run.call_args.kwargs["check"])

    def assert_stopped(self, commit="abcd", **changes):
        with patch.dict(os.environ, {**self.env, **changes}), patch("subprocess.run") as run, \
                patch("subprocess.check_output", return_value=commit):
            with self.assertRaises(ValueError):
                release["publish"](self.dist)
        run.assert_not_called()

    def test_no_publish_from_branch_manual_run_or_moved_tag(self):
        self.assert_stopped(GITHUB_REF="refs/heads/main")
        self.assert_stopped(GITHUB_EVENT_NAME="workflow_dispatch")
        self.assert_stopped(GITHUB_REF="refs/tags/1.0.0-beta")
        self.assert_stopped(commit="changed")

    def test_missing_damaged_or_extra_assets_stop_publication(self):
        extra = self.dist / "local.log"
        extra.write_text("not an asset")
        self.assert_stopped()
        extra.unlink()
        archive = self.dist / "finch-linux-x64.tar.gz"
        archive.write_bytes(b"truncated")
        self.assert_stopped()
        archive.unlink()
        self.assert_stopped()


if __name__ == "__main__":
    unittest.main()
