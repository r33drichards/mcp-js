import contextlib
import io
import json
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

from coverage_report import SUITES, generate, read_lcov


class CoverageReportTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.out = Path(tmp.name)
        for directory in ("summary", "html", "lcov"):
            (self.out / directory).mkdir()

    def record(self, suite, filename, hit, lines):
        path = self.out / "lcov" / f"{suite}.lcov"
        path.write_text(f"SF:{Path.cwd() / filename}\nLF:{lines}\nLH:{hit}\nend_of_record\n")
        return path

    def test_weighted_coverage_and_links(self):
        self.record("workspace", "server/src/lib.rs", 5, 10)
        self.record("scheduler-core", "scheduler-core/src/core.rs", 1, 1)
        self.record("scheduler-runner", "scheduler-runner/src/main.rs", 3, 3)
        with contextlib.redirect_stdout(io.StringIO()):
            generate(self.out, "abcd1234")
        summary = self.out / "summary"
        data = json.loads((summary / "coverage.json").read_text())
        self.assertEqual(data["total"], {"lines": 14, "covered": 9, "percent": 64.29})
        badge = ET.parse(summary / "coverage.svg").getroot()
        self.assertIn("64.29%", badge.attrib["aria-label"])
        md = (summary / "README.md").read_text()
        self.assertIn("/blob/abcd1234/server/src/lib.rs", md)
        self.assertNotIn(str(Path.cwd()), md)
        html = (self.out / "html/index.html").read_text()
        for suite in SUITES:
            self.assertIn(f'href="{suite}/index.html"', html)

    def test_disallow_double_counting(self):
        for suite in SUITES:
            self.record(suite, "scheduler-core/src/core.rs", 1, 1)
        with self.assertRaisesRegex(ValueError, "Overlapping"):
            generate(self.out, "abcd1234")

    def test_reject_empty_incomplete_and_invalid_data(self):
        path = self.record("workspace", "server/src/lib.rs", 2, 1)
        with self.assertRaises(ValueError):
            read_lcov(path, Path.cwd())
        for contents in ("", "SF:src/main.rs\nLF:10\nLH:5\n"):
            path.write_text(contents)
            with self.assertRaises(ValueError):
                read_lcov(path, Path.cwd())
