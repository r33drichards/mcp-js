import http from "k6/http";
import { check, sleep } from "k6";
import { Counter, Rate, Trend } from "k6/metrics";

// ── Custom metrics ──────────────────────────────────────────────────────
const jsExecDuration = new Trend("js_exec_duration", true);
const jsExecSuccess = new Rate("js_exec_success");
const jsExecCount = new Counter("js_exec_count");

// ── Configuration from environment ──────────────────────────────────────
// TARGET_URLS: comma-separated list of base URLs (for cluster round-robin)
const TARGET_URLS = (__ENV.TARGET_URLS || __ENV.TARGET_URL || "http://localhost:3001")
  .split(",")
  .map((u) => u.trim());
const TARGET_RATE = parseInt(__ENV.TARGET_RATE || "1000");
const DURATION = __ENV.DURATION || "60s";
const TOPOLOGY = __ENV.TOPOLOGY || "unknown";
// CI shares a runner with the server(s). Keep the offered rate independent
// of the client budget and report any arrivals k6 cannot schedule.
const MAX_VUS = Math.min(TARGET_RATE, Number(__ENV.LOADTEST_MAX_VUS || 5000));

// ── Scenario configuration ──────────────────────────────────────────────
// constant-arrival-rate attempts exactly TARGET_RATE iterations/sec
// regardless of response time.
export const options = {
  scenarios: {
    mcp_load: {
      executor: "constant-arrival-rate",
      rate: TARGET_RATE,
      timeUnit: "1s",
      duration: DURATION,
      preAllocatedVUs: Math.min(Math.ceil(TARGET_RATE * 0.1), 500, MAX_VUS),
      maxVUs: MAX_VUS,
    },
  },
  summaryTrendStats: ["avg", "min", "med", "max", "p(90)", "p(95)", "p(99)"],
  thresholds: {
    js_exec_success: ["rate>0.90"],
    js_exec_duration: ["p(95)<10000", "p(99)<30000"],
  },
  tags: {
    topology: TOPOLOGY,
    target_rate: String(TARGET_RATE),
  },
};

// Lightweight JS snippets — rotate to avoid caching effects.
const JS_SNIPPETS = [
  "1 + 1",
  "Math.sqrt(144)",
  "JSON.stringify({a: 1, b: 2})",
  "Array.from({length: 10}, (_, i) => i * i).reduce((a, b) => a + b, 0)",
  "'hello'.repeat(3)",
  "Date.now()",
  "Object.keys({x: 1, y: 2, z: 3}).length",
  "[1,2,3,4,5].filter(n => n % 2 === 0).map(n => n * 10)",
];

const HEADERS = { "Content-Type": "application/json" };

function pickUrl() {
  // Distribute the first iteration of new VUs across nodes, too.
  return TARGET_URLS[(__VU - 1 + __ITER) % TARGET_URLS.length];
}

// ── Main test function ──────────────────────────────────────────────────
// Each iteration: POST /api/exec (returns 202 + execution_id), then poll
// GET /api/executions/{id} until completion.
export default function () {
  const baseUrl = pickUrl();
  const snippet = JS_SNIPPETS[Math.floor(Math.random() * JS_SNIPPETS.length)];

  const payload = JSON.stringify({ code: snippet });

  const submitRes = http.post(`${baseUrl}/api/exec`, payload, {
    headers: HEADERS,
    timeout: "10s",
  });

  if (submitRes.status !== 202) {
    jsExecCount.add(1);
    jsExecDuration.add(submitRes.timings.duration);
    jsExecSuccess.add(false);
    return;
  }

  let execId;
  try {
    execId = JSON.parse(submitRes.body).execution_id;
    if (!execId) throw new Error("Missing execution_id");
  } catch (_) {
    jsExecCount.add(1);
    jsExecDuration.add(submitRes.timings.duration);
    jsExecSuccess.add(false);
    return;
  }

  // Poll for completion (up to 10 seconds)
  const startTime = Date.now();
  let ok = false;
  while (Date.now() - startTime < 10000) {
    const statusRes = http.get(`${baseUrl}/api/executions/${execId}`, {
      headers: HEADERS,
      tags: { name: "GET /api/executions/:id" },
      timeout: Math.max(1, Math.min(5000, 10000 - (Date.now() - startTime))),
    });

    if (statusRes.status === 200) {
      try {
        const body = JSON.parse(statusRes.body);
        const status = body.status.toLowerCase();
        if (status === "completed") {
          ok = body.result !== undefined && !String(body.result).startsWith("Error:");
          break;
        } else if (status === "failed" || status === "timedout" || status === "cancelled") {
          break;
        }
      } catch (_) {
        break;
      }
    }
    sleep(0.05); // 50ms between polls
  }

  const totalDuration = Date.now() - startTime + submitRes.timings.duration;
  jsExecDuration.add(totalDuration);
  jsExecCount.add(1);

  const passed = check(null, {
    "execution completed": () => ok,
  });

  jsExecSuccess.add(passed);
}

