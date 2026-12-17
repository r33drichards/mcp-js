# Calling upstream MCP servers

Recipes for connecting upstream MCP servers to mcp-v8 and using them from JavaScript.

## Deploy as a gateway for upstream Code Mode

Point a Code Mode client at `http://127.0.0.1:8080/gateway` after starting
the server with a working [proxy configuration](#control-proxy-access-with-hooks).

```bash
mcp-v8 --config gateway.toml --http-port 8080 --bind-host 127.0.0.1
```

The gateway omits local tools (including `run_js`), instructional stubs and
local documentation. Check `tools/list` from the client. An authorized
`search` tool on source `east` appears as `east__search`. Call it directly
with its original arguments. The service, `mcp_proxy` and `mcp_tools` checks
still apply. Missing approvals can leave the catalog empty. Configure caller
authentication for network deployments.

By default the same listener also serves `/mcp` and REST execution. To
[disable those interfaces](transports.md#choose-http-interfaces), set
`http_exec = false` and `http_mcp = false` at the top of `gateway.toml`,
or pass both switches when starting the server.

```bash
mcp-v8 --config gateway.toml --http-port 8080 --bind-host 127.0.0.1 \
  --http-exec false --http-mcp false
```

This leaves `/gateway` and the public OpenAPI health check available.
Omit any local skill catalog, which requires `/mcp`. The separate gateway
catalog is available over Streamable HTTP. The HTTP switches leave stdio
and legacy SSE unchanged.

## Authorize the service and the guest

The examples use a host-owned `policies.json` passed to `--policies-json`.
Include the [service policies](../concepts/policies.md) needed for the
server's own transport and storage. Add a local `service.pre` hook for
each upstream you intend to contact. For example, this hook permits
the stdio server named `github` and limits calls to `list_issues`.

```js
function pre({ operation, metadata }) {
  if (metadata.server !== "github") return
  if (operation === "mcp.connect" && metadata.transport === "stdio") {
    return { allow: true }
  }
  if (["mcp.discover", "mcp.send", "mcp.receive"].includes(operation)) {
    return { allow: true }
  }
  if (operation === "mcp.call" && metadata.tool === "list_issues") {
    return { allow: true }
  }
}
```

For an HTTP upstream, check `metadata.transport === "http"` and the
exact `metadata.origin` on `mcp.connect`. An SSE upstream uses `"sse"`.
Keep command lines, environment variables and credentials in the trusted
host configuration. The service hook sees the logical server name.
See the [full service inputs](../concepts/mcp-client.md#service-operations)
and [browser OAuth checks](authentication.md#browser-oauth-for-upstream-mcp).

The guest independently needs `mcp_tools` approval. For example, this
entry permits listing only the GitHub catalog and calling one tool.
Add it to the same policy file alongside the service entry.

```json
{
  "mcp_tools": {
    "pre": [{"url":"inline:js:function pre(i) { return {allow: (i.operation === 'list_tools' && i.server_name === 'github') || (i.operation === 'mcp_call_tool' && i.server === 'github' && i.tool === 'list_issues')} }"}]
  }
}
```

A pre hook that returns `true` or nothing abstains. The operation fails
unless a hook returns `{allow: true}` or a configured policy chain permits
the attempt. A veto always stops the operation.

## Connect a stdio server

Use `--mcp-server name=stdio:command:arg1:arg2`. Arguments after the command are separated by `:`.

```bash
mcp-v8 --policies-json policies.json --http-port 8080 \
  --mcp-server github=stdio:npx:-y:@modelcontextprotocol/server-github
```

The process is spawned as a child of mcp-v8 and kept alive for the lifetime of the server.

## Connect an SSE server

Use `--mcp-server name=sse:URL`. mcp-v8 opens an SSE connection to the given endpoint at startup.

```bash
mcp-v8 --policies-json policies.json --http-port 8080 \
  --mcp-server analytics=sse:http://analytics-mcp.internal:9000/sse
```

## Connect multiple servers at once

Repeat `--mcp-server` for each server. Names must be unique.

```bash
mcp-v8 --policies-json policies.json --http-port 8080 \
  --mcp-server github=stdio:npx:-y:@modelcontextprotocol/server-github \
  --mcp-server db=sse:http://db-mcp.internal:9000/sse
```

## Use --mcp-config for richer configuration

`--mcp-config` takes a path to a JSON file. Use this when you need to pass environment variables to a stdio subprocess or when managing many servers.

Create `mcp-servers.json`:

```json
[
  {
    "name": "github",
    "transport": "stdio",
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-github"],
    "env": {
      "GITHUB_TOKEN": "ghp_xxxxxxxxxxxxxxxxxxxx"
    }
  },
  {
    "name": "analytics",
    "transport": "sse",
    "url": "http://analytics-mcp.internal:9000/sse"
  }
]
```

Pass the file to mcp-v8:

```bash
mcp-v8 --policies-json policies.json --http-port 8080 --mcp-config mcp-servers.json
```

`--mcp-server` entries and `--mcp-config` entries are merged at startup; all server names must be unique across both sources.

## Use a bearer token for an HTTP upstream

Set the raw token in the server process environment through your secret
manager. Reference the variable in `--config` using this TOML fragment.

```toml
[[mcp_servers]]
name = "weechat"
transport = "http"
url = "https://chat.example.org/mcp"
auth = { type = "bearer", bearer_env = "WEECHAT_MCP_TOKEN" }
```

The equivalent array for `--mcp-config` or the JSON `mcp_servers` field is

```json
[
  {
    "name": "weechat",
    "transport": "http",
    "url": "https://chat.example.org/mcp",
    "auth": { "type": "bearer", "bearer_env": "WEECHAT_MCP_TOKEN" }
  }
]
```

Use HTTPS or local loopback HTTP. Supply just the token, without the
`Bearer ` prefix. The host reads it at connection and reconnection.
A missing, empty or malformed value fails the connection before the
first request. Restart the service to load a new process environment.
The compact `--mcp-server` syntax has no auth fields.

In addition to the [service operations](../concepts/mcp-client.md#service-operations)
above, grant the host permission to read this variable for this upstream
and attach the credential. For example, include these decisions in your
existing service pre hook.

```js
if (operation === "runtime.environment" && metadata.name === "WEECHAT_MCP_TOKEN") {
  return { allow: true }
}
if (operation === "identity.readCredential" && metadata.server === "weechat" &&
    metadata.origin === "https://chat.example.org" &&
    metadata.reference === "WEECHAT_MCP_TOKEN" && metadata.action === "read") {
  return { allow: true }
}
if (operation === "mcp.attachCredential" && metadata.server === "weechat") {
  return { allow: true }
}
```

The credential identifies the host to the upstream. All permitted callers
share that upstream account. Restrict callers and methods with
`policies.mcp_proxy` and tool calls with `policies.mcp_tools`. With
[event streaming](#stream-events) enabled, the example source qualifies
`message.created` as `weechat__message.created`. Discovery, tool calls
and streams use the same credential. The server removes reserved token
variables from configured stdio upstream environments.

## Control proxy access with hooks

Use `policies.mcp_proxy` in a TOML file passed to `--config`. The same
chain goes under `mcp_proxy` in a standalone `--policies-json` file. It
applies to all sources, including compact `--mcp-server` entries. Choose
one of these alternatives and keep the [host service grants](../concepts/mcp-client.md#service-operations)
for your deployment.

**Allow every proxy request.** This approves every caller, source, method
and surface at the caller gate, including background catalog watches
and anonymous requests where the protocol permits them. Use it only
when every caller should have that access.

```toml
[policies.mcp_proxy]
pre = [{ url = "inline:js:function pre() { return {allow: true} }" }]
```

Peer capabilities, service checks and tool policies still apply. Apps
require a trusted source. Webhooks need configured HTTPS destinations
and a storage key. Deprecated interactions require separate
[compatibility settings](#compatibility-with-roots-and-sampling).

**Disable proxying.** Omit `policies.mcp_proxy` to keep the original
tool and stub behavior. Remove any source `webhooks` and `compatibility`
settings that depend on this chain. To veto all proxy requests while
keeping modern capability negotiation, use this chain.

```toml
[policies.mcp_proxy]
pre = [{ url = "inline:js:function pre() { return {allow: false} }" }]
```

**Limit access to one source and method.** This hook lets a local
stdio client read the README on `east` by its known address,
`east+docs://readme`. It denies listing, other sources and guest JS.

```toml
[policies.mcp_proxy]
pre = [{ url = '''inline:js:function pre(i) {
  return {allow: i.caller?.transport === "stdio" && i.surface === "mcp" &&
                 i.server === "east" && i.method === "resources/read" &&
                 i.uri === "docs://readme"}
}''' }]
```

A pre hook returning bare `true` or nothing abstains. An abstention alone
grants nothing. A veto stops the chain, and any configured policy chain
runs as the final pre hook. The proxy checks [fixed inputs](../concepts/policies.md#mcp_proxy)
and accepts no rewrites or post hooks.

If you used a per-source `proxy` field, move its restrictions into the
hook before removing it. Startup rejects the old field, even an empty
array.

**Exclude one source from a broad grant.** The first hook vetoes every
proxy request for `west` and abstains for all other sources. The second
approves the remaining requests. The host's startup connection, tool
policy and stubs stay independent.

```toml
[policies.mcp_proxy]
pre = [
  { url = 'inline:js:function pre(i) { if (i.server === "west") return {allow: false} }' },
  { url = 'inline:js:function pre() { return {allow: true} }' },
]
```

## Read from two sources through one endpoint

The four local `docs://` resources stay available. Choose a unique alias
matching `[a-z][a-z0-9-]*` for each source. The hook below permits resource
and skill access on two servers from a local stdio client. It checks the
client's transport independently of the source's transport.

```toml
[[mcp_servers]]
name = "east"
transport = "http"
url = "https://east.example/mcp"

[[mcp_servers]]
name = "west"
transport = "stdio"
command = "/opt/west/bin/docs-server"

[policies.mcp_proxy]
pre = [{ url = '''inline:js:function pre(i) {
  const methods = ["resources/list", "resources/read", "skills/list", "skills/get"]
  return {allow: i.caller?.transport === "stdio" && i.surface === "mcp" &&
                 ["east", "west"].includes(i.server) && methods.includes(i.method)}
}''' }]
```

Approve each connection, discovery and transport operation through
`policies.service`. In the service pre hook, approve each `mcp.proxy`
attempt too. The same check runs for each continuation page, even
when the source cursor is the empty string.

```js
if (operation === "mcp.proxy" &&
    ["east", "west"].includes(metadata.server) &&
    ["resources/list", "resources/read", "skills/list", "skills/get"].includes(metadata.method)) {
  return { allow: true }
}
```

Try these requests from a client that supports MCP `2026-07-28`.
The table shows the values in the request parameters. A known address
works immediately. To use Streamable HTTP, replace the local stdio check
with a check for the verified HTTP issuer and subject.

| Method | Client identifier | Destination |
| --- | --- | --- |
| `resources/read` | `docs://readme` | Local README |
| `resources/read` | `east+docs://readme` | East's `docs://readme` |
| `resources/read` | `west+docs://readme` | West's `docs://readme` |
| `skills/get` | `skill://east/review/SKILL.md` | East's `skill://review/SKILL.md` |
| `resources/read` | `skill://west/review/references/checklist.md` | West's checklist |

`resources/list` starts with local docs and visits servers in alias order.
Use each `nextCursor` unchanged with the same method and caller. A cursor
expires after five minutes or a relevant catalog or connection change.
By default, return to the same instance for the next page. With shared
SQLite or DynamoDB metadata, authenticated HTTP clients can move between
replicas configured with the same storage owner, sources and generations.
Grant `storageOpen`, `metadataGet`, `metadataCompareAndSwap` and
`metadataFlush` in the `mcp_proxy` domain. Catalog change notifications also
need `metadataPut` to invalidate outstanding pages. Interactive requests
always resume on their original instance. Anonymous HTTP clients receive
bounded inline listings and cannot resume an interactive request.
A failed page returns an error.
Other sources and the local docs remain directly readable.

`resources/templates/list` uses the same prefix. Expand
`west+wiki://pages/{id}{?lang}` into `west+wiki://pages/a%2Fb?lang=en` before
reading. Add caller grants for template discovery and read access to the
template and expanded URI. The spelling of escapes, opaque paths and schemes
such as `svn+ssh` is preserved. File addresses are passed to the source.

The source must advertise resources and the Skills extension. Grant
`skills/list` and `skills/get` for discovery and lookup, plus
`resources/read` for the skill files.
Listing fetches metadata only. A static manifest is hidden if any file is
inaccessible. A dynamic skill is checked at its entry and on each read.
Directory reads are offered only when all contributing skill sources
support them. Verify file digests before activation. File bytes and script
examples stay intact. A skill on east that mentions `search` needs separate
tool approval for `mcp.callTool("east", "search", args)`. Consider separate
endpoints when sources have different trust requirements.

For prompts, grant `prompts/list` and `prompts/get`.
Use `west__review` to retrieve west's `review` prompt. Embedded resources
and links require read access. Grant
`completion/complete` to complete a prompt or resource template argument.
Pass earlier values in `context.arguments`. The referenced prompt or
template must also be authorized. For use inside `run_js`, see
[the guest API](js-execution.md#read-mcp-content-in-run_js).

## Progress and requests for input

Authorize `notifications/progress` to receive
updates on a native read, prompt or direct tool request with a progress
token. Cancelling a request drops its child request. The proxy limits
ordinary operations to 30 seconds, 32 concurrent requests per manager,
64 KiB of request parameters and 4 MiB per response.

Approve `elicitation/create` on trusted sources
for form or HTTPS URL input. The client must declare the corresponding
mode. Check the named source and any URL before accepting. The host
controls navigation. On MCP `2026-07-28`, send a new request ID with the
same operation, the proxy's `requestState` and just the answers for this
round. Handles are single-use. There are at most ten rounds. For
`run_js`, supply [JavaScript callbacks](js-execution.md#read-mcp-content-in-run_js)
on the individual call to handle input or receive progress.

### Interoperate with initialized peers

Each leg uses its own negotiated protocol. An initialized host answers
callbacks while the original request is running. The proxy converts
modern input rounds into these callbacks and sends the answers to the
source. Both legs must support the requested mode. Forms require MCP
`2025-06-18` or later and URL input requires `2025-11-25` or later.

A legacy source that needs to call back receives a separate connection
for that request. Grant the additional connection and handshake through
the service policy. For stdio this can start an additional process.
When a modern host receives a request for input from this source, send
the retry to the same proxy process within the original 30-second
deadline. The proxy continues the pending source call without repeating
the operation. A timeout releases the connection. When both legs use
modern input rounds, the handle expires after five minutes.

## Follow a remote task

Authorize the [direct tool](../concepts/mcp-client.md#executable-upstream-tools) that starts the task.
Both the source and the calling client must support the Tasks extension.
Use authenticated HTTP or the local stdio client. Grant `tasks/get`,
`tasks/update` and `tasks/cancel` as needed in the caller and service
policies. Each operation rechecks the original tool permission. Grant
`elicitation/create` for tools that need user input.

A `tools/call` response with `resultType` set to `task` contains a
`remote-` handle. Pass it to `tasks/get` at the suggested interval.
Use `tasks/update` for outstanding input keys. After `tasks/cancel`,
continue polling to see whether completion or cancellation won.
A completed tool can report `isError`. If a call's outcome is unknown,
check the source before attempting another invocation. If saving a received
task fails, the error and server log share a reconciliation reference.
This is the BLAKE3 hash of the reserved handle, without its credentials or
tool arguments.

The proxy uses the guarded SQLite or DynamoDB metadata backend in the
`mcp_proxy` domain. With default local storage it creates
`mcp-proxy.sqlite` in the owner's session directory. Grant `storageOpen`,
`metadataGet` and `metadataCompareAndSwap` for that domain. Protect the
database as application data because it holds effective tool arguments and
pending input schemas. Replicas need the same guarded backend and source
configuration. Raft mode does not provide the required consistent reads.
Up to 256 tasks share the store, with retention capped at 24 hours.
Changing the source configuration invalidates its outstanding handles.
Local `run_js` tasks keep their existing lifetime and identifiers.

## Call an upstream tool from JavaScript

Inside a `run_js` execution the `mcp` tool methods are available when servers and an
`mcp_tools` policy, pre-dispatch hook, or authorizing stack are configured. Connecting
a server without that authorization configuration keeps tool calls unavailable to guest JavaScript.

```js
// List tools from one server
const tools = mcp.listTools("github");

// Call a tool
const result = await mcp.callTool("github", "list_issues", {
  owner: "acme",
  repo: "api",
});
// Output also requires a console grant.
console.log(result.content[0].text);
```

## Handle upstream tool errors

`mcp.callTool` throws a `McpToolError` when the upstream tool returns `isError: true`.

```js
try {
  await mcp.callTool("github", "create_issue", {
    owner: "acme",
    repo: "api",
    title: "New bug",
  });
} catch (e) {
  if (e instanceof McpToolError) {
    console.error("upstream tool failed:", e.result);
  } else {
    throw e;
  }
}
```

## Disable stub tools

Stub generation is enabled by default. An operator must also grant
`mcp.listStubs` for the catalog and `mcp.stub` for instructions. To
disable stubs even with these grants, use the following flag.

```bash
mcp-v8 --policies-json policies.json --mcp-server myserver=stdio:mcp-my-server --mcp-stubs false
```

Disabling stubs removes instructional entries. Separately authorized
[direct tools](../concepts/mcp-client.md#executable-upstream-tools) can
still appear in the catalog. Guest code can still call approved tools
through `mcp.callTool`.

## Change the stub prefix

The default stub prefix is `runjs__`, giving names like `runjs__github__create_issue`. To use a different prefix:

```bash
mcp-v8 --policies-json policies.json \
  --mcp-server github=stdio:npx:-y:@modelcontextprotocol/server-github \
  --mcp-stub-prefix "up__"
```

With this setting the stub tool appears as `up__github__create_issue`. The JavaScript `mcp` API is unaffected — always use the original server and tool names there.

## Enable and gate upstream calls with a policy

Add an `mcp_tools` entry to your `--policies-json` config to expose connected
servers to guest JavaScript. The configuration must contain a policy, pre hook,
or authorizing stack layer that runs before dispatch; empty, post-only, and
executor-only configurations cannot authorize a call.
The Rego entrypoint is `data.mcp.tools.allow` and the policy input is:

```json
{
  "operation": "mcp_call_tool",
  "server": "<server-name>",
  "tool": "<tool-name>",
  "arguments": { ... }
}
```

Example policy — allow only read operations on the `github` server:

```rego
package mcp.tools

default allow := false

allow if {
    input.server == "github"
    input.tool in {"list_issues", "get_issue", "list_repos", "get_repo"}
}
```

Save the policy as `mcp-tools.rego`. Replace only the `mcp_tools` entry
of the operator policy file so the service still has its own grants.

```bash
mcp-v8 \
  --mcp-server github=stdio:npx:-y:@modelcontextprotocol/server-github \
  --policies-json "$(jq -c --arg url "file://$PWD/mcp-tools.rego" '.mcp_tools={policies:[{url:$url}]}' policies.json)"
```

See the [policies concepts page](../concepts/policies.md) for the full policy configuration format.

## Discover and poll event types

Use MCP `2026-07-28` over
stdio or authenticated Streamable HTTP. The source must advertise
`io.modelcontextprotocol/events`. This implementation targets the
[beta specification](https://github.com/modelcontextprotocol/ext-events/blob/537c03d0815f422ce2b347651185164d53abbd32/specification/beta/events/events.mdx)
and [schema](https://github.com/modelcontextprotocol/ext-events/blob/537c03d0815f422ce2b347651185164d53abbd32/schema/beta/schema.ts)
at revision `537c03d`.

Grant the host `mcp.proxy` access for `events/list` and `events/poll`,
including continuation requests. The host also needs access to the
`mcp_proxy` metadata store. To allow local clients to discover one event
and poll the west region, add the following rules to the
[example Rego caller policy](https://github.com/r33drichards/mcp-js/blob/main/policies/mcp_proxy.rego).
Load the file under `[policies.mcp_proxy]` with
`policies = [{ url = "file:///etc/mcp/proxy.rego" }]`. Replace any earlier
hook that vetoes these operations.

```rego
allow if {
    local_reader
    input.operation == "events/list"
    not input.name
}

allow if {
    local_reader
    input.operation in {"events/list", "events/poll"}
    input.name == "issue.updated"
    not input.arguments
}

allow if {
    local_reader
    input.operation == "events/poll"
    input.name == "issue.updated"
    input.arguments == {"region": "west"}
}
```

Call `events/list` and follow each `nextCursor` to find the qualified name,
supported delivery modes, subscription arguments and payload schema. A type
is visible only when at least one mode is supported and authorized. For an
event with `poll` delivery, send these parameters to `events/poll`.

```json
{
  "name": "east__issue.updated",
  "arguments": {"region": "west"},
  "cursor": null,
  "maxEvents": 5,
  "maxAgeMs": 60000
}
```

On HTTP send `Mcp-Method: events/poll` and `Mcp-Name: east__issue.updated`.
If the event's input schema annotates `region` with `"x-mcp-header": "Region"`,
also send `Mcp-Param-Region: west`. Omit the name and parameter headers on
`events/list`. The proxy fetches the current descriptor before polling,
checks the arguments and forwards the original name to the source.

An omitted or null cursor starts now. Save the returned `cursor` after
processing each batch, including empty batches. Null means the source
doesn't support replay. When `hasMore` is true you can poll immediately.
Otherwise wait `nextPollMs` milliseconds. A true `truncated` flag signals
a gap. Reconcile with the source if missing updates matter. Deduplicate
replays by subscription and `eventId`. Treat payloads as untrusted data.
Delivery never invokes a script, schedule or tool.

Event positions are encrypted and bound to the caller, source configuration,
type and arguments. Preserve the metadata store across restarts to keep
positions usable. It defaults to `mcp-proxy.sqlite` in the session database
directory. Configured SQLite and DynamoDB stores are supported. Cluster
mode cannot provide the required storage guarantees. The proxy limits
each caller to eight simultaneous Events requests, accepts up to 64 KiB
of parameters, and returns at most 1,024 occurrences and 4 MiB per poll.

## Stream events

Grant the host `mcp.proxy` access for `events/stream`. In the caller
policy above, allow `events/stream` wherever you allowed `events/poll`,
including the check on
the original event name and the check on subscription arguments.

When `events/list` includes `push` in an event's delivery modes, open a
separate `events/stream` request per subscription. Use the same name and
argument headers as for polling and set `Mcp-Method: events/stream` on HTTP.

```json
{
  "name": "east__issue.updated",
  "arguments": {"region": "west"},
  "cursor": null,
  "heartbeatMs": 15000
}
```

Wait for `notifications/events/active` and use its granted `heartbeatMs`.
The subscription ID in each notification matches your request ID. Process
events in order and save the cursor from each processed event or heartbeat.
A new `active` with `truncated: true` reports a gap. A recoverable `error`
leaves the stream open, while `terminated` ends it.

Cancel just that request with `notifications/cancelled` on stdio or close
its HTTP response. The proxy closes a stream if the source misses three
heartbeat intervals or its eight-frame queue overflows. After an interruption,
open a new stream with your last saved cursor to resume.

## Deliver events by webhook

Use authenticated Streamable HTTP with JWKS and a durable SQLite or
DynamoDB metadata store. Add a receiver origin, a list of exact approved
HTTPS destinations and the name of an environment variable holding the
storage key. Configure these values on each source that delivers webhooks.

```toml
[[mcp_servers]]
name = "east"
transport = "http"
url = "https://east.example/mcp"

[mcp_servers.webhooks]
receiver_origin = "https://proxy.example"
destinations = ["https://consumer.example/hooks/issues"]
key_env = "MCP_WEBHOOK_STORAGE_KEY"
```

Generate 32 random bytes once, encode them as standard base64 and install
the value in the named variable on every replica. Keep the key stable
across restarts. Changing it prevents reading the encrypted registrations
and queued deliveries. Keep credentials out of destination URLs, which
are visible to policy. An optional `ca_pem` string adds a trusted CA for
delivery. Domain names must resolve to public unicast addresses. An
operator may explicitly approve a literal IP address. The proxy pins the
resolved addresses for each attempt and follows no redirects.

Route HTTPS POSTs under `/mcp/events/webhooks/` on the receiver origin to
the proxy's HTTP listener. Preserve the original body bytes, Standard
Webhooks headers and `X-MCP-Subscription-Id`. This route authenticates the
producer by signature. The caller uses its normal bearer token on `/mcp`.

1. Allow `events/list`, `events/subscribe`, `events/unsubscribe` and
   `notifications/events/webhook` for the intended caller and source.
   Allow discovery by original event name and authorize the exact
   `input.destination` and `input.arguments` for registration and delivery.
   The host needs `mcp.proxy` approval for each method, the ordinary
   source transport permissions, `mcp.webhookReceive`,
   `mcp.webhookResolve` and `mcp.webhookDeliver`. Grant `storageOpen`,
   `metadataGet`, `metadataScan`, `metadataCompareAndSwap` and
   `metadataFlush` for the `mcp_proxy` domain.
2. Prepare the receiving endpoint before subscribing. Generate a fresh
   signing secret for this subscription with the prefix `whsec_` followed
   by standard base64 of 24–64 random bytes. Verify the signature on the
   raw bytes and reject timestamps outside a five-minute window. For a
   signed `verification` envelope, return a successful JSON response with
   the same `challenge` field. The proxy uses a separate secret and
   receiver with the producer.
3. Send `events/subscribe` using the named request headers described for
   polling, with `Mcp-Method: events/subscribe`. Replace the placeholder
   in these parameters with the consumer's signing secret.

```json
{
  "name": "east__issue.updated",
  "arguments": {"region": "west"},
  "delivery": {
    "mode": "webhook",
    "url": "https://consumer.example/hooks/issues",
    "secret": "whsec_<base64-encoded-random-bytes>"
  },
  "ttlMs": 3600000,
  "cursor": null
}
```

For example, add these rules to `package mcp.proxy` for one verified
HTTP principal. Replace the issuer and subject with the values pinned by
your JWKS configuration. The name-only check permits the client to
discover webhook support. A delivery or registration requires a second
decision with a destination.

```rego
issue_consumer if {
    input.caller.transport == "http"
    input.caller.issuer == "https://identity.example"
    input.caller.subject == "issues"
    input.surface == "mcp"
    input.server == "east"
}

allow if {
    issue_consumer
    input.operation == "events/list"
    not input.name
}

allow if {
    issue_consumer
    input.operation in {"events/list", "events/subscribe"}
    input.name == "issue.updated"
    not input.destination
    not input.arguments
}

allow if {
    issue_consumer
    input.operation in {"events/subscribe", "events/unsubscribe", "notifications/events/webhook"}
    input.name == "issue.updated"
    input.arguments == {"region": "west"}
    input.destination == "https://consumer.example/hooks/issues"
}
```

Refresh with the same caller, URL, name and arguments before
`refreshBefore`. The public ID stays stable. The default lease is one
hour, capped at a day. The proxy renews shorter producer leases. A new
secret on refresh rotates signing keys with five minutes of dual signing.
To stop, send `events/unsubscribe` with the same name and arguments and
only `url` in `delivery`. The proxy stops local delivery before cleaning
up the producer registration.

Acknowledge a delivery with a 2xx response after saving it. Deduplicate
retries by subscription and `webhook-id`. The proxy persists accepted
deliveries in order and keeps the returned cursor behind pending work.
Treat `gap` as a replay gap and `terminated` as final. Check
`deliveryStatus` on refresh. Five consecutive transient failures for one
delivery suspend retries until refresh. Permanent failures are recorded
and that message is abandoned. The proxy accepts up to 64 registrations
per source, 64 queued messages per registration, 256 KiB per body and
340 KiB per stored registration including its queue.

## Watch proxied resources and catalogs

Use `subscriptions/listen` with MCP `2026-07-28`
over stdio or Streamable HTTP. An initialized legacy peer can watch individual
resources with `resources/subscribe` and `resources/unsubscribe`. Grant both
methods for those resource URIs and use a persistent connection.

For each watched URI, the caller policy must allow both `resources/read`
and `subscriptions/listen` on the original identifier. The service policy
must grant `mcp.proxy` for the listen request. Add the following rule
to the [example Rego policy](https://github.com/r33drichards/mcp-js/blob/main/policies/mcp_proxy.rego)
to watch the README on `east`.

```rego
allow if {
    local_reader
    input.operation == "subscriptions/listen"
    input.uri == "docs://readme"
}
```

After granting the same access on `west`, request both copies of the
README by sending `subscriptions/listen` with this `params.notifications`
value.

```json
{
  "resourceSubscriptions": ["east+docs://readme", "west+docs://readme"],
  "resourcesListChanged": true
}
```

Check `notifications/subscriptions/acknowledged` before relying on a watch.
The filter includes only URIs accepted by their owners after authorization.
Every update carries the original listen request ID as its subscription ID
and the qualified URI. Cancelling the request or closing the HTTP response
releases those watches.

The proxy accepts `resourcesListChanged`, `promptsListChanged`,
`toolsListChanged` and `eventsListChanged` only when all contributors to
that catalog can be watched.
Grant `subscriptions/listen` for the requested flag in `input.arguments`
and grant the corresponding list methods. Resource catalogs include
templates and any visible skills. The proxy checks the visible catalog
before notifying so hidden-only changes stay private. Tool changes
refresh the approved tool pages before notifying clients.
To refresh the tool catalog independently of a client subscription,
authorize the [background watch](../concepts/policies.md#mcp_proxy).

For event catalogs, declare `io.modelcontextprotocol/events` in client
capabilities. Grant `events/list` and authorize `subscriptions/listen` with
`input.arguments.eventsListChanged == true`. After
`notifications/events/list_changed`, fetch the visible descriptors again.
An authorized push stream also watches its source's catalog when the
source accepts that filter. Removing a type, dropping push support or
changing its schemas ends the affected stream with
`notifications/events/terminated`.

To watch a remote task, declare `io.modelcontextprotocol/tasks`. Pass the
public task IDs from `tools/call` in `params.notifications.taskIds`. The
caller still needs permission for the tool and `tasks/get`. The listen
policy receives the public ID in `input.arguments.taskId` and the original
tool name in `input.arguments.tool`. Grant the host `tasks/get` and
`subscriptions/listen`. Each `notifications/tasks` update carries the
same public ID and validated task data as a poll. Poll any IDs omitted
from the acknowledgement.

Each listener supports a combined 64 URIs and task IDs across 16 sources.
There are up to 64 listeners per manager and 32 buffered notifications
per child stream. After an interruption, including a source reconnect,
subscribe again and refresh the affected catalog or task state.

### Watches on initialized connections

With a legacy source, one physical watch can serve several listeners
authorized for the same URI on that source connection. The first accepted
listener starts the watch. The last listener to leave triggers
`resources/unsubscribe`. Grant the source methods `resources/subscribe`
and `resources/unsubscribe` in both caller policy and the host's
`mcp.proxy` policy. A rejected URI stays out of the acknowledgement.

An initialized client can subscribe using a qualified URI such as
`east+docs://readme`. The proxy keeps the watch on that authenticated
connection until unsubscribe or disconnect. List-change notifications
use the flags returned by `initialize`. Anonymous HTTP sessions cannot
establish watches or set connection-wide logging levels. On a new connection read the
catalog again and restore the required watches. For new clients, prefer
`subscriptions/listen` and its explicit acknowledgement.

## Compatibility with roots and sampling

Prefer explicit resource URIs or tool arguments for workspace locations,
and a host-managed model integration for generation. For existing clients
that need a deprecated feature, enable each one independently on the
source. Omit any unused switch.

```toml
[[mcp_servers]]
name = "east"
transport = "stdio"
command = "/opt/east/bin/docs-server"
compatibility = ["roots", "sampling"]
```

Grant `mcp.proxy` on the host for the source's `roots/list` or
`sampling/createMessage` operations, including continuations, and authorize
the underlying `resources/read`, `prompts/get` or direct `tools/call`. The
client must explicitly declare the corresponding `roots` or `sampling`
capability. On modern stdio or authenticated Streamable HTTP these
operations travel inside `inputRequests` and `inputResponses` with a
fresh request ID for each round. An initialized client can instead
receive callbacks on its own connection, including on the authenticated
legacy HTTP+SSE adapter. Background tasks, Apps and guest JavaScript
cannot request either capability.

The caller policy receives the outer method and original identifier in
`input.arguments.method` and `input.arguments.target`. The `phase` field
distinguishes offering the capability, approving an input request and
approving a response. For example, to disclose one root during a local
read, add the following rule to the example caller policy.

```rego
allow if {
    local_reader
    input.operation == "roots/list"
    input.arguments.method == "resources/read"
    input.arguments.target == "docs://readme"
    input.arguments.phase in {"offer", "request"}
}

allow if {
    local_reader
    input.operation == "roots/list"
    input.arguments.method == "resources/read"
    input.arguments.target == "docs://readme"
    input.arguments.phase == "response"
    input.uri == "file:///workspace/project"
}
```

The client may return up to 32 roots. Only individually authorized,
canonical local `file:///` URIs reach the source. Root names and metadata
stay private. A root grants no file access. The proxy never caches roots.
When both legs use initialized connections and the host declares
`roots.listChanged`, authorize `notifications/roots/list_changed` in both
policies to forward invalidations during the active call. Notifications
from another connection cannot trigger a refresh.

For sampling, authorize the complete `input.arguments.request` in the
`request` and `response` phases. In the latter, also approve
`input.arguments.result` before any generated text leaves the host. Have
the client ask the user before generation and before sharing the result.
To decline, stop the exchange. The proxy allows one generation per
exchange, one exact model hint, one text block per message, up to eight
messages and a `maxTokens` request of 1 through 2,048. The client enforces
the token limit during generation. Both prompt and answer are capped at
32 KiB. The answer must name the approved model and carry assistant text.
Additional server context, tools and tool calls are rejected.

## Compatibility with protocol logging

MCP has deprecated protocol logging. Prefer host diagnostics for new
integrations. If an existing client depends on log severity, opt in on a
single source.

```toml
[[mcp_servers]]
name = "east"
transport = "http"
url = "https://east.example/mcp"
compatibility = ["logging"]
```

The source must advertise `logging`. Grant `notifications/message` in the caller policy
and as a method of the host's `mcp.proxy` policy. The underlying read, prompt
or direct tool call still needs its own authorization.

On MCP `2026-07-28`, set
`params._meta["io.modelcontextprotocol/logLevel"]` on each request that
needs diagnostics. For example, `"warning"` selects warnings and more
severe messages. An initialized legacy client instead sends
`logging/setLevel` for its own connection. If either endpoint uses legacy
logging, grant `logging/setLevel` separately in both policies.

The proxy opens a dedicated channel for a legacy source or a stdio
source when the request needs diagnostics. It sends `logging/setLevel`
only to an isolated legacy connection. For modern HTTP sources, only
the originating POST can supply log frames. The proxy forwards at most
ten messages per second per request, replaces the payload with
`[redacted]`, and reports the source alias and severity. Subscription
streams and replay requests never supply logs.

## See also

- [Concepts](../concepts/mcp-client.md)
- [Security policies](../concepts/policies.md)
- [MCP tools reference](../reference/mcp-tools.md)
