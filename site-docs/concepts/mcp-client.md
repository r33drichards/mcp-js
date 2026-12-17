# Calling upstream MCP servers

For the QuickJS build on Wasmer, see [how the WebAssembly server
calls tools](wasm-server.md#how-a-call-reaches-the-stock-service).

mcp-v8 is simultaneously an MCP server (it exposes `run_js` and related tools to LLM agents) and an MCP client (it connects to other MCP servers and makes their tools callable from JavaScript running inside the V8 isolate).

## mcp-v8 as both server and client

An LLM agent calls mcp-v8's `run_js` tool to execute JavaScript. Inside that JavaScript the code can call `mcp.callTool("server", "tool", args)`, which crosses a process or network boundary to an upstream MCP server and returns the result as a JavaScript value. From the agent's perspective, a single `run_js` invocation can orchestrate arbitrarily complex sequences of upstream MCP tool calls.

```mermaid
graph LR
    A[LLM agent] -->|"MCP: run_js"| B[mcp-v8]
    B -->|V8 isolate| C[JS code]
    C -->|mcp.callTool| D[McpClientManager]
    D -->|MCP stdio| E[Upstream stdio server]
    D -->|MCP SSE| F[Upstream SSE server]
    E -->|tool result| D
    F -->|tool result| D
    D -->|JSON result| C
    C -->|output| B
    B -->|execution result| A
```

## Authorizing proxy requests

Configure `policies.mcp_proxy` once for all upstream sources. The proxy
negotiates modern capabilities with each peer and checks each request
against this hook chain. The same rules apply to compact `--mcp-server`
entries, `--mcp-config` files and structured `mcp_servers` entries.
Use a unique alias matching `[a-z][a-z0-9-]*` for each source.
When local skills and the proxy are both enabled, `host`, `fs` and `agent`
are reserved for local skill URIs. The server lists local skills first,
then upstream skills. A denied or missing local file stays local.

A [proxy hook](../how-to/mcp-client.md#control-proxy-access-with-hooks)
can approve or veto access by source, caller, surface, method and original
identifier. A negotiated capability alone grants no access. The host
separately approves [service operations](#service-operations), including
connections and discovery at startup. Omitting `policies.mcp_proxy`
preserves the original guest tool and stub behavior.

| Operation | Methods to authorize in `mcp_proxy` | Other requirements |
| --- | --- | --- |
| Browse and read resources | `resources/list`, `resources/templates/list`, `resources/read` | Source resources |
| Inspect skills | `skills/list`, `skills/get`, `resources/directory/read` | Skills extension and read access to the files |
| Retrieve prompts | `prompts/list`, `prompts/get` | Read access for linked resources |
| Complete an argument | `completion/complete` | Access to the referenced prompt or template |
| Use guest content methods | Each underlying method on `surface == "js"` | MCP `run_js` with caller context |
| Invoke tools directly | `tools/list`, `tools/call` | `policies.mcp_tools` |
| Follow a task | `tasks/get`, `tasks/update`, `tasks/cancel` | Tasks extension and access to the original tool |
| Watch changes | `subscriptions/listen` or legacy `resources/subscribe` and `resources/unsubscribe` | Access to each watched item or catalog |
| Receive progress or handle input | `notifications/progress` or `elicitation/create` | A live request with the relevant token or input support |
| Display Apps | Tool and resource methods on the required surfaces | Authenticated HTTP, `trusted = true` and `policies.mcp_tools` |
| Discover and consume events | `events/list`, then `events/poll` or `events/stream` | Events extension and the selected delivery mode |
| Deliver webhooks | `events/list`, `events/subscribe`, `events/unsubscribe`, `notifications/events/webhook` | Authenticated HTTP, explicit `webhooks` configuration and approved destinations |

Grant only the methods the client needs. A read by known URI can work
without listing. A list can require additional checks on each returned
item. See the [policy input reference](policies.md#mcp_proxy) for the
fields available at each check.

The per-source `compatibility` array opts into deprecated interactions.
Choose `roots` for file root requests, `sampling` for host-approved model
requests or `logging` for protocol messages. Each method still requires
hook approval and support from both peers. Legacy HTTP+SSE proxying
requires `--sse-proxy` and authentication.

The proxy opens its guarded metadata store when a request or a configured
webhook worker first needs it. Negotiating remote tasks and Events alone
opens no store. The default local store has no role in ordinary catalog
pagination.
A configured shared SQLite or DynamoDB store can hold portable page state
for authenticated HTTP requests. Cluster mode omits durable remote tasks
and Events because their state requires consistent reads. It rejects
webhook configuration at startup.

## Why route upstream calls through JavaScript

By default, an agent invokes upstream tools from JavaScript in `run_js`.
A single execution can combine several calls with `Promise.all`, transform
their outputs and save results in a stateful heap. Each `mcp.callTool`
invocation needs its own `mcp_tools` approval.

## Executable upstream tools

Grant `tools/list` and `tools/call` on the native MCP surface and
authorize the original tool with `mcp_tools` to publish a callable name
such as `east__search`. The caller uses the upstream input schema.
For a deployment serving a single trusted local client, the following
fragment adds one tool. It assumes a host service policy approving that
connection, discovery, transport and the remote tool call.

```toml
[[mcp_servers]]
name = "east"
transport = "http"
url = "https://east.example/mcp"

[policies.mcp_proxy]
policies = [{ url = """inline:rego:package mcp.proxy
import rego.v1
default allow = false
allow if {
    input.caller.transport == "stdio"
    input.server == "east"
    input.surface == "mcp"
    input.method in {"tools/list", "tools/call"}
    object.get(input, "name", "search") == "search"
}""" }]

[policies.mcp_tools]
policies = [{ url = """inline:rego:package mcp.tools
import rego.v1
default allow = false
allow if {
    input.operation == "mcp_call_tool"
    input.server == "east"
    input.tool == "search"
}""" }]
```

The `mcp_tools` policy also governs JS execution. Include only tools that
guest code may invoke. `mcp_proxy` checks both the requested arguments
and any arguments changed by a pre hook. A hook cannot redirect a direct
call to another tool or source. On modern HTTP connections, the proxy
rebuilds schema-directed `MCP-Param-*` headers from the final arguments.
Direct calls use gate mode for middleware
stacks to enforce one physical invocation. Regular post hooks can transform
or reject a completed result. Structured output must match the declared
schema. A connection loss during a call can leave the outcome unknown.
Check the upstream state before repeating a side effect.

The proxy omits ambiguous, invalid and overlong executable names and names
using the default or configured stub prefixes. A model-visible tool can
return content blocks and structured output. Resource links require
separate `resources/read` approval. App-only tools are hidden from the
model, stubs and guest code. UI metadata and private result metadata are
withheld from model clients.

## Isolated Apps endpoints

An authenticated Streamable HTTP listener can expose a trusted source at
`/mcp/apps/east`. Use a separate endpoint per source. A dashboard and its
callbacks keep their original names, such as `ui://dashboard` and `search`,
even if another endpoint serves identically named tools.

```toml
[[mcp_servers]]
name = "east"
transport = "http"
url = "https://east.example/mcp"
trusted = true
```

The host must authenticate through the listener's JWKS policy and declare
`io.modelcontextprotocol/ui` with `mimeTypes = ["text/html;profile=mcp-app"]`
on its MCP `2026-07-28` requests. Bind each sandboxed view to its own
endpoint, keep credentials in the host, verify callback origins, enforce
the view's CSP and permissions, and tear down the view on close. Never
let page code choose a destination or access the host credential. Hosts
that cannot enforce these constraints should use the model-only fallback
without requesting Apps support.

Grant the host `surface == "app"` requests in `policies.mcp_proxy`, checking
the verified issuer, subject and `caller.app_source`. Tool preloading checks
`tools/list` and `tools/call` against the original name without arguments,
plus `resources/read` against the declared UI URI. View discovery and
preloading also run the associated tool's `mcp_tools` pre-dispatch check
with null arguments. A denial or rewrite hides that view. The host can
preload an unlisted page. Before returning HTML, the proxy checks the
requested sandbox settings under `arguments.ui`. Restrict CSP, domain
and permissions there. Only text documents with the exact requested URI
and Apps MIME type are accepted. The proxy requires HTTPS origins for
the UI domain and CSP entries, also accepting WSS connection origins.
Wildcards, credentials and unrecognized privileges fail validation.
Approved UI constraints and HTML pass through unchanged.

A host can load the view before listing tools. Before dispatching the
first app callback, list tools on that view's endpoint so the client can
derive any schema-directed `Mcp-Param-*` headers from the arguments.
Keep the schema and callback client scoped to the same source.

The isolated service exposes app-visible tools and their views. It accepts
original resource reads for linked content, with a separate check on each
URI. Model-only tools, JS execution, remote tasks and interactive input
rounds are unavailable on this endpoint. Calls still need `mcp_tools` and
service approval. Hosts must keep app-only tools and private result metadata
out of model context.

## Apps on the aggregate endpoint

A trusted bridge using `/mcp` can display views for several sources.
Grant the authenticated host separate `surface == "bridge"` and
`surface == "mcp"` access to the associated tool and UI resource.
Use the original source name and URI in both policy checks. The host
must declare the same Apps extension and MIME type on each request.

| Source value | Aggregate host value |
| --- | --- |
| Tool `search` on east | `east__search` |
| `ui://reports/dashboard` on east | `ui://east/reports/dashboard` |
| `ui://reports/dashboard` on west | `ui://west/reports/dashboard` |

The qualified address works in descriptors, resource lists, direct reads,
tool links and embedded resources. An aggregate view can only be loaded
when a model-visible tool declares it. If the host lacks the Apps grant,
the model still receives authorized ordinary tool output, with view links
and private result metadata omitted.

Bind callbacks to the sandbox that actually initiated them. For example,
after opening the east dashboard, the host sends that view's literal
`search` callback to `/mcp/apps/east` under a separate `app` grant.
Derive this destination from the host's view binding. Never trust an alias
supplied by page code. An aggregate URI confers no callback authority.
The proxy leaves bundled HTML and callback names unchanged.

## The stub/proxy model

Upstream tool discovery also uses *stub tools*. When stubs are enabled (the default) and `mcp.listStubs` is approved, mcp-v8 lists stubs for model-visible upstream tools. Each tool needs a nonempty name that is unique on its source and an object input schema. Filtering out ambiguous names and malformed schema fields lets clients validate the rest of the catalog. The stub tool name follows this pattern:

```
{prefix}{server}__{tool}
```

The default prefix is `runjs__`. For a server named `github` and a tool named `create_issue`, the stub name is:

```
runjs__github__create_issue
```

The stub tool carries the same input schema as the upstream tool, but its description is rewritten to include a note that it is a stub and instructions on how to invoke the real tool via `run_js`. Calling a stub directly from the MCP protocol never executes the upstream tool; instead mcp-v8 returns a text response with code the agent can paste into a `run_js` call:

```
This tool is a stub. Execute it from JavaScript via the `run_js` tool, e.g.:

const result = await mcp.callTool("github", "create_issue", { ... });
console.log(JSON.stringify(result));
```

This design serves two purposes:

1. **Discoverability.** Agents can find upstream tools through ordinary `list_tools` enumeration without needing prior knowledge of mcp-v8's architecture.
2. **Enforcement.** Calling a stub always returns instructions, even when a separately named executable tool is available.

Stubs can be disabled entirely with `--mcp-stubs false`. The prefix can be changed with `--mcp-stub-prefix`. Changing the prefix does not affect the JavaScript `mcp` API, which always uses the original server and tool names.

## Service operations

The upstream client evaluates the host's local `service` chain with
`caller` set to `service`, an `operation` and the following fixed `metadata`.
Each attempt needs its own explicit approval. These checks also apply
to the disposable execution worker when it uses MCP over stdio.

| Operation | Metadata | When checked |
| --- | --- | --- |
| `mcp.connect` | `server`, `transport`, network `origin` when applicable | Before spawn or handshake, including reconnection and retries |
| `mcp.discover` | `server`, `method`, `continuation` | Each tool catalog page and discovery or liveness check |
| `mcp.proxy` | `server`, `method`, `continuation`, optional `background` | Each remote proxy attempt, including continuation pages |
| `mcp.call` | `server`, `tool` | Before sending a tool request |
| `mcp.webhookResolve`, `mcp.webhookDeliver` | `server`, `destination` | Resolve and deliver to an approved HTTPS destination, including retries |
| `mcp.webhookReceive` | `server` | Accept a webhook from the source |
| `mcp.send`, `mcp.receive` | `server` | Before each JSON-RPC transport operation |
| `mcp.attachCredential` | `server` | Authenticated HTTP sends |
| `identity.readCredential` | `server`, `origin`, `reference`, `action: "read"` | Approve a [bearer credential reference](../how-to/mcp-client.md#use-a-bearer-token-for-an-http-upstream) before resolving it |
| `runtime.environment` | `name` | Read the named bearer variable at connection or reconnection |
| `mcp.listStubs` | Empty object | Before publishing the catalog |
| `mcp.stub` | `server`, `tool` | Before returning invocation instructions |

For example, a host approving the first page can deny continuation requests
by checking `metadata.continuation`. Even an empty source cursor sets this
flag on the subsequent page. Approving `mcp.discover` enables no proxied
content reads. The `mcp.send` and `mcp.receive` checks still apply.

Direct tool calls need both `mcp.proxy` for `tools/call` and `mcp.call` for
the original tool name. The [background catalog watch](policies.md#mcp_proxy) needs
`mcp_proxy` approval for `subscriptions/listen` and `tools/list` on the
`background` surface. Its service check requests `mcp.proxy` for
`subscriptions/listen` with `continuation: false` and `background: true`.
Refreshes require `mcp.discover` on each `tools/list` page.

Rust callers pass `ServiceIo` to `McpClientManager::connect_with_service`.
Call `RuntimeBootstrap::with_policy_config` before
`with_upstream_mcp_config`. Use `with_upstream_mcp_sources` and
`McpSourceConfig` to set trust, configure webhooks or opt into compatibility.
The legacy `connect` method has no grants. Denied discovery prevents
startup, denied stub requests withhold the catalog or instructions, and
denied reads close the receive path. Mandatory cleanup may close a peer
without exposing additional data. The HTTP library manages pooled sockets
and SSE stream resumption below the JSON-RPC boundary. These checks do
not count individual packets or internal HTTP reconnects.

## Connecting multiple servers

mcp-v8 connects to all configured upstream servers at startup and keeps those connections alive. Each server has a unique logical name (a duplicate name causes a startup error). Once an `mcp_tools` authorization chain is configured, its allowed tools are accessible through the JavaScript global `mcp` object:

```js
mcp.servers           // ["github", "jira", "db"]
mcp.listTools("github")   // tools on the github server
mcp.listTools()           // tools across all servers
```

## Composing MCP servers

Because JavaScript running in the isolate can call multiple upstream servers, mcp-v8 acts as a composable hub:

```js
// Fetch an open GitHub issue and create a matching Jira ticket
const issues = await mcp.callTool("github", "list_issues", { owner: "acme", repo: "api", state: "open" });
const first = JSON.parse(issues.content[0].text)[0];
await mcp.callTool("jira", "create_issue", {
  project: "ACME",
  summary: first.title,
  description: first.body,
});
```

A single `run_js` call from the agent orchestrates two upstream MCP servers, with the JavaScript code handling the data mapping between them.

## Guest operations

The `mcp_tools` chain checks each guest invocation separately. Reading
`mcp.servers` supplies `operation: "list_servers"`. Calling `mcp.listTools`
supplies `operation: "list_tools"` and `server_name`, which is the empty string when
listing all servers. The list post hook sees a JSON string in `output.result`. The
`mcp_call_tool` post hook sees the tool result. These decisions also apply
to host callbacks provided by an embedder.

## Policy and security

The JavaScript tool methods require an `mcp_tools` policy, pre hook, or
authorizing stack. Empty, post-only and executor-only configurations are
rejected. An `mcp_proxy` grant for `surface == "js"` can expose content
methods without exposing `mcp.servers`, `mcp.listTools` or `mcp.callTool`.
Every tool call goes through the `mcp_tools` chain with the following input.

```json
{
  "operation": "mcp_call_tool",
  "server": "<server-name>",
  "tool": "<tool-name>",
  "arguments": { ... }
}
```

If the policy returns `false`, `mcp.callTool` throws a JavaScript error and the upstream server is never contacted. This lets operators enforce per-server and per-tool access control independently of the JavaScript code the agent submits.

## See also

- [How-to guide](../how-to/mcp-client.md)
- [Security policies](../concepts/policies.md)
- [MCP tools reference](../reference/mcp-tools.md)
