"""Exercise the PR release policy without Git history or registry access."""

import contextlib
from pathlib import Path
import tempfile
import tomllib
import unittest

from runtime_release import CRATE, candidate_version, release_version, requested, stage


class RuntimeReleaseTest(unittest.TestCase):
    def test_request_does_not_need_changed_files(self):
        self.assertTrue(requested({"action": "labeled", "label": {"name": "runtime-rc"}}))

    def test_existing_label_never_requests_another_candidate(self):
        pr = {"labels": [{"name": "runtime-rc"}]}
        for action in ("opened", "reopened", "ready_for_review", "synchronize", "unlabeled"):
            self.assertFalse(requested({"action": action, "pull_request": pr}), action)
        self.assertFalse(requested({
            "action": "labeled", "label": {"name": "mrev"}, "pull_request": pr,
        }))

    def prepare_crate(self):
        self.enterContext(contextlib.chdir(self.enterContext(tempfile.TemporaryDirectory())))
        CRATE.mkdir()
        package = 'name = "mcp-js-runtime"\nversion = "0.1.9"\n'
        other = '[[package]]\nname = "other"\nversion = "0.1.9"\n'
        (CRATE / "Cargo.toml").write_text("[package]\n" + package)
        (CRATE / "Cargo.lock").write_text("[[package]]\n" + package + other)
        (CRATE / "README.md").write_text('mcp-js-runtime = "0.1.9"\n/mcp-js-runtime/0.1.9/source/')

    def test_version_and_exact_pin(self):
        self.prepare_crate()
        version = stage(candidate_version("0.1.9", 490, 12345))
        self.assertEqual(version, "0.1.10-rc.490.12345")
        self.assertEqual(version, candidate_version("0.1.9", 490, "12345"))
        self.assertNotEqual(version, candidate_version("0.1.9", 490, "12346"))
        self.assertEqual(tomllib.loads((CRATE / "Cargo.toml").read_text())["package"]["version"], version)
        packages = tomllib.loads((CRATE / "Cargo.lock").read_text())["package"]
        self.assertEqual([p["version"] for p in packages], [version, "0.1.9"])
        self.assertEqual((CRATE / "README.md").read_text().splitlines()[0], f'mcp-js-runtime = "={version}"')

    def test_stable_release_uses_tag_and_preserves_dependency_resolution(self):
        self.prepare_crate()
        sha = "a" * 40
        version = stage(release_version("refs/tags/v0.25.0", sha, sha))
        self.assertEqual(version, "0.25.0")
        self.assertEqual(tomllib.loads((CRATE / "Cargo.toml").read_text())["package"]["version"], version)
        packages = tomllib.loads((CRATE / "Cargo.lock").read_text())["package"]
        self.assertEqual([p["version"] for p in packages], [version, "0.1.9"])
        self.assertEqual((CRATE / "README.md").read_text(),
                         'mcp-js-runtime = "0.25.0"\n/mcp-js-runtime/0.25.0/source/')

    def test_reject_nonrelease_refs_and_moved_tags(self):
        sha = "a" * 40
        for ref in ("refs/heads/v1.0.0", "refs/tags/v1.0.0-rc.1", "refs/tags/v1.0.0+build",
                    "refs/tags/v01.2.3", "refs/tags/v1.2.3\n"):
            with self.assertRaises(ValueError, msg=ref):
                release_version(ref, sha, sha)
        with self.assertRaises(ValueError):
            release_version("refs/tags/v1.0.0", sha, "b" * 40)

    def test_reject_nonstable_base(self):
        with self.assertRaises(ValueError):
            candidate_version("0.1.1-rc.1", 490, 1)
