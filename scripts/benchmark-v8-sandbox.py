#!/usr/bin/env python3
"""Compare the ordinary and prepared V8 builds on Linux, emitting JSON.

Run python3 scripts/prepare-v8-sandbox.py first. A fresh process measures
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
PREPARED = ROOT / ".v8-sandbox"


def measure(workload, sandbox, args):
    env = os.environ.copy()
    command = ["cargo", "run", "--locked", "-p", "server", "--example", "v8_sandbox_bench"]
    if not args.dev:
        command.append("--release")
    if sandbox:
        command.extend(["--features", "v8-sandbox"])
        env["V8_FROM_SOURCE"] = "1"
        env.pop("RUSTY_V8_ARCHIVE", None)
        env.pop("RUSTY_V8_SRC_BINDING_PATH", None)
    else:
        env.pop("V8_FROM_SOURCE", None)
    command.extend(["--", workload, str(args.bytes), str(args.iterations)])
    output = subprocess.check_output(command, cwd=PREPARED if sandbox else ROOT, env=env)
    data = json.loads(output)
    if data["sandbox"] != sandbox:
        raise RuntimeError("benchmark ran the wrong build")
    data["median_ns"] = statistics.median(data["latency_ns"])
    data["rss_growth_kib"] = data["rss_kib"][-1] - data["rss_kib"][0]
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bytes", type=int, default=1024 * 1024)
    parser.add_argument("--iterations", type=int, default=20)
    parser.add_argument("--dev", action="store_true", help="use Cargo's dev profile")
    parser.add_argument("--default-only", action="store_true", help="record a baseline")
    args = parser.parse_args()
    if args.iterations < 1 or not 2 <= args.bytes <= 32 * 1024 * 1024:
        parser.error("expected positive iterations and 2 to 33554432 bytes")
    if not args.default_only and not (PREPARED / "Cargo.toml").is_file():
        parser.error("run python3 scripts/prepare-v8-sandbox.py first")
    report = {
        "bytes": args.bytes,
        "iterations": args.iterations,
        "profile": "dev" if args.dev else "release",
    }
    for workload in ("transfer", "snapshot"):
        baseline = measure(workload, False, args)
        report[workload] = {"default": baseline}
        if args.default_only:
            continue
        sandbox = measure(workload, True, args)
        if baseline["v8_version"] != sandbox["v8_version"]:
            raise RuntimeError("baseline and sandbox V8 versions differ")
        report[workload]["sandbox"] = sandbox
        report[workload]["sandbox_minus_default"] = {
            field: sandbox[field] - baseline[field]
            for field in ("median_ns", "peak_rss_kib", "rss_growth_kib")
        }
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
