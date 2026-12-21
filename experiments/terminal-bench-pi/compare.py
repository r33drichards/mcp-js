"""Check comparison.csv against the original ledgers and print paired metrics."""

import re
from statistics import median

from check import check_result, check_time, read, require


def validate():
    ledger = read("results.csv", 89)
    pilot = read("pilot.csv", 17)
    rows = read("comparison.csv", 89)
    require(rows.keys() == ledger.keys(), "task IDs")
    pairs = []
    for task, r in rows.items():
        m = ledger[task]
        for field, col in [
            ("phase", "phase"),
            ("budget_s", "budget_s"),
            ("mcp_result", "result"),
            ("mcp_s", "agent_s"),
            ("mcp_calls", "calls"),
            ("mcp_timeout", "timed_out"),
            ("mcp_tests_passed", "tests_passed"),
            ("mcp_resumed", "resumed"),
            ("tests_total", "tests_total"),
        ]:
            require(r[field] == m[col], f"{task} {field}")
        if not r["phase"]:
            require(r["stock_result"] == m["result"], task)
            require(
                not any(
                    r[k]
                    for k in r
                    if (k.startswith("stock_") and k != "stock_result")
                    or k in ("mcp_timed_calls", "mcp_server_s")
                ),
                task,
            )
            continue
        check_result(r, "stock_result", "stock_tests_passed")
        check_result(r, "mcp_result", "mcp_tests_passed")
        require(r["category"] and r["phase"] in ("pilot", "expansion"), task)
        for side in ("mcp", "stock"):
            require(r[side + "_resumed"] in ("0", "1"), task)
            if r[side + "_timeout"] == "1":
                require(float(r[side + "_s"]) >= int(r["budget_s"]) - 1, task)

        require(r["difficulty"] in ("easy", "medium", "hard"), task)
        require(check_time(r["stock_s"], r["budget_s"], r["stock_timeout"]), task)
        require(int(r["stock_calls"]) > 0 and int(r["stock_error_turns"]) >= 0, task)
        require(
            r["stock_grader_repeat"] in ("0", "1")
            and r["stock_provider_stop"] in ("0", "1"),
            task,
        )
        require(
            re.fullmatch(
                r"alexgshaw/[a-z0-9.-]+@sha256:[0-9a-f]{64}", r["stock_image"]
            ),
            task,
        )
        require((task in pilot) == (m["phase"] == "pilot"), task)
        if task in pilot:
            p = pilot[task]
            for field in (
                "stock_tests_passed",
                "stock_s",
                "stock_calls",
                "stock_error_turns",
                "stock_replacement",
            ):
                require(r[field] == p[field], f"{task} {field}")
            require(
                r["stock_result"] == p["stock_x86"]
                and r["stock_image"] == p["base_image"],
                task,
            )
            require(r["stock_timeout"] == p["stock_timed_out"], task)
            require(r["stock_grader_repeat"] == r["stock_resumed"] == "0", task)
        else:
            require(not r["stock_replacement"], task)
        for side, key in (("stock", "stock_tool_s"), ("mcp", "mcp_server_s")):
            if side == "stock" and task in pilot:
                require(not r[key] and not r["stock_timed_calls"], task)
                continue
            require(0 <= int(r[side + "_timed_calls"]) <= int(r[side + "_calls"]), task)
            require(0 <= float(r[key]) <= float(r[side + "_s"]) + 0.02, task)
        pairs.append(r)
    require(len(pairs) == 75, "paired task count")
    return pairs


def outcomes(group):
    return [
        sum(
            (r["mcp_result"] == "pass", r["stock_result"] == "pass") == pair
            for r in group
        )
        for pair in [(True, True), (True, False), (False, True), (False, False)]
    ]


