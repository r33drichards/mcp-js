"""Exercise the PR release policy with local Git history and no registry access."""

import contextlib
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest

from runtime_release import CRATE, candidate_version, relevant, stage


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


class RuntimeReleaseTest(unittest.TestCase):
    def setUp(self):
        self.enterContext(contextlib.chdir(self.enterContext(tempfile.TemporaryDirectory())))
        git("init", "-q")
        git("config", "user.name", "Test")
        git("config", "user.email", "test@example.com")
        self.base = self.commit("README.md")

    def commit(self, filename, content="change"):
        path = Path(filename)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
        git("add", ".")
        git("commit", "-qm", "Change a file")
        return git("rev-parse", "HEAD")

    def event(self, action="opened", before=None):
        return {
            "action": action,
            "before": before,
            "pull_request": {"base": {"sha": self.base}, "head": {"sha": git("rev-parse", "HEAD")}},
        }

    def test_new_runtime_changes(self):
        for path in ("src/shared/engine/console.js", "Cargo.toml", "Cargo.lock", "build.rs"):
            before = git("rev-parse", "HEAD")
            self.commit(CRATE / path)
            self.assertTrue(relevant(self.event("synchronize", before)), path)
        self.assertTrue(relevant(self.event("opened")))
        self.assertTrue(relevant(self.event("ready_for_review")))
        self.assertFalse(relevant(self.event("reopened")))

    def test_skip_unrelated_pr_and_followups(self):
        self.commit("wasm/src/main.rs")
        self.assertFalse(relevant(self.event()))
        before = self.commit(CRATE / "src/lib.rs")
        for path in ("README.md", "tests/runtime.rs", "uniffi/src/lib.rs"):
            self.commit(CRATE / path)
        self.commit(".github/workflows/rust-runtime.yml")
        self.assertFalse(relevant(self.event("synchronize", before)))

    def test_reverted_runtime_change(self):
        before = self.commit(CRATE / "src/lib.rs")
        git("revert", "--no-edit", "HEAD")
        self.assertFalse(relevant(self.event("synchronize", before)))

    def test_version_and_exact_pin(self):
        package = 'name = "mcp-js-runtime"\nversion = "0.1.9"\n'
        other = '[[package]]\nname = "other"\nversion = "0.1.9"\n'
        self.commit(CRATE / "Cargo.toml", "[package]\n" + package)
        self.commit(CRATE / "Cargo.lock", "[[package]]\n" + package + other)
        self.commit(CRATE / "README.md", 'mcp-js-runtime = "0.1.9"\n')
        version = stage(490, 12345)
        self.assertEqual(version, "0.1.10-rc.490.12345")
        self.assertEqual(version, candidate_version("0.1.9", 490, "12345"))
        self.assertNotEqual(version, candidate_version("0.1.9", 490, "12346"))
        self.assertEqual(tomllib.loads((CRATE / "Cargo.toml").read_text())["package"]["version"], version)
        packages = tomllib.loads((CRATE / "Cargo.lock").read_text())["package"]
        self.assertEqual([p["version"] for p in packages], [version, "0.1.9"])
        self.assertEqual((CRATE / "README.md").read_text(), f'mcp-js-runtime = "={version}"\n')

    def test_reject_nonstable_base(self):
        with self.assertRaises(ValueError):
            candidate_version("0.1.1-rc.1", 490, 1)
