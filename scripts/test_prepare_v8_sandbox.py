"""Offline tests for the embedded V8 workspace and native kit."""

import hashlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "prepare", Path(__file__).with_name("prepare-v8-sandbox.py")
)
prepare = importlib.util.module_from_spec(spec)
spec.loader.exec_module(prepare)


class PrepareSandboxTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.pins = json.loads(prepare.MANIFEST.read_bytes())

    def test_rejects_drift_from_cargo_lock(self):
        prepare.expected_lock(self.pins)
        self.pins["deno_core"]["rev"] = "0" * 40
        with self.assertRaisesRegex(ValueError, "revision differs"):
            prepare.expected_lock(self.pins)

    def test_prepared_workspace_includes_proxy_inputs(self):
        prepare.link_workspace_sources(self.root, (prepare.ROOT / "Cargo.toml").read_text())
        for path in ("server/Cargo.toml", "mcp-js-runtime/Cargo.toml", "vendor/rmcp/Cargo.toml", "policies/mcp_proxy.rego"):
            self.assertTrue((self.root / path).samefile(prepare.ROOT / path))

    def test_corrupt_cached_download_is_rejected(self):
        pin = self.pins["rusty_v8"]
        (self.root / f"rusty_v8-{pin['sha256']}").write_bytes(b"corrupt")
        with self.assertRaisesRegex(ValueError, "expected SHA-256"):
            prepare.download("rusty_v8", pin, self.root)

    def test_kit_is_specific_to_target_pins_archive_and_bindings(self):
        for name in prepare.KIT_FILES:
            (self.root / name).write_text(name)
        metadata = {
            "target": prepare.MUSL,
            "pins": prepare.digest(prepare.MANIFEST),
            "sha256": {name: prepare.digest(self.root / name) for name in prepare.KIT_FILES},
        }
        manifest = self.root / "v8.json"
        manifest.write_text(json.dumps(metadata))
        self.assertEqual(prepare.check_bundle(self.root, prepare.MUSL), metadata)
        with self.assertRaisesRegex(ValueError, "does not match"):
            prepare.check_bundle(self.root, prepare.GNU)
        for name in prepare.KIT_FILES:
            with self.subTest(name=name):
                (self.root / name).write_text("other build")
                with self.assertRaisesRegex(ValueError, "expected SHA-256"):
                    prepare.check_bundle(self.root, prepare.MUSL)
                (self.root / name).write_text(name)
        metadata["pins"] = "0" * 64
        manifest.write_text(json.dumps(metadata))
        with self.assertRaisesRegex(ValueError, "does not match"):
            prepare.check_bundle(self.root, prepare.MUSL)

    def test_uniffi_profiles_are_explicit_and_forwarded(self):
        for package in ("mcp-v8-uniffi", "mcp-v8-uniffi-python"):
            cargo = prepare.tomllib.loads((prepare.ROOT / package / "Cargo.toml").read_text())
            self.assertEqual(cargo["features"]["default"], ["v8-sandbox"])
            for feature in ("legacy-v8", "v8-sandbox"):
                self.assertEqual(cargo["features"][feature], [f"server/{feature}"])

    def test_export_requires_a_sandboxed_release_for_the_requested_libc(self):
        gn = self.root / prepare.MUSL / "release/build/gn_out"
        (gn / "obj").mkdir(parents=True)
        (gn / "obj/librusty_v8.a").touch()
        flags = """is_debug = false
v8_enable_sandbox = true
v8_enable_pointer_compression = true
use_allocator_shim = false
use_partition_alloc_as_malloc = false
use_musl = true
"""
        with patch.dict(os.environ, CARGO_TARGET_DIR=str(self.root)):
            for name in ("is_debug", "v8_enable_sandbox", "v8_enable_pointer_compression",
                         "use_allocator_shim", "use_partition_alloc_as_malloc", "use_musl"):
                with self.subTest(name=name):
                    (gn / "args.gn").write_text(flags.replace(name, "other_" + name))
                    with self.assertRaisesRegex(ValueError, "GN configuration"):
                        prepare.export_native(self.root / "kit", prepare.MUSL)

    def test_glibc_export_accepts_explicit_target_and_rejects_ambiguous_builds(self):
        with patch.dict(os.environ, CARGO_TARGET_DIR=str(self.root)):
            for path, message in (
                (f"{prepare.GNU}/release/build/gn_out", "GN configuration"),
                ("release/gn_out", "exactly one"),
            ):
                gn = self.root / path
                (gn / "obj").mkdir(parents=True)
                (gn / "obj/librusty_v8.a").touch()
                (gn / "args.gn").touch()
                with self.assertRaisesRegex(ValueError, message):
                    prepare.export_native(self.root / "kit", prepare.GNU)

    def test_only_matching_pins_reuse_build_outputs(self):
        stage = self.root / "stage"
        output = self.root / "prepared"
        target = output / "target"
        output.mkdir()
        with patch.object(prepare, "OUTPUT", output):
            (stage / "sandbox-deps").mkdir(parents=True)
            prepare.install_workspace(stage)
            target.mkdir()
            (stage / "sandbox-deps").mkdir()
            prepare.install_workspace(stage)
            self.assertTrue(target.exists())
            (output / "sandbox-deps/manifest").write_text("old pins")
            (stage / "sandbox-deps").mkdir()
            prepare.install_workspace(stage)
            self.assertFalse(target.exists())

    def test_modified_patch_stops_before_cargo_or_downloads(self):
        self.pins["deno_core"]["patches"][0]["sha256"] = "0" * 64
        with patch.object(subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, "expected SHA-256"):
                prepare.prepare_sources(self.root, self.pins)
            run.assert_not_called()

    def archive(self, name, stamp, data):
        archive = self.root / name
        with tarfile.open(archive, "w:gz") as f:
            entry = tarfile.TarInfo("example/file")
            entry.size = len(data)
            entry.mtime = stamp
            f.addfile(entry, io.BytesIO(data))
        return archive

    def test_patch_requires_matching_context(self):
        source = self.archive("test.tar.gz", 0, b"changed\nold\nfooter\n")
        diff = self.root / "drift.patch"
        diff.write_text("--- a/file\n+++ b/file\n@@ -1,3 +1,3 @@\n heading\n-old\n+new\n footer\n")
        with self.assertRaises(subprocess.CalledProcessError):
            prepare.patch_sources(self.root, {"test": source}, {"test": [diff]})

    def test_vendor_hash_ignores_gitiles_request_time_only(self):
        def digest(stamp, data):
            src = self.archive("source.tar.gz", stamp, data)
            out = self.root / "vendor.tar"
            subprocess.run(
                [sys.executable, prepare.ROOT / "scripts/normalize-v8-sandbox-vendor.py", src, out],
                check=True,
            )
            return hashlib.sha256(out.read_bytes()).digest()

        original = digest(1.001, b"first")
        self.assertEqual(original, digest(2.002, b"first"))
        self.assertNotEqual(original, digest(1.001, b"second"))


if __name__ == "__main__":
    unittest.main()
