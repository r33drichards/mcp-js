#!/bin/sh
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
for program in cargo node npm git curl gzip; do
  if ! command -v "$program" >/dev/null 2>&1; then
    echo "Workroom setup requires $program. See README.md for prerequisites." >&2
    exit 1
  fi
done
node -e "if (Number(process.versions.node.split('.')[0]) < 24 || typeof WebAssembly.Suspending !== 'function') { console.error('Install Node.js 24 or later with WebAssembly JSPI.'); process.exit(1); }"
./scripts/bootstrap-wrev.sh
npm ci --ignore-scripts --no-audit --no-fund
if [ -z "${COWORK_MCP_BIN:-}" ]; then
  ./scripts/install-mcp-js.sh
fi
cargo build --locked --workspace
