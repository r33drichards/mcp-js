"""Record CI resource gauges and export only bounded, aggregate telemetry."""

import base64
import json
import os
from pathlib import Path
import resource
import struct
import subprocess
import sys
import time
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

PREFIX = "mcp_js_fuzz_ci_"
TARGETS = frozenset("""
all fuzz_snapshot_deserialization fuzz_execute_stateless fuzz_execute_stateful
fuzz_wasm_compile fuzz_fs_operations fuzz_fetch_operations fuzz_parameter_validation
fuzz_module_resolution fuzz_fs_chunker fuzz_fs_tree_codec fuzz_fs_mount fuzz_fs_merge
fuzz_fs_content_merge fuzz_js_cluster fuzz_js_scenario fuzz_js_unmodeled peer_network
""".split())
PHASES = {"build", "fuzz"}


def cgroup():
    """Use an isolated, nonlimiting child cgroup if this runner delegates one."""
    group = None
    try:
        line = next(x for x in Path("/proc/self/cgroup").read_text().splitlines()
                    if x.startswith("0::/"))
        root = Path("/sys/fs/cgroup")
        parent = root / line[4:]
        if not parent.resolve().is_relative_to(root) or not (parent / "cgroup.procs").exists():
            return None
        group = parent / ("fuzz-ci-" + str(os.getpid()))
        group.mkdir()
        if (group / "memory.peak").exists() and (group / "memory.max").read_text().strip() == "max":
            return group
    except (OSError, StopIteration, ValueError):
        pass
    if group:
        try:
            group.rmdir()
        except OSError:
            pass
    return None


def measure(phase, target, command):
    start = time.monotonic()
    # Instrumentation failure must not prevent the original command from running.
    group = cgroup()
    entered = False
    if group:
        try:
            (group / "cgroup.procs").write_text(str(os.getpid()))
            entered = True
        except OSError:
            pass

    try:
        status = subprocess.call(command)
    finally:
        values = {"duration_seconds": time.monotonic() - start}
        try:
            if entered:
                values["peak_memory_bytes"] = int((group / "memory.peak").read_text())
                events = dict(line.split() for line in (group / "memory.events").read_text().splitlines())
                values["oom_kills"] = int(events["oom_kill"])
        except (OSError, ValueError, KeyError):
            pass
        finally:
            if entered:
                try:
                    (group.parent / "cgroup.procs").write_text(str(os.getpid()))
                except OSError:
                    pass
            if group:
                try:
                    group.rmdir()
                except OSError:
                    pass

        if "peak_memory_bytes" not in values:
            rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
            if rss > 0:
                values["peak_process_rss_bytes"] = rss * 1024

    values["success"] = int(status == 0)
    try:
        directory = Path(os.environ["RUNNER_TEMP"]) / "fuzz-ci-metrics"
        directory.mkdir(exist_ok=True)
        (directory / f"{phase}-{target}.json").write_text(json.dumps({
            "phase": phase, "target": target, "values": values,
            "collected_unix_ns": time.time_ns(),
        }))
    except (OSError, KeyError, ValueError):
        print("::warning::Could not save fuzz CI measurements", file=sys.stderr)
    return status if status >= 0 else 128 - status


# Minimal encoding for OTLP ExportMetricsServiceRequest, ResourceMetrics,
# ScopeMetrics, Metric.gauge and NumberDataPoint (no runtime dependency).
def varint(n):
    b = bytearray()
    while n >= 128:
        b.append((n & 127) | 128)
        n >>= 7
    b.append(n)
    return bytes(b)


def field(tag, data):
    return varint(tag << 3 | 2) + varint(len(data)) + data


def keyvalue(key, value):
    return field(1, key.encode()) + field(2, field(1, value.encode()))


def encode(samples):
    points = {}
    for name, labels, timestamp, value in samples:
        point = (varint(3 << 3 | 1) + struct.pack("<Q", timestamp)
                 + varint(4 << 3 | 1) + struct.pack("<d", value)
                 + b"".join(field(7, keyvalue(k, v)) for k, v in labels.items()))
        points.setdefault(name, []).append(field(1, point))
    metrics = [field(2, field(1, name.encode()) + field(5, b"".join(group)))
               for name, group in points.items()]
    return field(1, field(2, b"".join(metrics)))


def collect(directory, runner, strategy, run_attempt):
    limits = {
        "duration_seconds": 86400,
        "success": 1,
        "peak_memory_bytes": 1 << 50,
        "peak_process_rss_bytes": 1 << 50,
        "oom_kills": 1_000_000,
    }
    samples = []
    if runner not in {"github-hosted", "railway"} or strategy not in {"shared", "per-target"}:
        raise ValueError("unexpected job labels")
    now = time.time_ns()
    seen = set()
    for path in sorted(directory.glob("fuzz-ci-metrics-" + str(int(run_attempt)) + "-*/*.json"))[:100]:
        if path.is_symlink() or path.stat().st_size > 4096:
            continue
        item = json.loads(path.read_text())
        phase, target, ts = item["phase"], item["target"], item["collected_unix_ns"]
        if (phase not in PHASES or target not in TARGETS or type(ts) is not int
                or not now - 86_400_000_000_000 <= ts <= now + 60_000_000_000
                or (phase, target) in seen):
            continue
        seen.add((phase, target))
        labels = {"phase": phase, "target": target, "runner_class": runner, "strategy": strategy}
        for metric, value in item["values"].items():
            if metric in limits and type(value) in (int, float) and 0 <= value <= limits[metric]:
                samples.append((PREFIX + metric, labels, ts, value))
    return samples


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def export(directory, runner, strategy, run_attempt):
    endpoint = os.environ.get("GRAFANA_OTLP_ENDPOINT", "").rstrip("/")
    auth = os.environ.get("GRAFANA_OTLP_AUTHORIZATION", "")
    if not (endpoint and auth):
        print("Grafana export skipped: configure the OTLP endpoint and authorization.")
        return
    uri = urlsplit(endpoint)
    if (uri.scheme != "https" or not uri.hostname or not uri.hostname.startswith("otlp-gateway-")
            or not uri.hostname.endswith(".grafana.net") or uri.netloc != uri.hostname
            or uri.path != "/otlp" or uri.query or uri.fragment or not auth.startswith("Basic ")):
        raise ValueError("expected a Grafana Cloud HTTPS OTLP base URL and Basic authorization")
    base64.b64decode(auth[6:], validate=True)
    samples = collect(Path(directory), runner, strategy, run_attempt)
    if not samples:
        print("No measurements for this workflow attempt.")
        return
    request = Request(endpoint + "/v1/metrics", data=encode(samples), method="POST",
                      headers={"Content-Type": "application/x-protobuf", "Authorization": auth})
    with build_opener(NoRedirect()).open(request, timeout=15) as response:
        if response.read(4097):
            raise RuntimeError("Grafana returned a nonempty OTLP status; verify ingest")
    print(f"Submitted {len(samples)} aggregate fuzz CI measurements.")


if __name__ == "__main__":
    if sys.argv[1] == "measure":
        raise SystemExit(measure(sys.argv[2], sys.argv[3], sys.argv[5:]))
    try:
        export(*sys.argv[2:])
    except Exception:
        # Never echo credentials, raw artifacts, or response bodies.
        print("::warning::Grafana telemetry export failed; check the endpoint and ingest credentials.")
