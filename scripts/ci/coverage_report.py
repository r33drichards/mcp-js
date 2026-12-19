"""Build the Rust coverage overview from the same LCOV files sent to Codecov."""

import json
import sys
from pathlib import Path
from urllib.parse import quote

REPO = "https://github.com/r33drichards/mcp-js"
PAGES = "https://r33drichards.github.io/mcp-js/coverage/"
SUITES = {
    "workspace": "Main workspace",
    "scheduler-core": "Scheduler core",
    "scheduler-runner": "Scheduler runner",
    # Deterministic simulation (turmoil) suites. They compile production
    # sources by path, so their files overlap the suites above; generate()
    # unions hits per line instead of double-counting or discarding them.
    "cluster-tests": "Cluster DST (turmoil)",
    "engine-cluster-tests": "Engine cluster DST (scenario harness)",
}


def read_lcov_details(path, root):
    files = {}
    details = {}
    entry = {}
    found, covered = set(), set()
    for line in path.read_text().splitlines():
        key, _, value = line.partition(":")
        if key in ("SF", "LF", "LH"):
            if key in entry:
                raise ValueError(f"Duplicate {key} in {path}")
            entry[key] = value
        elif key == "DA":
            number, hits = map(int, value.split(",", 2)[:2])
            if number < 1 or hits < 0:
                raise ValueError(f"Invalid line coverage in {path}")
            found.add(number)
            if hits:
                covered.add(number)
        elif key == "end_of_record":
            if not entry.get("SF") or "LH" not in entry or "LF" not in entry:
                raise ValueError(f"Incomplete coverage record in {path}")
            name = str(Path(entry["SF"]).resolve().relative_to(root))
            hit, total = int(entry["LH"]), int(entry["LF"])
            if not 0 <= hit <= total:
                raise ValueError(f"Invalid coverage for {name}")
            # Use LLVM's LF/LH totals for ordinary files. Rust #[path] imports
            # can produce multiple records for one file. Only complete DA
            # records allow a lossless union of their executable and hit lines.
            if name in files:
                old_found, old_covered = details[name]
                if (len(old_covered), len(old_found)) != files[name] or (
                    len(covered), len(found)
                ) != (hit, total):
                    raise ValueError(f"Incomplete line coverage for shared source {name}")
                found.update(old_found)
                covered.update(old_covered)
                hit, total = len(covered), len(found)
            files[name] = (hit, total)
            details[name] = (found, covered)
            entry = {}
            found, covered = set(), set()
    if entry or found or not any(total for _, total in files.values()):
        raise ValueError(f"Incomplete or empty report: {path}")
    return files, details


def read_lcov(path, root):
    return read_lcov_details(path, root)[0]


def totals(files):
    hit = sum(h for h, _ in files.values())
    total = sum(t for _, t in files.values())
    return {"covered": hit, "lines": total, "percent": round(100 * hit / total, 2)}


def badge(percent):
    label = f"{percent:.2f}%"
    color = "#16803c" if percent >= 80 else "#9a6000"
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="146" height="20"
 role="img" aria-label="Rust coverage: {label}">