// ── Summary ─────────────────────────────────────────────────────────────

export function handleSummary(data) {
  const summary = {
    topology: TOPOLOGY,
    target_rate: TARGET_RATE,
    max_vus: MAX_VUS,
    duration: DURATION,
    target_urls: TARGET_URLS,
    metrics: {
      js_exec_count:
        data.metrics.js_exec_count
          ? data.metrics.js_exec_count.values.count
          : 0,
      js_exec_success_rate:
        data.metrics.js_exec_success
          ? data.metrics.js_exec_success.values.rate
          : 0,
      js_exec_duration_avg:
        data.metrics.js_exec_duration
          ? data.metrics.js_exec_duration.values.avg
          : 0,
      js_exec_duration_p95:
        data.metrics.js_exec_duration
          ? data.metrics.js_exec_duration.values["p(95)"]
          : 0,
      js_exec_duration_p99:
        data.metrics.js_exec_duration
          ? data.metrics.js_exec_duration.values["p(99)"]
          : 0,
      http_req_duration_avg:
        data.metrics.http_req_duration
          ? data.metrics.http_req_duration.values.avg
          : 0,
      http_req_duration_p95:
        data.metrics.http_req_duration
          ? data.metrics.http_req_duration.values["p(95)"]
          : 0,
      http_reqs_per_sec:
        data.metrics.http_reqs
          ? data.metrics.http_reqs.values.rate
          : 0,
      iterations_per_sec:
        data.metrics.iterations
          ? data.metrics.iterations.values.rate
          : 0,
      vus_max:
        data.metrics.vus_max
          ? data.metrics.vus_max.values.max
          : 0,
      dropped_iterations:
        data.metrics.dropped_iterations
          ? data.metrics.dropped_iterations.values.count
          : 0,
    },
  };

  const filename = `results-${TOPOLOGY}-${TARGET_RATE}rps.json`;
  const output = {};
  output[filename] = JSON.stringify(summary, null, 2);
  output["stdout"] = textSummary(data);
  return output;
}

function safeFixed(val, digits) {
  return val != null ? val.toFixed(digits) : "N/A";
}

function textSummary(data) {
  let out = `\n${"=".repeat(60)}\n`;
  out += `  Load Test Results: ${TOPOLOGY} @ ${TARGET_RATE} req/s\n`;
  out += `  Target URLs: ${TARGET_URLS.join(", ")}\n`;
  out += `${"=".repeat(60)}\n\n`;

  const m = data.metrics;
  if (m.js_exec_count) {
    out += `  JS Executions:      ${m.js_exec_count.values.count}\n`;
  }
  if (m.js_exec_success) {
    out += `  Success Rate:       ${(m.js_exec_success.values.rate * 100).toFixed(1)}%\n`;
  }
  if (m.iterations) {
    out += `  Iterations/sec:     ${m.iterations.values.rate.toFixed(1)}\n`;
  }
  if (m.http_reqs) {
    out += `  HTTP Reqs/sec:      ${m.http_reqs.values.rate.toFixed(1)}\n`;
  }
  if (m.js_exec_duration) {
    const d = m.js_exec_duration.values;
    out += `  Exec Duration:\n`;
    out += `    avg:  ${safeFixed(d.avg, 2)} ms\n`;
    out += `    p50:  ${safeFixed(d["p(50)"], 2)} ms\n`;
    out += `    p95:  ${safeFixed(d["p(95)"], 2)} ms\n`;
    out += `    p99:  ${safeFixed(d["p(99)"], 2)} ms\n`;
    out += `    max:  ${safeFixed(d.max, 2)} ms\n`;
  }
  if (m.dropped_iterations) {
    out += `  Dropped Iterations: ${m.dropped_iterations.values.count}\n`;
  }
  if (m.vus_max) {
    out += `  Max VUs Used:       ${m.vus_max.values.max}\n`;
  }

  out += `\n${"=".repeat(60)}\n`;
  return out;
}
