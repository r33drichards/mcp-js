#!/usr/bin/env bash
# run-local.sh — Run a load test benchmark locally.
#
# Usage:
#   ./loadtest/run-local.sh                           # cluster-stateful, 1000 req/s, 60s
#   ./loadtest/run-local.sh single stateless           # single-stateless
#   ./loadtest/run-local.sh cluster stateful 5000 30s  # cluster-stateful, 5000 req/s, 30s
#   LOADTEST_SERVICE_POLICY=1 ./loadtest/run-local.sh single stateless 100 60s
set -euo pipefail

TOPOLOGY="${1:-cluster}"
MODE="${2:-stateful}"
RATE="${3:-1000}"
DURATION="${4:-60s}"
LABEL="${TOPOLOGY}-${MODE}"
export LOADTEST_SERVICE_POLICY="${LOADTEST_SERVICE_POLICY:-0}"
if [[ ! "$LOADTEST_SERVICE_POLICY" =~ ^[01]$ ]]; then
  echo "LOADTEST_SERVICE_POLICY must be 0 (server default) or 1 (explicit service policy)" >&2
  exit 1
fi
if [ "$LOADTEST_SERVICE_POLICY" = 1 ]; then
  LABEL="${LABEL}-service-policy"
fi

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
BINARY="${LOADTEST_SERVER_BIN:-${PROJECT_DIR}/target/release/server}"
RESULTS_DIR="${LOADTEST_RESULTS_DIR:-${PROJECT_DIR}/results}"
if [[ ! "$RATE" =~ ^[1-9][0-9]*$ || ! "$TOPOLOGY" =~ ^(single|cluster)$ || ! "$MODE" =~ ^(stateful|stateless)$ ]]; then
  echo "Expected single|cluster, stateful|stateless and a positive integer rate" >&2
  exit 1
fi
mkdir -p "$RESULTS_DIR"
RESULTS_DIR=$(cd "$RESULTS_DIR" && pwd)
DATA_DIR=$(mktemp -d "${TMPDIR:-/tmp}/mcp-loadtest.XXXXXXXX")

cleanup() {
  echo ""
  echo "Stopping servers..."
  for pidfile in "${DATA_DIR}"/*.pid; do
    [ -f "$pidfile" ] || continue
    kill "$(cat "$pidfile")" 2>/dev/null || true
  done
  sleep 1
  for pidfile in "${DATA_DIR}"/*.pid; do
    [ -f "$pidfile" ] || continue
    pid=$(cat "$pidfile")
    kill -9 "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  for log in "$DATA_DIR"/*.log; do
    [ -f "$log" ] || continue
    cp "$log" "$RESULTS_DIR/${LABEL}-${RATE}rps-${log##*/}"
  done
  rm -rf "$DATA_DIR"
}
trap cleanup EXIT

# ── Preflight ──────────────────────────────────────────────────────────
if ! command -v k6 &>/dev/null; then
  echo "Error: k6 is not installed. Install with: brew install k6" >&2
  exit 1
fi

if [ ! -x "$BINARY" ] && [ -z "${LOADTEST_SERVER_BIN:-}" ]; then
  echo "Binary not found at ${BINARY}, building..."
  (cd "$PROJECT_DIR" && nix develop --command bash -c "cargo build --release -p server")
fi

# ── Data dirs ──────────────────────────────────────────────────────────
mkdir -p "${DATA_DIR}/node"{1,2,3}/{heaps,sessions}

echo "============================================================"
echo "  Benchmark: ${LABEL} @ ${RATE} req/s for ${DURATION}"
echo "  LOADTEST_SERVICE_POLICY=$LOADTEST_SERVICE_POLICY"
echo "============================================================"
echo ""

# ── Start servers ──────────────────────────────────────────────────────
export MCP_V8_BIND_HOST=127.0.0.1
export MCP_V8_CLUSTER_BIND_HOST=127.0.0.1
MCP_V8_POLICIES_JSON=$(python3 "${PROJECT_DIR}/server/tests/fixtures/e2e_policies.py" "$TOPOLOGY" "$MODE")
export MCP_V8_POLICIES_JSON

if [ "$TOPOLOGY" = "single" ]; then
  ARGS=(--http-port=3001 --session-db-path="${DATA_DIR}/node1/sessions")
  if [ "$MODE" = "stateful" ]; then
    ARGS+=(--heap-store=dir --heap-dir="${DATA_DIR}/node1/heaps")
  fi

  echo "Starting single node on port 3001..."
  "$BINARY" "${ARGS[@]}" > "${DATA_DIR}/node1.log" 2>&1 &
  echo $! > "${DATA_DIR}/node1.pid"

  TARGET_URLS="http://127.0.0.1:3001"
else
  export MCP_V8_CLUSTER_TOKEN="${MCP_V8_CLUSTER_TOKEN:-$(openssl rand -hex 32)}"
  if [ "${GITHUB_ACTIONS:-}" = true ]; then
    echo "::add-mask::$MCP_V8_CLUSTER_TOKEN"
  fi
  for i in 1 2 3; do
    HTTP_PORT=$((3000 + i))
    CLUSTER_PORT=$((4000 + i))
    NODE_ID="node${i}"

    PEERS=""
    for j in 1 2 3; do
      if [ "$j" -ne "$i" ]; then
        [ -n "$PEERS" ] && PEERS="${PEERS},"
        PEERS="${PEERS}node${j}@127.0.0.1:$((4000 + j))"
      fi
    done

    MODE_ARGS=(--session-db-path="${DATA_DIR}/${NODE_ID}/sessions")
    if [ "$MODE" = "stateful" ]; then
      MODE_ARGS+=(--heap-store=dir --heap-dir="${DATA_DIR}/${NODE_ID}/heaps")
    fi

    echo "Starting ${NODE_ID} on HTTP ${HTTP_PORT}, cluster ${CLUSTER_PORT}..."
    "$BINARY" --http-port=${HTTP_PORT} "${MODE_ARGS[@]}" \
      --cluster-port=${CLUSTER_PORT} \
      --node-id=${NODE_ID} \
      --peers=${PEERS} \
      --advertise-addr=127.0.0.1:${CLUSTER_PORT} \
      --heartbeat-interval=200 \
      --election-timeout-min=1000 \
      --election-timeout-max=2000 \
      > "${DATA_DIR}/${NODE_ID}.log" 2>&1 &
    echo $! > "${DATA_DIR}/${NODE_ID}.pid"
  done

  TARGET_URLS="http://127.0.0.1:3001,http://127.0.0.1:3002,http://127.0.0.1:3003"