def report(label, group):
    if not group:
        return
    both, mcp, stock, neither = outcomes(group)
    print(
        label,
        len(group),
        "tasks",
        both + mcp,
        "MCP",
        both + stock,
        "stock",
        " | both, MCP only, stock only, neither",
        both,
        mcp,
        stock,
        neither,
    )
    for key in ("mcp", "stock"):

        def values(field, side=key):
            return [float(r[side + "_" + field]) for r in group]

        times = values("s")
        print(
            " ",
            key,
            "median seconds",
            round(median(times), 2),
            "median calls",
            median(values("calls")),
            "total calls",
            int(sum(values("calls"))),
            "timeouts",
            int(sum(values("timeout"))),
        )
    differences = [float(r["mcp_s"]) - float(r["stock_s"]) for r in group]
    print(
        "  Stock faster",
        sum(x > 0 for x in differences),
        "median paired seconds saved",
        round(median(differences), 2),
        "median MCP to stock time ratio",
        round(median(float(r["mcp_s"]) / float(r["stock_s"]) for r in group), 2),
    )


def main():
    pairs = validate()
    report("All", pairs)
    _, mcp, stock, _ = outcomes(pairs)
    print(
        "Stock advantage in percentage points",
        round(100 * (stock - mcp) / len(pairs), 1),
    )
    print("Provider stops", sum(int(r["stock_provider_stop"]) for r in pairs))
    print("Model error turns", sum(int(r["stock_error_turns"]) for r in pairs))
    for key in ("phase", "difficulty", "category"):
        for value in sorted({r[key] for r in pairs}):
            report(value, [r for r in pairs if r[key] == value])
    report(
        "Both passed",
        [r for r in pairs if r["mcp_result"] == r["stock_result"] == "pass"],
    )
    report(
        "Neither hit deadline",
        [r for r in pairs if r["mcp_timeout"] == r["stock_timeout"] == "0"],
    )
    report("MCP hit deadline", [r for r in pairs if r["mcp_timeout"] == "1"])
    report(
        "No stock grader replacements or repeats",
        [
            r
            for r in pairs
            if not r["stock_replacement"] and r["stock_grader_repeat"] == "0"
        ],
    )
    report("No stock resumes", [r for r in pairs if r["stock_resumed"] == "0"])
    report(
        "Neither resumed",
        [r for r in pairs if r["mcp_resumed"] == r["stock_resumed"] == "0"],
    )
    report(
        "Neither hit deadline, both passed",
        [
            r
            for r in pairs
            if r["mcp_timeout"] == r["stock_timeout"] == "0"
            and r["mcp_result"] == r["stock_result"] == "pass"
        ],
    )
    different_inputs = {"qemu-alpine-ssh", "qemu-startup", "reshard-c4-data"}
    report(
        "Without C4 and QEMU", [r for r in pairs if r["task"] not in different_inputs]
    )
    filtered = [
        r
        for r in pairs
        if r["task"] not in different_inputs
        and not r["stock_replacement"]
        and r["stock_grader_repeat"] == "0"
        and r["mcp_resumed"] == r["stock_resumed"] == "0"
    ]
    report("Exclude C4, QEMU, replacements, repeats and resumes", filtered)
    report(
        "Also exclude the host memory incident",
        [r for r in filtered if r["task"] != "count-dataset-tokens"],
    )
    report("No stock error turns", [r for r in pairs if r["stock_error_turns"] == "0"])
    for side in ("mcp", "stock"):
        print(
            side,
            "only",
            sorted(
                r["task"]
                for r in pairs
                if r[side + "_result"] == "pass"
                and r["mcp_result"] != r["stock_result"]
            ),
        )
    ledger = read("results.csv", 89)
    for mode in ("vm", "cpu", "mixed"):
        report(
            "Grader " + mode, [r for r in pairs if ledger[r["task"]]["grader"] == mode]
        )
    timed = [
        r
        for r in pairs
        if r["phase"] == "expansion"
        and r["mcp_resumed"] == r["stock_resumed"] == "0"
        and all(r[k + "_calls"] == r[k + "_timed_calls"] for k in ("stock", "mcp"))
    ]
    print("Pairs with all tool intervals and no resumes", len(timed))
    for side, field in [("stock", "stock_tool_s"), ("mcp", "mcp_server_s")]:
        shares = [float(r[field]) / float(r[side + "_s"]) for r in timed]
        print(
            side,
            "median tool seconds",
            round(median(float(r[field]) for r in timed), 2),
            "median share",
            round(median(shares) * 100, 1),
            "%",
        )


if __name__ == "__main__":
    main()
