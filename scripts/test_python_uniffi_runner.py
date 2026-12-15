"""Unit tests for the local runner; no V8 build required."""

import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "runner", Path(__file__).with_name("test-python-uniffi.py")
)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


class RunnerTests(unittest.TestCase):
    def test_missing_bindgen(self):
        with (
            patch.object(sys, "argv", ["runner"]),
            patch.object(runner.shutil, "which", return_value=None),
        ):
            self.assertEqual(runner.main(), 1)

    def test_wrong_bindgen_version(self):
        with (
            patch.object(sys, "argv", ["runner"]),
            patch.object(runner, "require_tool", return_value="bindgen"),
            patch.object(
                subprocess, "check_output", return_value="uniffi-bindgen 0.31.0"
            ),
        ):
            self.assertEqual(runner.main(), 1)

    def test_existing_library_uses_current_python_and_cleans_up(self):
        with tempfile.TemporaryDirectory() as directory:
            library = Path(directory) / "input.so"
            library.write_bytes(b"test library")
            calls = []

            def run(command, **kwargs):
                calls.append(command)
                if command[0] == sys.executable:
                    out = Path(kwargs["cwd"])
                    self.assertTrue((out / "libmcp_v8_uniffi.so").exists())
                    self.assertEqual(kwargs["env"]["PYTHONPATH"], str(out))
                    self.output_directory = out

            with (
                patch.object(sys, "platform", "linux"),
                patch.object(sys, "argv", ["runner", "--library", str(library)]),
                patch.object(runner, "require_tool", return_value="bindgen"),
                patch.object(
                    subprocess, "check_output", return_value="uniffi-bindgen 0.32.0\n"
                ),
                patch.object(subprocess, "run", side_effect=run),
            ):
                self.assertEqual(runner.main(), 0)
            self.assertEqual(len(calls), 2)
            self.assertEqual(calls[1][0], sys.executable)
            self.assertEqual(calls[1][-1], "--require-v8-sandbox")
            self.assertFalse(self.output_directory.exists())

    def test_subprocess_failure_is_reported(self):
        with (
            patch.object(sys, "argv", ["runner"]),
            patch.object(runner, "require_tool", return_value="bindgen"),
            patch.object(
                subprocess,
                "check_output",
                side_effect=subprocess.CalledProcessError(1, "bindgen"),
            ),
        ):
            self.assertEqual(runner.main(), 1)

    def test_sandbox_traces_only_the_embedded_host(self):
        with tempfile.TemporaryDirectory() as directory:
            library = Path(directory) / "input.so"
            library.write_bytes(b"test library")
            with (
                patch.object(sys, "platform", "linux"),
                patch.object(
                    sys, "argv", ["runner", "--library", str(library), "--require-v8-sandbox"]
                ),
                patch.object(runner, "require_tool", return_value="bindgen"),
                patch.object(subprocess, "check_output", return_value="uniffi-bindgen 0.32.0"),
                patch.object(subprocess, "run") as run,
            ):
                self.assertEqual(runner.main(), 0)
            generate, execute = [call.args[0] for call in run.call_args_list]
            self.assertEqual(generate[:2], ["bindgen", "generate"])
            self.assertEqual(Path(execute[1]).name, "check-no-subprocess.sh")
            self.assertEqual(execute[2], sys.executable)
            self.assertEqual(execute[-1], "--require-v8-sandbox")

    def test_default_build_uses_embedded_driver(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            calls = []

            def run(command, **kwargs):
                calls.append(command)
                if command[0] == "bash":
                    env = kwargs["env"]
                    self.assertEqual(env["PROFILE"], "release")
                    artifact = (
                        Path(env["CARGO_TARGET_DIR"])
                        / "release"
                        / "libmcp_v8_uniffi.so"
                    )
                    artifact.parent.mkdir(parents=True)
                    artifact.write_bytes(b"test library")

            with (
                patch.object(runner, "ROOT", root),
                patch.object(sys, "platform", "linux"),
                patch.object(runner.platform, "libc_ver", return_value=("glibc", "2.39")),
                patch.object(sys, "argv", ["runner"]),
                patch.dict(
                    os.environ,
                    {"CARGO_BUILD_TARGET": "", "TARGET": ""},
                ),
                patch.object(runner, "require_tool", side_effect=lambda name: name),
                patch.object(
                    subprocess, "check_output", return_value="uniffi-bindgen 0.32.0"
                ),
                patch.object(subprocess, "run", side_effect=run),
            ):
                self.assertEqual(runner.main(), 0)
            self.assertEqual(calls[0], ["bash", str(root / "scripts/build-embedded.sh")])
            self.assertEqual(calls[2][-1], "--require-v8-sandbox")
            self.assertEqual(len(calls), 3)

    def test_unsupported_default_fails_before_build(self):
        with (
            patch.object(sys, "argv", ["runner"]),
            patch.object(runner.platform, "machine", return_value="aarch64"),
            patch.object(subprocess, "run") as run,
            self.assertRaises(SystemExit),
        ):
            runner.main()
        run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
