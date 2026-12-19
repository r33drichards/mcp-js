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
        da = "".join(
            f"DA:{n},{1 if n <= hit else 0}\n" for n in range(1, lines + 1)
        )
        path.write_text(
            f"SF:{Path.cwd() / filename}\n{da}LF:{lines}\nLH:{hit}\nend_of_record\n"
        )
        return path

    def test_weighted_coverage_and_links(self):
        self.record("workspace", "server/src/lib.rs", 5, 10)
        self.record("scheduler-core", "scheduler-core/src/core.rs", 1, 1)
        self.record("scheduler-runner", "scheduler-runner/src/main.rs", 3, 3)
        # DST suites recompile production sources; identical hits union
        # into the All total instead of double-counting.
        self.record("cluster-tests", "server/src/lib.rs", 5, 10)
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

    def test_dst_hits_union_across_suites_without_double_counting(self):
        # Workspace covers lines 1-2, cluster DST covers 2-3 of the same
        # file: All must be 3/3, not 4 covered of 6.
        self.record("workspace", "server/src/cluster.rs", 2, 3)
        path = self.out / "lcov" / "cluster-tests.lcov"
        path.write_text(
            f"SF:{Path.cwd() / 'server/src/cluster.rs'}\n"
            "DA:1,0\nDA:2,1\nDA:3,1\nLF:3\nLH:2\nend_of_record\n"
        )
        self.record("scheduler-core", "scheduler-core/src/core.rs", 1, 1)
        self.record("scheduler-runner", "scheduler-runner/src/main.rs", 1, 1)
        with contextlib.redirect_stdout(io.StringIO()):
            generate(self.out, "abcd1234")
        data = json.loads((self.out / "summary" / "coverage.json").read_text())
        self.assertEqual(data["total"], {"lines": 5, "covered": 5, "percent": 100.0})
        self.assertEqual(data["suites"]["cluster-tests"]["covered"], 2)

    def test_incomplete_da_unions_as_lower_bound_across_suites(self):
        # CI cluster.rs: LF exceeds DA lines in a suite. Union must not
        # crash or overstate: total = max LF, covered = max LH/DA union.
        for suite in SUITES:
            path = self.out / "lcov" / f"{suite}.lcov"
            path.write_text(
                f"SF:{Path.cwd() / 'server/src/cluster.rs'}\n"
                "DA:1,1\nDA:2,0\nLF:3\nLH:1\nend_of_record\n"
            )
        with contextlib.redirect_stdout(io.StringIO()):
            generate(self.out, "abcd1234")
        data = json.loads((self.out / "summary" / "coverage.json").read_text())
        self.assertEqual(data["total"], {"lines": 3, "covered": 1, "percent": 33.33})

    def test_shared_rust_source_merges_hits_by_line_within_one_suite(self):
        name = "mcp-js-runtime/src/shared/engine/blob.rs"
        alias = f"server/metadata-store/src/../../../{name}"
        path = self.out / "lcov" / "workspace.lcov"
        path.write_text(
            f"SF:{Path.cwd() / alias}\nDA:5,1\nDA:6,0\nDA:8,0\nLF:3\nLH:1\nend_of_record\n"
            f"SF:{name}\nDA:5,2\nDA:6,1\nDA:7,0\nLF:3\nLH:2\nend_of_record\n"
            f"SF:{name}\nDA:7,1\nLF:1\nLH:1\nend_of_record\n"
        )
        self.assertEqual(read_lcov(path, Path.cwd()), {name: (3, 4)})

    def test_ambiguous_shared_line_totals_union_as_lower_bound(self):
        path = self.out / "lcov" / "workspace.lcov"
        complete = "SF:src/lib.rs\nDA:1,1\nLF:1\nLH:1\nend_of_record\n"
        for details in ("", "DA:1,0\n", "DA:1,1\nDA:2,0\n"):
            incomplete = f"SF:src/lib.rs\n{details}LF:1\nLH:1\nend_of_record\n"
            for records in (complete + incomplete, incomplete + complete):
                path.write_text(records)
                hit, total = read_lcov(path, Path.cwd())["src/lib.rs"]
                self.assertEqual(hit, 1)
                self.assertGreaterEqual(total, 1)

    def test_reject_empty_incomplete_and_invalid_data(self):
        path = self.record("workspace", "server/src/lib.rs", 2, 1)
        with self.assertRaises(ValueError):
            read_lcov(path, Path.cwd())
        for contents in ("", "SF:src/main.rs\nLF:10\nLH:5\n", "SF:src/main.rs\nLF:1\nend_of_record\n"):
            path.write_text(contents)
            with self.assertRaises(ValueError):
                read_lcov(path, Path.cwd())
