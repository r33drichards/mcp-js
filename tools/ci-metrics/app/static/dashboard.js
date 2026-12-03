const workflowSelect = document.querySelector("#ci-workflow");
const jobSelect = document.querySelector("#ci-job");
const dailyLink = document.querySelector("#ci-daily-link");
const status = document.querySelector("#ci-status");
const number = new Intl.NumberFormat("en-US");
const dateFormat = new Intl.DateTimeFormat("en-US", {
  month: "short", day: "numeric", timeZone: "UTC",
});
let jobs = [];
let pendingRequest;
let countChart;
let durationChart;

async function getJSON(url, signal) {
  const response = await fetch(url, { signal });
  if (!response.ok) throw new Error("Data request returned " + response.status);
  return response.json();
}

function dateLabel(day) {
  return dateFormat.format(new Date(day + "T00:00:00Z"));
}

function formatDuration(seconds) {
  if (seconds === null) return "—";
  const rounded = Math.round(seconds);
  return Math.floor(rounded / 60) + " min " + rounded % 60 + " s";
}

function setJobs() {
  jobSelect.replaceChildren(new Option("All jobs", ""));
  const workflowId = workflowSelect.value;
  for (const row of jobs) {
    if (workflowId && String(row.workflow_id) !== workflowId) continue;
    const label = workflowId ? row.job : row.workflow + " · " + row.job;
    jobSelect.add(new Option(label, JSON.stringify([row.workflow_id, row.job])));
  }
}

function showCharts(rows) {
  const labels = rows.map(row => dateLabel(row.date_pt));
  const counts = rows.map(row => row.job_attempts);
  const minutes = key => rows.map(row => row[key] === null ? null : row[key] / 60);
  const medians = minutes("median_duration_seconds");
  const tails = minutes("p95_duration_seconds");
  if (countChart) {
    countChart.data.labels = labels;
    countChart.data.datasets[0].data = counts;
    countChart.update();
    durationChart.data.labels = labels;
    durationChart.data.datasets[0].data = medians;
    durationChart.data.datasets[1].data = tails;
    durationChart.update();
    return;
  }

  const options = (title, legend) => ({
    responsive: true,
    maintainAspectRatio: false,
    color: "#3c4c63",
    animation: matchMedia("(prefers-reduced-motion: reduce)").matches ? false : { duration: 200 },
    interaction: { mode: "index", intersect: false },
    plugins: { legend: { display: legend, position: "bottom" } },
    scales: {
      x: { grid: { display: false }, ticks: { autoSkip: true, maxRotation: 0, maxTicksLimit: 7 } },
      y: { beginAtZero: true, title: { display: true, text: title } },
    },
  });
  countChart = new Chart(document.querySelector("#ci-count-chart"), {
    type: "bar",
    data: { labels, datasets: [{ label: "Job attempts", data: counts, backgroundColor: "#3465ba" }] },
    options: options("Attempts", false),
  });
  durationChart = new Chart(document.querySelector("#ci-duration-chart"), {
    type: "line",
    data: {
      labels,
      datasets: [
        { label: "Median", data: medians, borderColor: "#275bb0", backgroundColor: "#275bb0" },
        { label: "95th percentile", data: tails, borderColor: "#b85722", backgroundColor: "#b85722", borderDash: [5, 3] },
      ],
    },
    options: options("Minutes", true),
  });
}

async function updateTrends() {
  pendingRequest?.abort();
  const controller = new AbortController();
  pendingRequest = controller;
  const params = new URLSearchParams({ _sort: "date_pt" });
  let table = "daily_totals";
  if (jobSelect.value) {
    const [workflowId, job] = JSON.parse(jobSelect.value);
    table = "daily_job_stats";
    params.set("workflow_id__exact", workflowId);
    params.set("job__exact", job);
  } else if (workflowSelect.value) {
    table = "daily_workflow_stats";
    params.set("workflow_id__exact", workflowSelect.value);
  }
  dailyLink.href = "/ci/" + table + "?" + params;
  params.set("_shape", "array");
  params.set("_size", "max");
  status.textContent = "Loading daily trends…";
  try {
    const rows = await getJSON("/ci/" + table + ".json?" + params, controller.signal);
    if (controller.signal.aborted) return;
    showCharts(rows);
    const attempts = rows.reduce((sum, row) => sum + row.job_attempts, 0);
    status.textContent = number.format(attempts) + " job attempts across " + rows.length + " days";
  } catch (error) {
    if (error.name === "AbortError") return;
    status.textContent = "Charts are unavailable. View daily data to explore the underlying rows.";
  }
}

async function initialize() {
  const [snapshot, jobRows] = await Promise.all([
    getJSON("/dashboard-assets/snapshot.json"),
    getJSON("/ci/job_stats.json?_shape=array&_size=max"),
  ]);
  jobs = jobRows.sort((a, b) => a.workflow.localeCompare(b.workflow) || a.job.localeCompare(b.job));
  document.querySelector("#ci-range").textContent =
    dateLabel(snapshot.start) + " – " + dateLabel(snapshot.end) + ", " + snapshot.end.slice(0, 4) + " · Pacific time";
  document.querySelector("#ci-total").textContent = number.format(snapshot.job_attempts);
  document.querySelector("#ci-median").textContent = formatDuration(snapshot.median_duration_seconds);
  document.querySelector("#ci-p95").textContent = formatDuration(snapshot.p95_duration_seconds);

  const workflows = new Map(jobs.map(row => [row.workflow_id, row.workflow]));
  for (const [id, name] of workflows) workflowSelect.add(new Option(name, String(id)));
  setJobs();
  workflowSelect.addEventListener("change", () => {
    setJobs();
    updateTrends();
  });
  jobSelect.addEventListener("change", updateTrends);
  workflowSelect.disabled = false;
  jobSelect.disabled = false;
  await updateTrends();
}

initialize().catch(() => {
  status.textContent = "Dashboard data is unavailable. The job tables and CSV are available above.";
});
