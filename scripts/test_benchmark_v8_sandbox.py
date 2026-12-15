"""Exercise the release comparison without linking or timing a mock engine."""

import contextlib
import importlib.util
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "benchmark", Path(__file__).with_name("benchmark-v8-sandbox.py")
)
benchmark = importlib.util.module_from_spec(spec)
spec.loader.exec_module(benchmark)


class BenchmarkTests(unittest.TestCase):
    def compare(self, sandbox_overrides=None):
        def sample(command, **kwargs):
            sandbox = command[0].name == "sandbox-bench"
            data = dict(
                sandbox=sandbox, debug_assertions=False, v8_version="test", libc="musl",
                latency_ns=[3_000_000 if sandbox else 1000] * 2,
                rss_kib=[2048, 2048, 1024], peak_rss_kib=65536 if sandbox else 2048,
            )
            if sandbox and sandbox_overrides:
                data.update(sandbox_overrides)
            return json.dumps(data)

        with tempfile.TemporaryDirectory() as directory:
            summary = Path(directory) / "summary.md"
            args = ["benchmark", "--binaries", directory, "--iterations", "2", "--summary", str(summary)]
            with (
                patch.object(sys, "argv", args),
                patch.object(subprocess, "check_output", side_effect=sample),
                contextlib.redirect_stdout(io.StringIO()) as output,
            ):
                benchmark.main()
            return json.loads(output.getvalue()), summary.read_text()

    def test_records_large_differences_for_review(self):
        report, summary = self.compare()
        self.assertEqual(report["transfer"]["sandbox_minus_legacy"]["median_ns"], 2_999_000)
        self.assertEqual(report["snapshot"]["sandbox"]["rss_growth_kib"], -1024)
        self.assertIn("musl", summary)
        self.assertIn("| transfer | Median (µs) | 1.00 | 3000.00 | +2999.00 |", summary)
        self.assertIn("| snapshot | Peak RSS (MiB) | 2.00 | 64.00 | +62.00 |", summary)

    def test_incompatible_measurements_are_rejected(self):
        for field, value in (("libc", "gnu"), ("v8_version", "other"),
                             ("sandbox", False), ("debug_assertions", True)):
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                self.compare({field: value})


if __name__ == "__main__":
    unittest.main()
