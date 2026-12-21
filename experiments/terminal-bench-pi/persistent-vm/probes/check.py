"""Recompute probe summaries with Python's standard library. No VM required."""

import csv
from collections import defaultdict
from pathlib import Path
from statistics import median


def groups(name, *keys):
    data = defaultdict(list)
    with Path(__file__).with_name(name + ".csv").open(newline="") as handle:
        for row in csv.DictReader(handle):
            data[tuple(row[key] for key in keys)].append(row)
    return data


def paired(before, after):
    assert len(before) == len(after)
    return round(median(100 * (b / a - 1) for a, b in zip(before, after)), 1)


def check_calls():
    hot, live, summary, speed = (
        groups(name, "profile", "workload")
        for name in ("hot", "live", "hot_medians", "speed")
    )
    assert len(hot) == 6 and hot.keys() == live.keys() == summary.keys() == speed.keys()
    for key, rows in hot.items():
        current = live[key]
        (old,) = summary[key]
        (comparison,) = speed[key]
        assert [r["sample"] for r in rows] == list("123")
        assert [r["cold"] for r in rows] == list("100")
        assert [r["sample"] for r in current] == list("1234")
        assert all(r["ram_mib"] == old["ram_mib"] for r in rows)

        def med(*fields):
            return median(sum(float(r[k]) for k in fields) for r in rows)

        assert int(old["n"]) == len(rows)
        assert float(old["cold_server_ms"]) == float(rows[0]["server_ms"])
        for field in ("server_ms", "client_ms", "exec_ms", "snapshot_ms"):
            assert float(old["median_" + field]) == med(field)
        assert float(old["median_restore_ms"]) == med("read_decode_ms", "create_ms")
        other = median(float(r["server_ms"]) - float(r["exec_ms"]) for r in rows)
        assert float(old["median_nonexec_ms"]) == round(other, 3)
        assert float(old["median_encode_mib"]) == round(med("snapshot_bytes") / 2**20, 1)

        before = med("server_ms")
        samples = [float(r["server_ms"]) for r in current[:3]]
        after = median(samples)
        assert samples == [float(comparison[f"sample_ms_{i}"]) for i in range(1, 4)]
        assert float(comparison["historical_median_ms"]) == before
        assert float(comparison["live_median_ms"]) == after
        guest = median(float(r["guest_ms"]) for r in current[:3])
        assert float(comparison["live_guest_median_ms"]) == guest
        assert float(comparison["speedup"]) == round(before / after, 2)
        print(*key, f"{before:.3f} -> {after:.2f} ms ({before / after:.2f}x)")


def check_loops():
    for name, expected in [
        ("cpu", {"scalar": 1.4, "sum": 9.8, "parse": 51.0}),
        ("matched-cpu", {"sum": 14.9, "parse": 31.7}),
    ]:
        data = groups(name, "workload")
        assert len(data) == len(expected)
        for key, ratio in expected.items():
            rows = data[key,]
            assert [r["run"] for r in rows] == list("012345")
            native = median(float(r["native_ms"]) for r in rows[1:])
            guest = median(float(r["guest_ms"]) for r in rows[1:])
            assert round(guest / native, 1) == ratio
            print(name, key, f"{native:.3f} -> {guest:.3f} ms ({ratio}x)")


def check_jit():
    data = groups("jit", "trial", "variant", "round", "pass")
    assert len(data) == 48
    for (trial, _, _, _), rows in data.items():
        commands = ["bash", "processes", "python", "loop", "sha256"]
        if trial != "short":
            commands = commands[:3] + ["json", "loop", "heavy", "sha256"]
        assert [r["command"] for r in rows] == commands

    def totals(trial, variant, field, command=None):
        return [
            sum(float(r[field]) for r in data[trial, variant, boot, warm]
                if command is None or r["command"] == command)
            for boot in "12" for warm in "12"
        ]

    for trial, variant, expected in [
        ("short", "raised", [-15.4, -10.1, -3.9]),
        ("short", "off", [-46.4, -42.2, -11.6]),
        ("short", "off_low", [-34.4, -30.9, 4.4]),
        ("full", "raised", [-22.2, -11.8, -9.0]),
        ("jit", "off", [-17.8, -17.4, 18.2]),
    ]:
        changes = []
        for field in ("wall_ms", "cpu_ms", "main_ms"):
            before = totals(trial, "default", field)
            after = totals(trial, variant, field)
            changes.append(paired(before, after))
            if field == "wall_ms":
                elapsed = f"{median(before):.0f} -> {median(after):.0f} ms"
        assert changes == expected
        print(trial, variant, elapsed, "paired wall / CPU / main CPU (%)", *changes)

    for command, expected in [("heavy", 15.6), ("sha256", 88.1)]:
        before, after = [totals("jit", v, "wall_ms", command) for v in ("default", "off")]
        assert paired(before, after) == expected
        print("jit off", command, f"{expected:+.1f}% wall")


def check_tty():
    data = groups("tty", "workload", "bytes")
    assert len(data) == 4
    for work, size, expected in [
        ("echo", 4096, -0.2),
        ("echo", 307200, -15.4),
        ("echo", 2100289, -12.9),
        ("upload", 2100289, -24.2),
    ]:
        rows = data[work, str(size)]
        assert [int(r["pair"]) for r in rows] == list(range(1, 25))
        assert [r["first"] for r in rows] == ["after", "before"] * 12
        before = [float(r["before_ms"]) for r in rows]
        after = [float(r["after_ms"]) for r in rows]
        assert paired(before, after) == expected
        print(work, size, f"{median(before):.2f} -> {median(after):.2f} ms ({expected:+.1f}%)")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable checks")
    check_calls()
    check_loops()
    check_jit()
    check_tty()
