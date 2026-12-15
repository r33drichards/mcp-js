#!/usr/bin/env python3
"""Compare the legacy and sandbox V8 builds on Linux, emitting JSON.

Run scripts/build-embedded.sh first. A fresh process measures
each workload and build. Peak RSS includes startup and three warm-ups.
The first RSS sample is taken after warm-up, then one after every cycle.
Transfer latency covers Deno's owned Uint8Array conversion. Its delta
includes allocator and runtime differences as well as the extra copy.
Snapshot latency includes validating, restoring, changing and resaving
the previous heap in memory.
"""

import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess

ROOT = Path(__file__).resolve().parents[1]
PREPARED = ROOT / (".v8-bundle" if os.getenv("MCP_JS_V8_BUNDLE") else ".v8-sandbox")


def measure(workload, sandbox, args):
    env = os.environ.copy()
    mode = "sandbox" if sandbox else "legacy"
    if args.binaries:
        command = [args.binaries.resolve() / f"{mode}-bench"]
        cwd = ROOT
    else:
        cwd = PREPARED if sandbox else ROOT
        command = ["cargo", "run", "--locked", "-p", "server", "--example", "v8_sandbox_bench",
                   "--features", "v8-sandbox" if sandbox else "legacy-v8"]
        if not args.dev:
            command.append("--release")
        if sandbox:
            env.setdefault("CARGO_TARGET_DIR", str(ROOT / "target/embedded"))
            env.pop("RUSTY_V8_ARCHIVE", None)
            env.pop("RUSTY_V8_SRC_BINDING_PATH", None)
        else:
            env["CARGO_TARGET_DIR"] = str(ROOT / "target/legacy-v8")
            env.pop("V8_FROM_SOURCE", None)
        command.append("--")
    command.extend([workload, str(args.bytes), str(args.iterations)])
    output = subprocess.check_output(command, cwd=cwd, env=env)
    data = json.loads(output)
    if data["sandbox"] != sandbox or data["debug_assertions"] != args.dev:
        raise RuntimeError("benchmark ran the wrong build")
    data["median_ns"] = statistics.median(data["latency_ns"])
    data["rss_growth_kib"] = data["rss_kib"][-1] - data["rss_kib"][0]
    return data


def write_summary(report, output):
    sample = report["transfer"]["sandbox"]
    print(f'### Embedded V8 {sample["v8_version"]} on Linux x86-64 ({sample["libc"]})\n', file=output)
    print(f'{report["profile"]} build, {report["iterations"]} iterations, {report["bytes"]:,} bytes per cycle.\n', file=output)
    print("| Workload | Metric | Legacy | Sandbox | Change |", file=output)
    print("| --- | --- | ---: | ---: | ---: |", file=output)
    for workload in ("transfer", "snapshot"):
        data = report[workload]
        for field, title, divisor in (
            ("median_ns", "Median (µs)", 1000),
            ("peak_rss_kib", "Peak RSS (MiB)", 1024),
            ("rss_growth_kib", "RSS growth (MiB)", 1024),
        ):
            before, after, diff = (
                data[k][field] / divisor for k in ("legacy", "sandbox", "sandbox_minus_legacy")
            )
            print(f"| {workload} | {title} | {before:.2f} | {after:.2f} | {diff:+.2f} |", file=output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bytes", type=int, default=1024 * 1024)
    parser.add_argument("--iterations", type=int, default=160)
    parser.add_argument("--dev", action="store_true", help="use Cargo's dev profile")
    parser.add_argument("--binaries", type=Path, help="directory with native legacy-bench and sandbox-bench")
    parser.add_argument("--summary", type=Path, help="append a Markdown comparison table")
    args = parser.parse_args()
    if args.iterations < 1 or not 2 <= args.bytes <= 32 * 1024 * 1024:
        parser.error("expected positive iterations and 2 to 33554432 bytes")
    if not args.binaries and not (PREPARED / "Cargo.toml").is_file():
        parser.error("run scripts/build-embedded.sh first")
    report = {
        "bytes": args.bytes,
        "iterations": args.iterations,
        "profile": "dev" if args.dev else "release",
    }
    for workload in ("transfer", "snapshot"):
        baseline = measure(workload, False, args)
        report[workload] = {"legacy": baseline}
        sandbox = measure(workload, True, args)
        if any(baseline[k] != sandbox[k] for k in ("v8_version", "libc")):
            raise RuntimeError("legacy and sandbox V8 versions or targets differ")
        report[workload]["sandbox"] = sandbox
        report[workload]["sandbox_minus_legacy"] = {
            field: sandbox[field] - baseline[field]
            for field in ("median_ns", "peak_rss_kib", "rss_growth_kib")
        }
    if args.summary:
        with args.summary.open("a", encoding="utf-8") as output:
            write_summary(report, output)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