<title>Rust coverage: {label}</title>
<rect width="146" height="20" rx="3" fill="{color}"/>
<path d="M3 0H89V20H3Q0 20 0 17V3Q0 0 3 0" fill="#555"/>
<g fill="white" font-family="Verdana,DejaVu Sans,sans-serif" font-size="11" text-anchor="middle">
<text x="44.5" y="14">Rust coverage</text><text x="117.5" y="14">{label}</text>
</g></svg>
"""


def generate(out, sha):
    files, details, suites = {}, {}, {}
    for key in SUITES:
        suite, suite_details = read_lcov_details(
            out / "lcov" / f"{key}.lcov", Path.cwd()
        )
        suites[key] = totals(suite)
        for name, (hit, total) in suite.items():
            if name not in files:
                files[name] = (hit, total)
                details[name] = suite_details[name]
                continue
            # DST suites recompile production sources by path. Union the
            # per-line hits so simulation coverage credits the owning file
            # once; suite rows above stay per-suite and are not additive.
            # Only complete DA records allow a lossless union.
            found, covered = suite_details[name]
            old_found, old_covered = details[name]
            if (len(old_covered), len(old_found)) != files[name] or (
                len(covered),
                len(found),
            ) != (hit, total):
                raise ValueError(
                    f"Incomplete line coverage for shared source {name}"
                )
            found = found | old_found
            covered = covered | old_covered
            details[name] = (found, covered)
            files[name] = (len(covered), len(found))

    total = totals(files)
    summary = out / "summary"
    data = {"commit": sha, "total": total, "suites": suites}
    (summary / "coverage.json").write_text(json.dumps(data, indent=2) + "\n")
    (summary / "coverage.svg").write_text(badge(total["percent"]))

    commit = f"{REPO}/commit/{sha}"
    md = [
        "# Rust line coverage",
        "",
        f"Measured [`{sha[:8]}`]({commit}) · [Browse the latest main report]({PAGES})",
        "",
        "| Test suite | Lines covered | Missed | Coverage |",
        "| --- | ---: | ---: | ---: |",
    ]
    rows = []
    for key, label in SUITES.items():
        item = suites[key]
        hit, count = item["covered"], item["lines"]
        percent = f'{item["percent"]:.2f}%'
        md.append(f"| {label} | {hit:,} / {count:,} | {count-hit:,} | {percent} |")
        rows.append(
            f'<tr><th><a href="{key}/index.html">{label}</a></th>'
            f'<td>{hit:,} / {count:,}</td><td>{count-hit:,}</td><td>{percent}</td></tr>'
        )

    hit, count = total["covered"], total["lines"]
    percent = f'{total["percent"]:.2f}%'
    md.append(f"| **All** | {hit:,} / {count:,} | {count-hit:,} | **{percent}** |")
    md.extend(
        [
            "",
            "DST suites recompile production sources by path; the All row "
            "unions per-line hits across suites, so suite rows overlap and "
            "are not additive.",
        ]
    )
    md.extend(["", "## Files with the most uncovered lines", "",
               "| File | Missed | Coverage |", "| --- | ---: | ---: |"])
    gaps = sorted((n-h, name, h, n) for name, (h, n) in files.items() if n > h)
    for missed, name, covered, lines in reversed(gaps[-15:]):
        md.append(f"| [`{name}`]({REPO}/blob/{sha}/{quote(name)}) | {missed:,} | {covered/lines:.2%} |")
    if not gaps:
        md.append("| All measured lines covered | 0 | 100% |")
    report = "\n".join(md) + "\n"
    (summary / "README.md").write_text(report)
    print(report)

    (out / "html" / "index.html").write_text(f"""<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Rust line coverage · mcp-v8</title>
<style>
body {{max-width:48rem;margin:8vh auto;padding:0 1rem;font:1rem/1.5 system-ui;color:#15293d}}
a {{color:#00659c}} table {{border-collapse:collapse;width:100%}}
th,td {{padding:.75rem .3rem;text-align:right;border-bottom:1px solid #d3dce5}}
th:first-child {{text-align:left}} td {{font-variant-numeric:tabular-nums}}
</style></head><body><main>
<p>mcp-v8 · <a href="{commit}">{sha[:8]}</a></p>
<h1>Rust line coverage</h1>
<p><strong>{percent}</strong> of measured lines covered ({hit:,} of {count:,}).</p>
<p>Select a suite to inspect coverage by file and line.</p>
<table><thead><tr><th>Test suite</th><th>Lines covered</th><th>Missed</th><th>Coverage</th></tr></thead>
<tbody>{''.join(rows)}</tbody></table>
</main></body></html>
""")


if __name__ == "__main__":
    generate(Path(sys.argv[1]), sys.argv[2])
