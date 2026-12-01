# Install

`mcp-v8` ships as a single server binary (`mcp-v8`) plus an optional CLI client
(`mcp-v8-cli`). Pick whichever installation method fits your environment.

## Nix (recommended)

The repo is a flake. Run the server directly:

```bash
# Run the latest server
nix run github:r33drichards/mcp-js -- --help

# Or build it into ./result/bin/server
nix build github:r33drichards/mcp-js
./result/bin/server --http-port=8080 --heap-store none
```

For local development, enter the dev shell (provides the Rust toolchain and the
pinned V8 archive so `cargo` works without downloading V8):

```bash
git clone https://github.com/r33drichards/mcp-js
cd mcp-js
nix develop          # then: cargo run -p server -- --help
```

The default dev shell provides the pinned `RUSTY_V8_ARCHIVE`. Building the
project does not require rebuilding V8 from source; keep that archive configured.

## Prebuilt binary (install scripts)

The install scripts download the matching release binary from GitHub and drop it in
`/usr/local/bin`:

```bash
# Server
curl -fsSL https://raw.githubusercontent.com/r33drichards/mcp-js/main/install.sh | bash

# CLI client
curl -fsSL https://raw.githubusercontent.com/r33drichards/mcp-js/main/install-cli.sh | bash
```

Set `MCP_V8_VERSION` to pin a specific release. Supported platforms: Linux x86_64,
Linux arm64, and macOS Apple Silicon (arm64).

## Download from a running server

A running HTTP/SSE server serves CLI binaries that exactly match its own version:

```bash
curl http://localhost:8080/api/cli                 # JSON index of available platforms
curl -L http://localhost:8080/api/cli/linux-x86_64 -o mcp-v8-cli && chmod +x mcp-v8-cli
```

Platforms: `linux-x86_64`, `linux-aarch64`, `macos-aarch64`. (Dev/local builds may
not embed binaries; those endpoints then return 404.)

## Docker / Docker Compose

The repo includes ready-made Compose stacks for common topologies:

| File | Topology |
|------|----------|
| `docker-compose.yml` | Single node + OPA, fetch enabled |
| `docker-compose.single-node.yml` | Single stateless node behind nginx |
| `docker-compose.single-node-stateful.yml` | Single stateful node (FS heaps) |
| `docker-compose.cluster.yml` | 3-node Raft cluster + nginx load balancer |
| `docker-compose.cluster-stateless.yml` | 3-node stateless cluster (benchmarking) |
| `docker-compose.module-policy.yml` | External modules gated by an OPA policy |
| `docker-compose.secure-sessions.yml` | Keycloak (JWKS) + OPA + server |

```bash
docker compose -f docker-compose.single-node-stateful.yml up --build
# server reachable at http://localhost:8080/mcp
```

## Bun runtime

MCP `run_js` and REST `/api/exec` can execute JavaScript and TypeScript with
Bun's JavaScriptCore engine. Set `--runtime bun` at startup, or set
`MCP_V8_RUNTIME=bun` or `runtime = "bun"` in the configuration file. V8 remains
the default.

```bash
docker pull oven/bun:1.4.4-alpine
mcp-v8 --runtime bun --http-port 8080
```

From a second terminal, submit a TypeScript script.

```bash
curl -fsS http://localhost:8080/api/exec \
  -H 'Content-Type: application/json' \
  -d '{"code":"const answer: number = 42; console.log(Bun.version, answer);"}'
```

The server needs access to a Docker daemon that runs Linux containers and
enforces memory, CPU, and process limits. It uses the local image and starts a
fresh container for each execution. The guest runs as an unprivileged user with
a read-only image filesystem, no network, and no host mounts. The memory limit
applies to the entire container and has a 64 MiB minimum. Requests can set
memory and timeout limits within the server's configured ceilings.
Results use the existing execution status, console output, and cancellation
endpoints. Bun captures up to 1 MiB each on stdout and stderr for a run.

Bun mode runs stateless scripts. Use the V8 runtime for snapshots, policy-granted
guest capabilities, preloaded WASM or MCP tools, and HTTP functions. A
server-side `run_js` file read can still supply the source when enabled.

## Verify

```bash
mcp-v8 --help            # or: ./result/bin/server --help
mcp-v8 --print-openapi   # prints the REST OpenAPI spec
```

## Next steps

- [Tutorials](../tutorials/overview.md) — run your first code.
- [Transports](../concepts/transports.md) — choose stdio, HTTP, or SSE.
- [CLI flags reference](../reference/cli-flags.md) — every configuration flag.

## Embed instead of running a server

The [native JavaScript SDK](../how-to/native-javascript-sdk.md) runs the engine
in-process on supported Linux x64 hosts. Choose the glibc or Alpine/musl release
asset explicitly. The separate TypeScript HTTP client connects to a server.
See [upgrade notes](../reference/release-upgrade.md) before changing persistence
formats or runtime versions.

For npm commands pinned to a GitHub release, use
[Install packages from GitHub Releases](github-release-packages.md).
