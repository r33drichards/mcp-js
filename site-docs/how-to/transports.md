# Transports: stdio, HTTP, SSE

Install the [local service policy](policies.md#start-a-local-server) under
`/etc/mcp/service.rego`. Save this configuration as `/etc/mcp/policies.json`.

```json
{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]}}
```

The shell examples below assume these settings. Approve any different bind
address in the policy before exposing a server beyond loopback. Add guest
grants for the operations you intend to run.

```bash
export MCP_V8_POLICIES_JSON=/etc/mcp/policies.json
export MCP_V8_BIND_HOST=127.0.0.1
```

Recipes for starting mcp-v8 on each of its three transports and for locating the bundled OpenAPI spec.

## Configure stdio in an MCP client

stdio is the default. No port flag is needed. Your MCP client spawns the process and communicates over stdin/stdout.

Minimal configuration (Claude Desktop format):

```json
{
  "mcpServers": {
    "mcp-v8": {
      "command": "mcp-v8",
      "args": ["--policies-json", "/etc/mcp/policies.json"]
    }
  }
}
```

Pass additional flags via `args`. For example, to set a custom session database path:

```json
{
  "mcpServers": {
    "mcp-v8": {
      "command": "mcp-v8",
      "args": ["--policies-json", "/etc/mcp/policies.json", "--session-db-path", "/var/lib/mcp-v8/sessions"]
    }
  }
}
```

Tracing output goes to stderr; the MCP client typically does not display it.

## Expose Streamable HTTP

Use `--http-port` to serve MCP over HTTP. The flag accepts any available port number.

```bash
mcp-v8 --http-port=8080
```

### Choose HTTP interfaces

All three interfaces share one listener and default to enabled. Set each
switch to `true` or `false` independently. The switches apply to `--http-port`,
including when the server selects it from `PORT`.

| CLI option | TOML or JSON | Environment variable | Controls |
| --- | --- | --- | --- |
| `--http-exec` | `http_exec` | `MCP_V8_HTTP_EXEC` | REST API including `/api/exec`, artifact uploads and HTTP function routes |
| `--http-mcp` | `http_mcp` | `MCP_V8_HTTP_MCP` | Standard `/mcp` catalog with `run_js`, local tools and configured proxy features |
| `--http-gateway` | `http_gateway` | `MCP_V8_HTTP_GATEWAY` | [Upstream-only MCP catalog](mcp-client.md#deploy-as-a-gateway-for-upstream-code-mode) at `/gateway` |

```bash
# REST execution only
mcp-v8 --http-port 8080 --http-mcp false --http-gateway false

# Standard MCP only
mcp-v8 --http-port 8080 --http-exec false --http-gateway false

# REST execution and the upstream gateway
mcp-v8 --http-port 8080 --http-mcp false

# Gateway only, with upstream servers and policies in gateway.toml
mcp-v8 --http-port 8080 --config gateway.toml --http-exec false --http-mcp false
```

Each switch controls a route. Disabling REST leaves `run_js` available
through an enabled `/mcp`. Disabling `/gateway` preserves the proxy features
already configured on `/mcp`. The two MCP endpoints share upstream connections
and policies and use separate client sessions. To prevent local code execution
through either API, disable both REST and standard MCP. The public health
check at `/api-doc/openapi.json` remains available even with all three off
and returns an empty paths map when REST is off.

When either MCP endpoint is enabled, authenticated HTTP also supports [source-specific Apps endpoints](../concepts/mcp-client.md#isolated-apps-endpoints)
under `/mcp/apps/` and [webhook receivers](mcp-client.md#deliver-events-by-webhook)
under `/mcp/events/webhooks/` for configured sources. Apps calls use the
client's bearer token. Producers sign callbacks with an independent
per-subscription secret. Preserve the original bytes and webhook headers
when forwarding a callback through a reverse proxy.

To restrict the heap size and set a custom storage directory:

```bash
mcp-v8 --http-port=8080 \
        --heap-memory-max=32 \
        --heap-store=dir \
        --heap-dir=/var/lib/mcp-v8/heaps
```

`--http-port` and `--sse-port` are mutually exclusive. Passing both is an error.

## Control `Host` and `Origin` validation

The Streamable HTTP transport validates the inbound `Host` header and answers
`403 Forbidden: Host header is not allowed` when it does not match. By default
only `localhost`, `127.0.0.1` and `::1` are accepted, whatever `--bind-host` is.

This is DNS-rebinding protection. The attack is not a page fetching
`http://localhost:<port>` directly — that request carries `Host: localhost`,
which the allowlist permits. It is a page served from `evil.example` whose DNS
the attacker re-points at a loopback address once the page has loaded: the
browser still treats it as same-origin, so it sends the request to `127.0.0.1`
carrying `Host: evil.example`, and the allowlist rejects it. Against a server
exposing `run_js`, letting that through is arbitrary code execution.

The default does **not** relax for a wildcard bind. `0.0.0.0` still answers on
`127.0.0.1`, so a browser on the same machine reaches it exactly as it would an
explicit loopback bind — the exposure follows what can reach the port, not which
address was bound.

Serving clients over a network is therefore an explicit choice. Name the
hostnames clients use, or pass `*` to turn the check off. Entries are hostnames
or `host:port` authorities, and a bare hostname matches any port:

```bash
mcp-v8 --http-port=8080 --allowed-hosts=mcp.example.com,mcp.example.com:8443
mcp-v8 --http-port=8080 --allowed-hosts='*'
```

The Docker image ships `MCP_V8_ALLOWED_HOSTS=*`, because publishing a container
that listens on a port is already that choice. Narrow it back down with
`-e MCP_V8_ALLOWED_HOSTS=mcp.example.com` when the hostnames are known.

Skipping this on a server reachable only over a private network is a real
tradeoff, not a formality: rebinding works against private addresses too, so a
browser on that network can still be aimed at the port.

`--allowed-origins` gates the browser `Origin` header the same way, and is empty
by default, which skips Origin validation. When it is non-empty a request
carrying an unlisted `Origin` is rejected, while one sending no `Origin` at all
still passes — so setting it does not break non-browser clients:

```bash
mcp-v8 --http-port=8080 --allowed-origins=https://app.example.com
```

Both accept `MCP_V8_ALLOWED_HOSTS` / `MCP_V8_ALLOWED_ORIGINS` and the matching
config-file keys. The same checks apply to the legacy `--sse-port` transport.

## Take the port from `PORT`

Hosted platforms (Railway, Render, Heroku, Fly, Cloud Run, …) assign a port at
runtime and inject it as `$PORT` rather than a project-specific variable, then
route their health checks to it. When no port is configured any other way,
`mcp-v8` folds `$PORT` into `--http-port`:

```bash
PORT=52341 mcp-v8   # equivalent to: mcp-v8 --http-port=52341
```

This makes the published Docker image deployable on those platforms with no
start-command or argument overrides.

`$PORT` is the lowest-precedence way to choose a port. Highest first:

1. An explicit `--http-port`/`--sse-port` argument.
2. `MCP_V8_HTTP_PORT` / `MCP_V8_SSE_PORT`.
3. `http_port` / `sse_port` in a [config file](../reference/config-file.md).
4. `$PORT` — always selects Streamable HTTP, never the legacy SSE transport.
5. Nothing set — the stdio transport.

An empty or whitespace-only `$PORT` counts as unset, so `PORT=` returns the
process to stdio. A value that is not a number in `0..=65535` is rejected at
startup rather than silently ignored. Because `$PORT` selects a transport and
not merely a number, [`--metadata-only`](clustering.md#run-a-metadata-only-node)
nodes — which serve no MCP transport — ignore it entirely.

## Expose SSE

Use `--sse-port` to serve MCP over the older SSE transport. This is compatible with MCP clients that do not support Streamable HTTP.

The server rejects `--sse-port` when Skills are configured. For network
access to a catalog, use [Streamable HTTP](skills.md#connect-over-streamable-http).

```bash
mcp-v8 --sse-port=8081
```

The server binds on `0.0.0.0:8081`. Two endpoints are registered:

- `GET /sse` — the long-lived SSE stream the client subscribes to.
- `POST /message` — the endpoint the client posts MCP messages to.

The REST sidecar (`/api/*`) and `GET /api-doc/openapi.json` are also available on the same port.

`--sse-port` and `--http-port` are mutually exclusive.

### Proxy access for legacy clients

By default, SSE serves only the local tools and four documentation resources.
For an existing SSE client, add `--sse-proxy` (`sse_proxy = true` in config)
to a server configured with [MCP sources and policy](mcp-client.md) and
JWT authentication. Supply the bearer token on both the GET and every POST.
Use the exact endpoint sent by the stream. Its random session ID belongs to
the verified issuer and subject on that open connection. Closing the stream
cancels pending proxy requests and removes its resource watches.
Initialize within 30 seconds. The adapter accepts up to 64 open connections.
Each has room for 16 queued messages in either direction. If the outgoing
queue fills or a watch loses its source or authorization, the adapter closes
the stream. Reconnect, refresh the catalog and subscribe again.

The adapter negotiates 2024-11-05 or 2025-03-26. It supports configured tools,
resources and templates, prompts, completions, and per-URI
`resources/subscribe` and `resources/unsubscribe` for sources that expose
resource watches. Grant the corresponding methods and `resources/read`
through [`policies.mcp_proxy`](mcp-client.md#control-proxy-access-with-hooks)
and approve the remote attempts through the service policy.
Resource links are returned as text containing the qualified URI.
Declare `roots` or `sampling` at initialization to receive
[authorized callbacks](mcp-client.md#compatibility-with-roots-and-sampling).
Send each answer once on the same authenticated `/message` endpoint.
Responses are limited to 64 KiB. Tasks, skills, elicitation and modern
event streams are unavailable on the SSE adapter.
To migrate, replace both SSE flags with `--http-port=8081` and point your
Streamable HTTP client at `/mcp` on the same host.

## Find the OpenAPI doc endpoint

When the server is running with `--http-port` or `--sse-port`, the OpenAPI 3 spec for the REST sidecar is served at:

```
GET /api-doc/openapi.json
```

Example:

```bash
curl -s http://localhost:8080/api-doc/openapi.json | python3 -m json.tool | head -30
```

### Print the spec without starting the server

To generate the spec offline (for import into an API tool):

```bash
mcp-v8 --print-openapi > openapi.json
```

The process prints the spec to stdout and exits immediately — no port is opened.

## See also

- [Concepts](../concepts/transports.md)
- [How-to: async execution](../how-to/async-execution.md)
- [How-to: authentication](../how-to/authentication.md)
- [How-to: clustering](../how-to/clustering.md)
- [CLI flags reference](../reference/cli-flags.md)
