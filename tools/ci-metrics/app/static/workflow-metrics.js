(() => {
  const number = new Intl.NumberFormat("en-US");
  const percent = new Intl.NumberFormat("en-US", { style: "percent", maximumFractionDigits: 1 });
  const shortDate = new Intl.DateTimeFormat("en-US", { month: "short", day: "numeric", timeZone: "UTC" });
  const rangeDate = new Intl.DateTimeFormat("en-US", { year: "numeric", month: "short", day: "numeric", timeZone: "UTC" });
  const status = document.getElementById("workflow-status");
  const dateForm = document.getElementById("workflow-dates");
  const dateFields = dateForm.querySelector("fieldset");
  const startDate = document.getElementById("workflow-start");
  const endDate = document.getElementById("workflow-end");
  const outcomes = [
    ["success_runs", "Success", "#23795f"],
    ["failure_runs", "Failure", "#b8484b"],
    ["cancelled_runs", "Cancelled", "#65748b"],
    ["skipped_runs", "Skipped", "#8274a7"],
    ["pending_runs", "Pending", "#af6a20"],
    ["other_runs", "Other", "#39779b"],
  ];

  function calendarDate(day) {
    return new Date(day + "T00:00:00Z");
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
    Chart.getChart(id)?.destroy();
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

  function tableUrl(table, filters) {
    return "/ci/" + table + "?" + new URLSearchParams(filters);
  }

  function drawComparison(rows, dateFilters) {
    const table = document.getElementById("workflow-frontier-rows");
    table.replaceChildren();
    document.getElementById("workflow-pareto-data").hidden = !rows.length;
    document.getElementById("workflow-pareto-empty").hidden = Boolean(rows.length);
    if (!rows.length) {
      Chart.getChart("workflow-comparison")?.destroy();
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

    for (const row of frontier.slice().reverse()) {
      const entry = table.insertRow();
      const name = document.createElement("th");
      name.scope = "row";
      const link = document.createElement("a");
      link.href = tableUrl("workflow_runs", { ...dateFilters, workflow_id__exact: row.workflow_id });
      link.textContent = row.workflow;
      name.append(link);
      entry.append(name);
      entry.insertCell().textContent = number.format(row.total_runs);
      entry.insertCell().textContent = number.format(row.timed_runs);
      entry.insertCell().textContent = durationLabel(row.median_duration_seconds);
    }
  }

  function render({ start, end, summary, daily, most_run, slowest, comparison }) {
    const dateFilters = { date_pt__gte: start, date_pt__lte: end };
    document.getElementById("workflow-runs-link").href = tableUrl("workflow_runs", dateFilters);
    document.getElementById("workflow-daily-link").href = tableUrl("workflow_daily_stats", dateFilters);
    document.getElementById("workflow-range").textContent =
      rangeDate.formatRange(calendarDate(start), calendarDate(end)) + " · Pacific time";
    document.getElementById("workflow-total").textContent = number.format(summary.total_runs);
    document.getElementById("workflow-success").textContent =
      summary.success_rate === null ? "—" : percent.format(summary.success_rate);
    document.getElementById("workflow-median").textContent = durationLabel(summary.median_duration_seconds);
    document.getElementById("workflow-p95").textContent = durationLabel(summary.p95_duration_seconds);

    drawComparison(comparison, dateFilters);
    const dayLabels = daily.map(row => shortDate.format(calendarDate(row.date_pt)));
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
    status.textContent = summary.total_runs ? "" : "No workflow runs in this date range.";
  }

  async function getMetrics(url) {
    const response = await fetch(url);
    if (!response.ok) throw new Error("Workflow metrics request returned " + response.status);
    return response.json();
  }

  function validateDates() {
    const reversed = startDate.value && endDate.value && startDate.value > endDate.value;
    endDate.setCustomValidity(reversed ? "End date must be on or after the start date." : "");
  }

  function setDates({ start, end }) {
    startDate.value = start;
    endDate.value = end;
    validateDates();
  }

  async function initialize() {
    const snapshot = await getMetrics("/dashboard-assets/workflow-metrics.json");
    for (const field of [startDate, endDate]) {
      field.min = snapshot.start;
      field.max = snapshot.end;
    }
    setDates(snapshot);
    render(snapshot);
    dateFields.disabled = false;

    async function applyDates() {
      const start = startDate.value;
      const end = endDate.value;
      const fullRange = start === snapshot.start && end === snapshot.end;
      dateFields.disabled = true;
      status.textContent = "Updating workflow charts…";
      try {
        const data = fullRange ? snapshot : await getMetrics("/workflow-metrics-data.json?" + new URLSearchParams({ start, end }));
        render(data);
        const url = new URL(location.href);
        for (const [name, value] of Object.entries({ start, end })) {
          if (fullRange) url.searchParams.delete(name);
          else url.searchParams.set(name, value);
        }
        history.replaceState(null, "", url);
      } catch {
        status.textContent = "Couldn’t load the selected dates. Try again.";
      } finally {
        dateFields.disabled = false;
      }
    }

    dateForm.addEventListener("input", validateDates);
    dateForm.addEventListener("submit", event => {
      event.preventDefault();
      applyDates();
    });
    document.getElementById("workflow-reset").addEventListener("click", () => {
      setDates(snapshot);
      applyDates();
    });

    const query = new URLSearchParams(location.search);
    if (query.has("start") || query.has("end")) {
      setDates({ start: query.get("start") ?? snapshot.start, end: query.get("end") ?? snapshot.end });
      if (dateForm.checkValidity()) {
        await applyDates();
      } else {
        setDates(snapshot);
        status.textContent = "Choose dates within the current snapshot. Showing the full date range.";
      }
    }
  }

  initialize().catch(() => {
    status.textContent = "Charts are unavailable. Open the workflow tables above to explore the data.";
  });
})();
