# WebSocket connections

Recipes for enabling the `WebSocket` global, restricting which endpoints are
reachable, and injecting authentication headers into the handshake
server-side.

## Enable WebSocket with a host allowlist

The WHATWG `WebSocket` class is available in JS only when the server is
started with a `--policies-json` configuration that includes a `websocket`
section. Without it, the global does not exist.

Create a policy that allows only specific hosts (`websocket.rego`):

```rego
package mcp.websocket

default allow = false

allow if {
    input.operation in {"connect", "attach_credentials"}
    input.url_parsed.host == "stream.example.com"
    input.url_parsed.scheme == "wss"
}

allow if {
    input.operation in {"send", "receive", "close", "drop"}
}
```

Install the [local service policy](policies.md#start-a-local-server) and
save the following as `policies.json`. The console grant covers the
`console.log` calls in the example.

```json
{
  "service": {"policies":[{"url":"file:///etc/mcp/service.rego"}]},
  "console": {"pre":[{"url":"inline:js:function pre(i) { return {allow:i.level===0} }"}]},
  "websocket": {
    "policies": [
      { "url": "file:///path/to/websocket.rego" }
    ]
  }
}
```

Start the server:

```bash
mcp-v8 --bind-host=127.0.0.1 --http-port=8080 --policies-json=/path/to/policies.json
```

The handshake receives a `connect` decision. The host checks
`attach_credentials` separately when a header rule matches. Header
values stay redacted. A typical connection input looks like this.

```json
{
  "operation": "connect",
  "url": "wss://stream.example.com/feed",
  "protocols": ["graphql-ws"],
  "headers": { "x-api-key": "[redacted]" },
  "url_parsed": { "scheme": "wss", "host": "stream.example.com", "port": null, "path": "/feed", "query": "" }
}
```

A denied connect surfaces in JS the way a network failure does: an `error`
event followed by a `close` event with `wasClean: false` and code 1006.

An empty `policies` list grants nothing. Every send, receive, close and
drop needs an independent decision with the socket's `rid`. A send
includes `kind` and `data_length`. A close includes `code` and
`reason_length`. Granting only `connect` denies the remaining operations.
Runtime cleanup can still release the socket.

## Use it from JS

The class follows the browser API:

```js
const ws = new WebSocket("wss://stream.example.com/feed", ["graphql-ws"]);
ws.binaryType = "arraybuffer";
ws.onmessage = (event) => console.log(event.data);
ws.onopen = () => ws.send("subscribe");
ws.onclose = (event) => console.log("closed", event.code, event.wasClean);
```

Two runtime-specific notes:

- **Close your sockets.** An execution's event loop stays alive while a
  socket is open (like a Node or Deno process). A `run_js` call that leaves a
  socket open runs until the execution timeout.
- **Connections do not survive turns.** In stateful sessions the V8 heap is
  snapshotted between calls, but a live TCP connection cannot be. A socket
  from a previous call behaves as closed.

## Inject handshake credentials server-side

Fetch header-injection rules (`--fetch-header` /
`--fetch-header-config`) also apply to WebSocket handshakes for matching
origins:

```bash
mcp-v8 --bind-host=127.0.0.1 --http-port=8080 \
  --policies-json=/path/to/policies.json \
  --fetch-header "scheme=wss,host=stream.example.com,header=Authorization,value=Bearer my-token"
```

The browser WebSocket API has no way to set *or read* handshake headers, so
the injected credential is structurally invisible to JS: sandboxed code can
use the authenticated connection but can never observe the token. Rules are
origin-scoped, so the credential is only ever attached to handshakes with the
configured scheme, host, and effective port. Plaintext `ws` or a non-default
port must be configured explicitly. (Method matchers treat the handshake as
`GET`.)

## Conformance

The implementation is gated on a vendored subset of the
[Web Platform Tests](https://github.com/web-platform-tests/wpt) `websockets/`
suite — see `server/tests/wpt/` — covering constructor validation, close-code
semantics, messaging, and `binaryType` behavior.

## See also

- [How-to: Network access with fetch](fetch.md) — the same policy and
  header-injection model, for HTTP.
- [Concepts: Security policies](../concepts/policies.md)
