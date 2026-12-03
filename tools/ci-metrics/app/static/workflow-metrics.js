(() => {
  const number = new Intl.NumberFormat("en-US");
  const percent = new Intl.NumberFormat("en-US", { style: "percent", maximumFractionDigits: 1 });
  const shortDate = new Intl.DateTimeFormat("en-US", { month: "short", day: "numeric", timeZone: "UTC" });
  const status = document.getElementById("workflow-status");
  const outcomes = [
    ["success_runs", "Success", "#23795f"],
    ["failure_runs", "Failure", "#b8484b"],
    ["cancelled_runs", "Cancelled", "#65748b"],
    ["skipped_runs", "Skipped", "#8274a7"],
    ["pending_runs", "Pending", "#af6a20"],
    ["other_runs", "Other", "#39779b"],
  ];

  function dateLabel(day) {
    return shortDate.format(new Date(day + "T00:00:00Z"));
  }

  function durationLabel(seconds) {
    if (seconds === null) return "—";
    const whole = Math.round(seconds);
    return Math.floor(whole / 60) + " min " + whole % 60 + " s";
  }

  function outcomeSeries(rows) {
    return outcomes.filter(([field]) => rows.some(row => row[field] > 0)).map(([field, label, color]) => ({
      label, data: rows.map(row => row[field]), backgroundColor: color,
    }));
  }

  function draw(id, type, data, details) {
    const { scales, canvasLegend = false, callbacks, indexAxis = "x" } = details;
    const interaction = details.interaction ?? { mode: "index", axis: indexAxis, intersect: false };
    return new Chart(document.getElementById(id), {
      type,
      data,
      options: {
        indexAxis,
        scales,
        responsive: true,
        maintainAspectRatio: false,
        color: "#3c4c63",
        animation: !matchMedia("(prefers-reduced-motion: reduce)").matches,
        interaction,
        plugins: {
          legend: { display: canvasLegend, position: "bottom", labels: { boxWidth: 12 } },
          tooltip: { callbacks },
        },
      },
    });
  }

  function labelsForRanking() {
    return {
      autoSkip: false,
      callback(value) {
        const label = this.getLabelForValue(value);
        const max = this.chart.width < 400 ? 23 : 29;
        return label.length > max ? label.slice(0, max - 1) + "…" : label;
      },
    };
  }

  function drawComparison(rows) {
    if (!rows.length) {
      document.getElementById("workflow-pareto-data").hidden = true;
      document.getElementById("workflow-pareto-empty").hidden = false;
      return;
    }

    const point = row => ({ x: row.total_runs, y: row.median_duration_seconds / 60, row });
    const frontier = rows.filter(row => row.on_frontier).sort((a, b) => a.total_runs - b.total_runs);
    draw("workflow-comparison", "scatter", {
      datasets: [
        {
          label: "Workflows", data: rows.filter(row => !row.on_frontier).map(point),
          backgroundColor: "#4975ab", pointRadius: 4, pointHoverRadius: 6, order: 1,
        },
        {
          label: "Pareto frontier", data: frontier.map(point),
          backgroundColor: "#a44c1c", borderColor: "#a44c1c", pointStyle: "rectRot",
          pointRadius: 7, pointHoverRadius: 9, showLine: true, borderDash: [6, 4], order: 0,
        },
      ],
    }, {
      canvasLegend: true,
      interaction: { mode: "nearest", axis: "xy", intersect: false },
      scales: {
        x: { beginAtZero: true, title: { display: true, text: "Workflow runs" }, ticks: { precision: 0 } },
        y: { beginAtZero: true, title: { display: true, text: "Median duration (minutes)" } },
      },
      callbacks: {
        title: items => items[0]?.raw.row.workflow ?? "",
        label: item => {
          const row = item.raw.row;
          return [
            number.format(row.total_runs) + " runs",
            "Median " + durationLabel(row.median_duration_seconds),
            number.format(row.timed_runs) + " timed runs",
            ...outcomes.filter(([field]) => row[field] > 0).map(([field, label]) =>
              label + " " + number.format(row[field])
            ),
          ];
        },
      },
    });

    const table = document.getElementById("workflow-frontier-rows");
    for (const row of frontier.slice().reverse()) {
      const entry = table.insertRow();
      const name = document.createElement("th");
      name.scope = "row";
      const link = document.createElement("a");
      link.href = "/ci/workflow_runs?workflow_id__exact=" + row.workflow_id;
      link.textContent = row.workflow;
      name.append(link);
      entry.append(name);
      entry.insertCell().textContent = number.format(row.total_runs);
      entry.insertCell().textContent = number.format(row.timed_runs);
      entry.insertCell().textContent = durationLabel(row.median_duration_seconds);
    }
  }

  async function render() {
    const response = await fetch("/dashboard-assets/workflow-metrics.json");
    if (!response.ok) throw new Error("Workflow metrics request returned " + response.status);
    const { start, end, summary, daily, most_run, slowest, comparison } = await response.json();
    document.getElementById("workflow-range").textContent =
      dateLabel(start) + " – " + dateLabel(end) + ", " + end.slice(0, 4) + " · Pacific time";
    document.getElementById("workflow-total").textContent = number.format(summary.total_runs);
    document.getElementById("workflow-success").textContent =
      summary.success_rate === null ? "—" : percent.format(summary.success_rate);
    document.getElementById("workflow-median").textContent = durationLabel(summary.median_duration_seconds);
    document.getElementById("workflow-p95").textContent = durationLabel(summary.p95_duration_seconds);

    const dayLabels = daily.map(row => dateLabel(row.date_pt));
    const dateAxis = { grid: { display: false }, ticks: { maxRotation: 0, maxTicksLimit: 7 } };
    draw("workflow-daily", "bar", {
      labels: dayLabels, datasets: outcomeSeries(daily),
    }, {
      canvasLegend: true, scales: {
        x: { ...dateAxis, stacked: true },
        y: { stacked: true, beginAtZero: true, title: { display: true, text: "Workflow runs" } },
      },
    });
    draw("workflow-rolling", "line", {
      labels: dayLabels,
      datasets: [{
        label: "7-day success rate",
        data: daily.map(row => row.rolling_7d_success_rate),
        borderColor: "#23795f", backgroundColor: "#23795f", pointRadius: 2,
      }],
    }, {
      scales: { x: dateAxis, y: { min: 0, max: 1, ticks: { callback: value => percent.format(value) } } },
      callbacks: { label: item => "Success rate: " + percent.format(item.parsed.y) },
    });
    drawComparison(comparison);
    draw("workflow-most-run", "bar", {
      labels: most_run.map(row => row.workflow), datasets: outcomeSeries(most_run),
    }, {
      indexAxis: "y", canvasLegend: true,
      scales: {
        x: { stacked: true, beginAtZero: true, title: { display: true, text: "Workflow runs" } },
        y: { stacked: true, grid: { display: false }, ticks: labelsForRanking() },
      },
      callbacks: { footer: items => "Total runs: " + number.format(most_run[items[0].dataIndex].total_runs) },
    });
    draw("workflow-slowest", "bar", {
      labels: slowest.map(row => row.workflow),
      datasets: [{
        label: "Median runtime",
        data: slowest.map(row => row.median_duration_seconds / 60),
        backgroundColor: "#3465ba",
      }],
    }, {
      indexAxis: "y", scales: {
        x: { beginAtZero: true, title: { display: true, text: "Minutes" } },
        y: { grid: { display: false }, ticks: labelsForRanking() },
      },
      callbacks: {
        label: item => "Median: " + durationLabel(slowest[item.dataIndex].median_duration_seconds),
        footer: items => "Timed runs: " + number.format(slowest[items[0].dataIndex].timed_runs),
      },
    });
    status.textContent = "";
  }

  render().catch(() => {
    status.textContent = "Charts are unavailable. Open the workflow tables above to explore the data.";
  });
})();
