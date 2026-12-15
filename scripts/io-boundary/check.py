"""Keep ambient host I/O and direct production dependencies under review."""
import argparse
from collections import Counter, defaultdict
from difflib import unified_diff
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
BASELINE = HERE / "reviewed.txt"
LINTS = ("clippy::disallowed_methods", "clippy::disallowed_types", "clippy::disallowed_macros")
REGISTRY = "server/src/engine/hooks/inventory.rs"


def fixture():
    # Check actual failures, not just a nonzero exit (including malformed code).
    with tempfile.TemporaryDirectory() as tmp:
        probe = subprocess.run(
            ["clippy-driver", "--edition=2024", "--emit=metadata", "--error-format=json",
             *["-D" + lint for lint in LINTS], HERE / "forbidden.rs", "-o", Path(tmp) / "probe.rmeta"],
            capture_output=True, text=True,
        )
    expected = {"std::fs::read", "std::process::Command", "std::time::SystemTime::now",
                "std::net::TcpStream::connect", "deno_core::extension"}
    found = set()
    for line in probe.stderr.splitlines():
        message = json.loads(line)
        if message["level"] == "error" and (message["code"] or {}).get("code") in LINTS:
            found.add(message["message"].split("`")[1])
    if not probe.returncode or expected - found:
        sys.exit(f"Missing compile-fail diagnostics: {sorted(expected - found)}\n{probe.stderr}")


def check_dependencies():
    data = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    )
    server = next(p for p in json.loads(data)["packages"] if p["name"] == "server")
    # Include target-specific dependencies and their package identities, even
    # for aliased imports. Dev dependencies do not enter the runtime.
    runtime = {d["name"] + (" as " + d["rename"] if d["rename"] else "")
               for d in server["dependencies"] if d["kind"] is None}
    reviewed = {line.strip() for line in (HERE / "runtime-dependencies.txt").read_text().splitlines()
                if line.strip() and not line.startswith("#")}
    if runtime - reviewed:
        sys.exit("Review new server runtime dependencies: " + ", ".join(sorted(runtime - reviewed)))



def analyze(lines):
    sites = defaultdict(list)
    complete = False
    saw_registry = False
    raw_extensions = []
    for line in lines:
        event = json.loads(line)
        if event["reason"] == "build-finished":
            complete = event["success"]
        if event["reason"] != "compiler-message":
            continue
        message = event["message"]
        if message["level"] == "error":
            sys.exit(message["rendered"])
        if event["target"]["kind"] != ["lib"] or event["target"]["name"] != "server":
            continue
        lint = (message["code"] or {}).get("code")
        if lint not in LINTS:
            continue
        span = next(s for s in message["spans"] if s["is_primary"])
        path = span["file_name"]
        item = message["message"].split("`")[1]
        if item == "deno_core::extension":
            # Some extension forms recursively expand inside deno_core. Trace
            # the invocation to its first local site, including imported aliases.
            while span["expansion"] and not span["file_name"].startswith("server/"):
                span = span["expansion"]["span"]
            if span["file_name"] == REGISTRY:
                saw_registry = True
            else:
                raw_extensions.append(message["rendered"])
            continue
        source = " ".join(part["text"].strip() for part in span["text"])
        sites[path].append((item, source, span["line_start"]))
    if raw_extensions:
        sys.exit("Register extensions through the engine inventory.\n" + "".join(raw_extensions))
    if not complete or not sites:
        sys.exit("Incomplete Clippy report or no boundary diagnostics")
    if not saw_registry:
        sys.exit("Clippy did not report the registry’s deno_core::extension! expansion")
    return sites


def snapshot(sites):
    rows = ["# Resolved items by file. Digest covers the source of each diagnostic."]
    for path, calls in sorted(sites.items()):
        records = sorted((name, text) for name, text, _ in calls)
        digest = sha256(json.dumps(records).encode()).hexdigest()[:16]
        rows.append(f"{path} {digest}")
        for item, count in sorted(Counter(name for name, _ in records).items()):
            rows.append(f"  {item} x{count}")
    return "\n".join(rows) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--print-baseline", action="store_true", help="print a candidate for review")
    parser.add_argument("--report", type=Path, help="read a saved Cargo JSON report for local review")
    args = parser.parse_args()
    os.chdir(ROOT)
    os.environ["CLIPPY_CONF_DIR"] = str(HERE)
    fixture()
    check_dependencies()
    if args.report:
        with args.report.open() as report:
            sites = analyze(report)
    else:
        with tempfile.TemporaryFile(mode="w+") as report:
            result = subprocess.run([
                "cargo", "clippy", "--locked", "--no-deps", "-p", "server", "--lib",
                "--message-format=json", "--", *["--force-warn=" + lint for lint in LINTS],
            ], stdout=report)
            report.seek(0)
            sites = analyze(report)
            result.check_returncode()
    actual = snapshot(sites)
    if args.print_baseline:
        sys.stdout.write(actual)
        return
    reviewed = BASELINE.read_text().splitlines(True)
    diff = list(unified_diff(reviewed, actual.splitlines(True), "reviewed", "current"))
    if diff:
        sys.stderr.writelines(diff)
        for line in diff:
            if line.startswith("+server/"):
                name = line[1:].split()[0]
                for item, _, number in sorted(sites[name], key=lambda entry: entry[2]):
                    print(f"{name}:{number}: {item}", file=sys.stderr)
        sys.exit("I/O boundary changed. Use registry dispatch or review the affected backend.")
    print("I/O boundary checks passed")


if __name__ == "__main__":
    main()
