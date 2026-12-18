# Install

`mcp-v8` ships as a single server binary (`mcp-v8`) plus an optional CLI client
(`mcp-v8-cli`). The [WebAssembly server](#webassembly-server) packages
mcp-js with QuickJS for a WASI host or Wasmer Edge.

## WebAssembly server

Choose **mcp-js-wasi** for a portable command without outbound networking.
Choose **mcp-js-wasix** for outbound connections on Wasmer. Both support
MCP over stdio and authenticated HTTP on a WCGI host.

| Documentation | Start here |
|---|---|
| Tutorial | [Call a stock service from a Python MCP client and TypeScript](../tutorials/wasm-server.md) |
| How-to | [Download, build or deploy the server](../how-to/wasm-server.md) |
| How-to | [Prepare each run with operator scripts](../how-to/wasm-server.md#prepare-each-run) |
| How-to | [List executions and read console output](../how-to/wasm-server.md#read-console-output-by-execution-id) or [retain history across requests](../how-to/wasm-server.md#keep-execution-history-across-requests) |
| How-to | [Store and retrieve artifacts across requests](../how-to/wasm-server.md#keep-artifacts-across-requests) |
| How-to | [Connect and forward downstream MCP tools](../how-to/wasix-mcp.md) |
| How-to | [Enable fetch and remote imports](../how-to/wasix-network.md) |
| Explanation | [Understand request lifetime, permissions and downstream sessions](../concepts/wasm-server.md) |
| Reference | [Look up WASI and WASIX settings, APIs, policy inputs and limits](../reference/wasm-server.md) |

The installation methods below apply to the native V8 server.

## Nix (recommended)

The repo is a flake. Run the server directly:

```bash
# Run the latest server
nix run github:r33drichards/mcp-js -- --help

# Or build it into ./result/bin/server
nix build github:r33drichards/mcp-js
./result/bin/server --help
```

For local development, enter the dev shell (provides the Rust toolchain and the
pinned V8 archive so `cargo` works without downloading V8):

```bash
git clone https://github.com/r33drichards/mcp-js
cd mcp-js
nix develop          # then: cargo run -p server -- --help
```

The default dev shell provides the standalone server's pinned
`RUSTY_V8_ARCHIVE`. The [embedded libraries](embedded-libraries.md) use a
separate sandbox build.

## Prebuilt binary (install scripts)

The install scripts download the matching release binary from GitHub and
install it in `/usr/local/bin`.

```bash
# Server
curl -fsSL https://raw.githubusercontent.com/r33drichards/mcp-js/main/install.sh | bash

# CLI client
curl -fsSL https://raw.githubusercontent.com/r33drichards/mcp-js/main/install-cli.sh | bash
```

Set `MCP_V8_VERSION` to pin a specific release. The server installer also
accepts `MCP_V8_INSTALL_DIR` for an existing writable directory on your
`PATH`. Both installers support Linux x86_64, Linux arm64 and macOS
Apple Silicon (arm64).

## Start a local server

From a matching repository checkout, review `policies/service.rego`. The
development profile allows loopback listeners, worker processes and local
service storage. The separate console rule below allows `console.log`.
For a Nix build, substitute `./result/bin/server` for `mcp-v8`.

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port 8080 --heap-store none \
  --policies-json "{
    \"service\":{\"policies\":[{\"url\":\"file://$PWD/policies/service.rego\"}]},
    \"console\":{\"pre\":[{\"url\":\"inline:js:function pre(i){return {allow:i.level===0}}\"}]}
  }"
```

Other guest capabilities require [their own grants](../how-to/policies.md).
For a different bind address or remote storage, review the
[service operations](../concepts/policies.md#service-operations) first.

## Download from a running server

A running HTTP/SSE server serves CLI binaries that exactly match its own version:

```bash
curl http://localhost:8080/api/cli                 # JSON index of available platforms
curl -L http://localhost:8080/api/cli/linux-x86_64 -o mcp-v8-cli && chmod +x mcp-v8-cli
```

Platforms: `linux-x86_64`, `linux-aarch64`, `macos-aarch64`. (Dev/local builds may
not embed binaries; those endpoints then return 404.)

## Docker / Docker Compose

The repository includes Compose stacks for common topologies. When using a current build, configure service grants for the container listener, workers and selected storage before launch.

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

Choose the [Node.js SDK, Python SDK or static UniFFI library](embedded-libraries.md)
to run the engine in-process on Linux x64. Check the
[memory limits and buffer transfer cost](../reference/embedded-runtime.md).
The separate TypeScript HTTP client connects to a server.
See [upgrade notes](../reference/release-upgrade.md) before changing persistence
formats or runtime versions.

For npm commands pinned to a GitHub release, use
[Install packages from GitHub Releases](github-release-packages.md).