fi

# ── Health check ───────────────────────────────────────────────────────
echo ""
echo "Waiting for servers to be ready..."

IFS=',' read -ra URLS <<< "$TARGET_URLS"
for index in "${!URLS[@]}"; do
  URL=${URLS[$index]}
  pid=$(cat "$DATA_DIR/node$((index + 1)).pid")
  for i in $(seq 1 30); do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "ERROR: Server exited before becoming ready on $URL"
      tail -n 30 "$DATA_DIR"/*.log
      exit 1
    fi
    if curl -sf --max-time 10 -o /dev/null -X POST "${URL}/api/exec" \
      -H 'Content-Type: application/json' \
      -d '{"code":"1"}' 2>/dev/null; then
      echo "  ${URL} ready"
      break
    fi
    if [ "$i" -eq 30 ]; then
      echo "ERROR: ${URL} did not become ready"
      cat "${DATA_DIR}"/*.log 2>/dev/null || true
      exit 1
    fi
    sleep 1
  done
done

if [ "$TOPOLOGY" = "cluster" ]; then
  echo "Waiting for Raft leader election..."
  for i in $(seq 1 30); do
    if curl -sf --max-time 5 -H "Authorization: Bearer ${MCP_V8_CLUSTER_TOKEN}" http://127.0.0.1:4001/raft/status \
      | jq -e '.leader_id != null' >/dev/null; then
      echo "  Raft leader elected"
      break
    fi
    if [ "$i" -eq 30 ]; then
      echo "ERROR: No Raft leader elected"
      exit 1
    fi
    sleep 1
  done
fi

# Check the complete path, including the console policy, before applying load.
URL=${URLS[0]}
EXEC_ID=$(curl -fsS --max-time 10 "$URL/api/exec" -H 'Content-Type: application/json' \
  -d '{"code":"console.log(1 + 1);"}' | jq -er '.execution_id')
for i in $(seq 1 30); do
  STATUS=$(curl -fsS --max-time 10 "$URL/api/executions/$EXEC_ID" | jq -er '.status | ascii_downcase')
  case "$STATUS" in
    completed) break ;;
    failed|timed_out|timedout|cancelled) echo "Smoke execution $STATUS"; exit 1 ;;
  esac
  sleep 1
done
if [ "$STATUS" != completed ] || [ "$(curl -fsS --max-time 10 "$URL/api/executions/$EXEC_ID/output" | jq -er '.data')" != 2 ]; then
  echo "ERROR: Smoke execution did not produce 2"
  exit 1
fi
echo "Smoke test passed"

# ── Run k6 ─────────────────────────────────────────────────────────────
echo ""
OUTPUT=()
if [ "${LOADTEST_RAW:-1}" = 1 ]; then
  OUTPUT+=(--out "json=${RESULTS_DIR}/raw-${LABEL}-${RATE}.json")
fi
# Write to a fresh directory so a previous summary cannot hide a failed run.
status=0
(cd "$DATA_DIR" && k6 run "${OUTPUT[@]}" \
  -e TARGET_URLS="${TARGET_URLS}" \
  -e TARGET_RATE="${RATE}" \
  -e DURATION="${DURATION}" \
  -e TOPOLOGY="${LABEL}" \
  "${SCRIPT_DIR}/k6-load-test.js") || status=$?

# Save the current measurements even when k6 fails a threshold.
summary="results-${LABEL}-${RATE}rps.json"
if [ -s "$DATA_DIR/$summary" ]; then
  mv "$DATA_DIR/$summary" "$RESULTS_DIR/"
elif [ "$status" -eq 0 ] || [ "$status" -eq 99 ]; then
  echo "ERROR: k6 did not produce $summary" >&2
  exit 1
fi

# Saturation is useful benchmark data. The light-load baseline is a gate.
if [ "$status" -eq 99 ] && [ "${LOADTEST_STRICT:-0}" != 1 ]; then
  echo "WARNING: k6 thresholds missed at $RATE req/s" >&2
  if [ "${GITHUB_ACTIONS:-}" = true ]; then
    echo "::warning::k6 thresholds missed for $LABEL at $RATE req/s"
  fi
elif [ "$status" -ne 0 ]; then
  exit "$status"
fi
for pidfile in "$DATA_DIR"/*.pid; do
  if ! kill -0 "$(cat "$pidfile")" 2>/dev/null; then
    echo "ERROR: Server exited during the benchmark" >&2
    exit 1
  fi
done
jq -e '.metrics | .js_exec_count > 0 and .js_exec_success_rate > 0' "$RESULTS_DIR/$summary" >/dev/null || {
  echo "ERROR: No successful JS executions at $RATE req/s" >&2
  exit 1
}

# ── Report ─────────────────────────────────────────────────────────────
echo ""
"${SCRIPT_DIR}/generate-report.sh" "$RESULTS_DIR"
