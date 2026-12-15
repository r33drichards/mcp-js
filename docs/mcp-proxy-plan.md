# Proxy MCP capabilities through mcp-js

**Design and implementation guide** · Based on `40f4182` and MCP `2026-07-28`.
For the implemented configuration, see [Authorizing proxy requests](../site-docs/concepts/mcp-client.md#authorizing-proxy-requests).

Let an MCP client browse and read content from several configured servers
through one mcp-js endpoint. Start with native resources and resource
templates. Skills reuse the read path, and prompts reuse the same routing
when they return resource links. Policy determines which tools are callable
directly and which are available inside `run_js`.
The [implementation sequence](#implementation-sequence) also covers the
JavaScript API, subscriptions, progress, elicitation, direct tools, Apps,
remote tasks, all three Events delivery modes and legacy compatibility.

## What the first release should do

Connect two servers named `east` and `west`. Both publish `docs://readme` and
the same review skill. A client can read all three READMEs, including the
local one, select either skill, and load its checklist from the correct server.
The client can start with a known URI without first enumerating a catalog.
Listing a skill fetches no file bodies and executes no code.

| Client sees | mcp-js sends to the selected server |
| --- | --- |
| `docs://readme` | Handled locally |
| `east+docs://readme` | `resources/read` to east for `docs://readme` |
| `west+wiki://pages/{id}{?lang}` | Template for west's `wiki://pages/{id}{?lang}` |
| `east+memo:insights` | `resources/read` to east for `memo:insights` |
| `skill://east/review/SKILL.md` | `skills/get` for metadata or `resources/read` for bytes at `skill://review/SKILL.md` on east |
| `skill://west/review/references/checklist.md` | `resources/read` on west for `skill://review/references/checklist.md` |
| `west__review` | `prompts/get` on west for `review`, with the supplied arguments |

## Implementation status

The [two-source guide](../site-docs/how-to/mcp-client.md#read-from-two-sources-through-one-endpoint)
covers the first release. Configuring `policies.mcp_proxy` enables
modern negotiation. Its [hooks](../site-docs/how-to/mcp-client.md#control-proxy-access-with-hooks)
decide each request by source, method, surface and caller when present. The
[recording suite](../server/tests/mcp_proxy_e2e.rs) exercises both service
modes over stdio and Streamable HTTP. Run it from the workspace root with
`cargo test --locked -p server --test mcp_proxy_e2e -- --test-threads=1`.

The [client interoperability suite](../server/tests/README.md#mcp_clients_e2epy)
runs FastMCP, MCP Inspector and MCPorter against the server binary in CI.
It checks how released clients parse the catalog, follow links, verify skill
files, call tools, and follow remote tasks and events.

| Area | Implemented scope |
| --- | --- |
| Steps 1–5 | Capability discovery, qualified resources and templates, skills, prompts, completion and [eight JS methods](../site-docs/how-to/js-execution.md#read-mcp-content-in-run_js). Authenticated HTTP replicas can share encrypted page cursors. |
| Steps 6–7 | Resource watches and catalog changes, per-request progress, cancellation and multi-round input. [JS callbacks](../site-docs/how-to/js-execution.md#read-mcp-content-in-run_js) and initialized peers can participate. Resume interactive requests on the same process. |
| Step 8 | Executable tools and [Apps](../site-docs/concepts/mcp-client.md#isolated-apps-endpoints) on trusted sources. Aggregate views use qualified URIs. Each authenticated callback endpoint is scoped to one source. The host owns sandboxing and view teardown. |
| Step 9 | [Durable remote task handles](../site-docs/how-to/mcp-client.md#follow-a-remote-task), partial input, cancel, polling and task notifications. Replicas require a shared, consistent metadata backend. |
| Step 10 | [Events](../site-docs/how-to/mcp-client.md#discover-and-poll-event-types) discovery, catalog changes, polling, push and [signed webhooks](../site-docs/how-to/mcp-client.md#deliver-events-by-webhook). Webhooks require authenticated HTTP, approved destinations and encrypted storage. |
| Step 11 | Separate compatibility settings for roots, limited sampling, protocol logging and authenticated HTTP+SSE. Initialized connections can make callbacks and own isolated logging and resource subscriptions. |

The [SDK patch](../vendor/rmcp/PATCH.md) carries `taskIds` and
`eventsListChanged` through subscription negotiation on both legs.
The [Apps fixture](../server/tests/fixtures/mcp_app.html) runs in its own
V8 process. Its test host passes serialized messages between that process
and a source-scoped client. Browser rendering and enforcement of CSP and
permissions remain the responsibility of the embedding host.
See [release checks](#release-checks) for the production qualification
matrix, including real host interoperability.

## Starting point at 40f4182

- [McpClientManager](../server/src/engine/mcp_client.rs) connects at startup.
  Each `connect_one` branch and the 20-second liveness probe call
  `discover_tools`, which requests `mcp.discover` approval for each page
  of `tools/list`. A resource-only peer may reject that request.
  Reconnecting swaps the peer but leaves the original tool catalog in place.
- [ServiceIo](../server/src/service_io.rs) checks the host's service policy
  for each connection, send, receive and credential attachment. Stub
  discovery and invocation also require separate service approvals.
- [The tool stubs](../site-docs/concepts/mcp-client.md) advertise schemas.
  Calling `runjs__east__search` returns instructions. The actual call goes
  through `mcp.callTool` and the `mcp_tools` policy and hooks. A native
  resource handler needs its own authorization path.
- [McpService and StatelessMcpService](../server/src/mcp.rs) already expose
  four local resources, tools and `run_js` tasks. Both serve stdio and
  Streamable HTTP. [HTTP creates fresh services](../server/src/main.rs) for
  sessionless requests. [Legacy HTTP+SSE](../server/src/mcp_sse.rs) uses a
  separate SDK and only exposes core tools and local docs.

## Prior art

Two projects cover the most important parts of this design. Perforce shows
how JavaScript tool execution can coexist with native MCP resources. The
agentgateway tests show how to serve identically named skills through one
endpoint. The links below point to implementation evidence or project
documentation reviewed on 2026-12-14.

| Project | Existing behavior | Implication for mcp-js |
| --- | --- | --- |
| [Perforce Agentic Gateway](https://github.com/perforce/perforce-agentic-gateway/blob/7d2cd3def356f3c6f92629a2919fe10edd1f28bb/using-pag.md#L273-L362) | Its guide describes `pag__explore` and `pag__execute` for JavaScript tool calls alongside native resources, prompts, subscriptions and completion. | Keep `run_js` for execution. Use standard MCP methods for content and `alias__name` for prompts. |
| [agentgateway v1.8.0](https://github.com/agentgateway/agentgateway/blob/v1.8.0/crates/agentgateway/src/mcp/mcp_tests.rs#L2828-L2894) | A Rust integration test serves the same skill from two targets. It checks qualified entry and checklist URIs, the digest field, list/get agreement, reads, directories and pagination. [Subscription tests](https://github.com/agentgateway/agentgateway/blob/v1.8.0/crates/agentgateway/src/mcp/mcp_tests.rs#L4426-L4500) split requests by owner and merge accepted URIs. | Model the multi-server fixture on these tests. Also verify the actual checklist bytes against the digest. |
| [FastMCP](https://github.com/PrefectHQ/fastmcp/blob/03327fcf263e2c1d631cacc62d316b0c6cb01e21/tests/server/providers/proxy/test_skills.py#L330-L375) | An [opt-in proxy](https://github.com/PrefectHQ/fastmcp/pull/5788) mounts a skill at `skill://github/review/SKILL.md`. Its tests hide a skill when a file is denied or shadowed by another provider. | Check every static manifest entry against routing and policy before returning metadata. Discovery needs no file reads. |
| [ToolHive vMCP](https://github.com/stacklok/toolhive/blob/84dbc1229ba2f81e830fceb8c77aeabf52d40839/pkg/vmcp/core/core_calls.go#L349-L409) | Completion checks access to the referenced prompt or resource template. Its [direct proxy](https://github.com/stacklok/toolhive/pull/6512) separately authorizes skill metadata and file reads. | Reuse the underlying permission for autocomplete. A successful metadata lookup grants no file access. |
| [Forgemax](https://github.com/postrv/forgemax/blob/83878b19c79d69da2d1f21b785e1b8f4f296ebe1/crates/forge-sandbox/src/ops.rs#L282-L363) | A Rust `deno_core` operation validates the server and URI and charges resource reads against the JavaScript execution budget. | Use the same dispatcher and limits for a future `mcp.readResource(server, uri)`. Reject oversized skill files since truncation breaks digest verification. |
| [MCPProxy](https://github.com/smart-mcp-proxy/mcpproxy-go/pull/1949) | Native Skills are scoped to single-server endpoints. [Three read-only tools](https://github.com/smart-mcp-proxy/mcpproxy-go/pull/1928) expose approved skills to other clients. | Prefer separate endpoints where host approvals depend on server identity. Compatibility tools are an option for hosts without Skills support. |
| [Toolport](https://github.com/btsouth/toolport/pull/1472) | Passing through the Skills declaration caused method-not-found errors. The project removed the declaration while its [full relay](https://github.com/btsouth/toolport/pull/1335) was on hold. | Add discovery tests with a downstream capability enabled and the corresponding local handler disabled. |

**Two design choices follow from these examples.**

- **Resource identifiers.** [agentgateway's mapper](https://github.com/agentgateway/agentgateway/blob/v1.8.0/crates/agentgateway/src/mcp/handler.rs#L160-L215)
  and Perforce prefix ordinary URIs with the source alias and `+`.
  This covers [opaque identifiers](https://github.com/agentgateway/agentgateway/pull/2538)
  and hierarchical URIs with one rule. [My Cool Proxy](https://github.com/karashiiro/my-cool-proxy/blob/46bfe3810988b202a6458868f77597b3874ae1de/docs/design/resource-namespacing.md#L16-L44)
  reports that some clients normalized nested URIs. Its alternative keeps
  original URIs in a per-session table, where the last registration wins on
  collisions. mcp-js needs both copies to work even on a fresh HTTP request.
  Test the prefix in real clients before freezing this public format.
- **Partial manifests.** [agentgateway filters individual files](https://github.com/agentgateway/agentgateway/blob/v1.8.0/crates/agentgateway/src/mcp/handler.rs#L217-L235).
  Adopt FastMCP's whole-skill rule for static manifests. A missing checklist
  can break the instructions even if the entry file itself is readable.
  Test dynamic skills separately because they have no complete file list.

## Implementation sequence

Implement steps 1–10 in order. Each step is a deliverable with its own
exit tests. Step 11 covers deployments that still need deprecated features.
Use the existing `mcp_proxy` hook contract for all modern capabilities.
The host separately approves service operations. Compatibility settings,
trusted Apps and approved webhook destinations remain explicit.

| Step | Deliverable | Enabling conditions |
| --- | --- | --- |
| 1 | [Connection lifecycle](#1-negotiate-capabilities-and-refresh-connections) | Required for every configured source |
| 2 | [Resources and templates](#2-route-and-authorize-resources) | Approve listing, template discovery and reads separately |
| 3 | [Skills](#3-relay-the-skills-extension) | Skills extension, metadata approval and read access to files |
| 4 | [Prompts and completion](#4-add-prompts-and-argument-completion) | Authorize the prompt or template and any completion request |
| 5 | [JavaScript API](#5-expose-resource-skill-and-prompt-operations-to-javascript) | Authorize the underlying methods on `surface == "js"` |
| 6 | [Live changes](#6-forward-catalog-changes-and-resource-updates) | Authorize the subscription and each watched item or catalog |
| 7 | [Progress and elicitation](#7-carry-progress-cancellation-and-requests-for-input) | Authorize `notifications/progress` and `elicitation/create` independently |
| 8 | [Executable tools and Apps](#8-offer-executable-tools-and-mcp-apps) | Proxy and tool approval, with trust and resource access for Apps |
| 9 | [Remote tasks](#9-route-remote-tasks-through-the-existing-task-handlers) | Tasks extension, approved tool and task methods |
| 10 | [Events](#10-implement-events-discovery-polling-push-and-webhooks) | Events extension and approval for each delivery method |
| 11 | [Deprecated features](#11-isolate-compatibility-with-deprecated-features) | Separate compatibility settings for roots, sampling, logging and HTTP+SSE |

**Shared rules.** Track the authenticated subject and tenant independently
from the connection. For local stdio, bind state to the configured local
principal and process where appropriate. Withhold cross-request features
from anonymous HTTP when ownership cannot be established. Recheck policy at
dispatch, resume and delivery. Distinguish a connection generation from a
stable source identity so durable tasks and event cursors survive an ordinary
reconnect but cannot migrate to a different server reusing the same alias.
Store no caller credentials in handles. Make expiry, quotas and cleanup
observable without logging payloads or private identifiers.

### 1. Negotiate capabilities and refresh connections

1. Test a primary SDK upgrade in isolation. [The server](../server/Cargo.toml)
   resolves to `rmcp` 3.5.1 in the root lockfile. [3.9.0 added typed Skills
   support](https://github.com/modelcontextprotocol/rust-sdk/releases/tag/rmcp-v3.9.0).
   Test 3.14.0 first. It includes later manifest and cache fixes and keeps
   the same minimum Rust version. Leave `rmcp_legacy` and the separate
   scheduler workspace alone during this upgrade. Proxying remote files
   needs no `skills-fs` feature.
2. Load the `policies.mcp_proxy` chain described in step 2 before
   connecting sources. Share setup between stdio and HTTP connections.
   When the chain is present, use `serve_with_lifecycle` with
   `ClientLifecycleMode::Auto` to try `server/discover` and fall back to
   legacy `initialize`. Preserve the original behavior when the chain is
   absent and on the private worker connection. Test a peer that ignores
   discovery because the SDK's automatic fallback can add ten seconds.
3. Read the negotiated version and capabilities from `peer_info()`. Only
   fetch tools if declared. Keep an entry for every configured server,
   including those with zero tools. Check transport closure and use a bounded,
   uncached discovery probe for modern peers or a legacy ping where supported.
   Keep the checked transport and per-page approvals. Require service
   approval for each probe. A denial must never trigger recovery traffic.
   Treat protocol errors separately from transport loss.
4. Publish the peer, capabilities, tool snapshot and generation together.
   Keep synchronous reads for `mcp.listTools()` and stubs. Serialize reconnects
   per server, discard late refreshes, and release locks before network I/O.
   Preserve the existing rule against replaying an ambiguous tool call.

**Exit test.** A server with only `resources` connects and survives a probe
without a single `tools/list`. Restarting it with a changed catalog updates
discovery and stubs together.

### 2. Route and authorize resources

Add a shared `mcp_proxy` module backed by the engine's manager. Both primary
handlers delegate to it. Use the existing `mcp_servers` config loader and
[policy bootstrap](../server/src/bootstrap.rs). The following configuration
fragment adds resources and skills for one source to a host with the
necessary [service grants](../site-docs/concepts/mcp-client.md#service-operations).

```toml
[[mcp_servers]]
name = "east"
transport = "http"
url = "https://east.example/mcp"

[policies.mcp_proxy]
pre = [{ url = '''inline:js:function pre(i) {
  const methods = ["resources/list", "resources/read", "skills/list", "skills/get"]
  return {allow: i.surface === "mcp" && i.caller?.transport === "stdio" &&
                 i.server === "east" && methods.includes(i.method)}
}''' }]
```

- **Exposure.** Apply the same hook chain to compact and structured
  entries. A pre hook returning `{allow: true}` approves the request.
  Returning `{allow: false}` vetoes it. An abstention such as bare `true`
  grants nothing by itself. Reject the former per-source `proxy` field,
  including an empty array, so a stale restriction cannot silently
  disappear. Preserve `--mcp-stubs`, local docs and existing tool policies.
  Use a config wrapper to avoid breaking Rust callers that construct
  `McpServerConfig` directly.
- **Capabilities.** Keep local capabilities. Add a feature only when an
  upstream source advertises it and the proxy implements it for the caller's
  protocol. Share a capability builder across both `get_info` implementations.
  Filter the legacy `initialize` response separately from `server/discover`.
  Never merge remote instructions or arbitrary extensions into discovery.
  Rebuild request metadata and HTTP headers for the selected peer using its
  negotiated version and the translated name or URI.
- **Service approvals.** Register a new `mcp.proxy` operation in
  `ServiceIo` for each remote attempt, including continuation pages.
  Supply the configured server, method and continuation flag. Keep the
  existing transport checks. Update the operation inventory, reference and
  denial tests. An existing tool discovery grant alone cannot authorize
  a resource read.
- **Caller policy.** Build a per-request caller context before routing.
  Today `list_resources` and `read_resource` ignore their request context,
  and sessionless header capture happens in `call_tool`. A resource read
  or task poll can be the first operation on a fresh HTTP service. Resolve
  the verified identity there too. Check server and method before dispatch,
  filter individual list entries and check every direct lookup again.
  Include the verified caller when available, surface (`mcp`, `js`, `app`
  or `bridge`), server alias, method, original URI or name, and relevant
  arguments. Distinguish local stdio and anonymous HTTP. Use the
  configured source credentials. Never relay
  caller bearer tokens or treat a session header as authorization. Require
  both caller and service approval before sending a proxied request.
- **Routing.** Use unique, stable aliases matching `[a-z][a-z0-9-]*` for
  upstream sources. This keeps the alias valid at the start of a scheme
  and excludes both `+` and the prompt separator `__`. Reserve local
  `docs://` addresses. Prefix ordinary absolute URIs and templates with
  `<alias>+`. Split only at the first `+` in the scheme so `east+svn+ssh:`
  restores `svn+ssh:`. Preserve the remaining spelling, including RFC 6570
  expressions, queries and escapes. Require a literal scheme on templates.
  Give `skill://` its own mapping below and reserve `ui://` for Apps.
  Reject alternate encodings such as `east+skill://review/SKILL.md`.
  Hide unsupported templates. Route to exactly one configured peer.
  Never dereference remote URIs locally or try other peers on a miss.
- **Results.** Implement `resources/list`, `resources/templates/list` and
  `resources/read`. Rewrite each returned content URI, including multiple
  results, and preserve text, blobs, MIME types, sizes, annotations and safe
  metadata. Reject a result containing unauthorized content. Bound response
  size, time and concurrency. Propagate cancellation to the in-flight request.
  Until interactive requests are supported, omit elicitation capabilities
  and return an explicit error on an unexpected `input_required` response.
- **Pagination.** Emit local docs first, then traverse sources in alias order
  and pages in source order. Wrap each opaque source cursor in a proxy cursor
  bound to the method, caller, source and catalog generation. Store bounded,
  expiring handles outside per-request services. Support empty-string cursors.
  Reject expired or mismatched cursors with `-32602`. Use shared storage or
  authenticated portable cursors for multi-node deployments.
- **Freshness and failures.** Start with the SDK response cache disabled on
  proxy connections. Use `resultType: "complete"`, `ttlMs: 0` and
  `cacheScope: "private"` on modern cacheable responses. Report a failed
  page explicitly so clients can distinguish an outage from the end of a
  list. Local reads and other sources' direct reads stay available. Map
  unknown resources to `-32602` on modern MCP and unsupported methods
  to `-32601`.

**Exit test.** List two paginated servers alongside the built-ins. Expand
a template with escaped characters and read text and binary results. On a
fresh connection, round-trip `file:///a%20b`, `memo:insights` and a URI
with a `+` in its original scheme. Deny a known URI and prove the source
received no read. Independently deny service approval for a continuation
page and verify that the proxy sends no request and starts no reconnect.

### 3. Relay the Skills extension

Enable the [beta Skills extension](https://modelcontextprotocol.io/extensions/skills/overview)
for `2026-07-28` clients when a configured source declares both `resources`
and `io.modelcontextprotocol/skills`. Authorize discovery and lookup with
`skills/list` and `skills/get`. Check access separately for ordinary
resource listings and file reads.

- Implement `skills/list` and `skills/get` with the SDK's `list_skills` and
  `get_skill` handlers. Support direct lookup by URI for unlisted skills.
  Read files lazily through the same `resources/read` path.
  A URI scheme alone never establishes that a resource is a skill.
- Map `skill://` URIs by inserting the alias before the original path.
  Apply one mapping to the entry, every manifest URI and all read results.
  Preserve relative paths, the parent directory name, frontmatter, digests,
  sizes, original bytes and the `"dynamic"` marker. Support other hierarchical
  schemes through the resource mapping. Call `Skill::validate()` before and
  after rewriting. Apply the same metadata permission to list entries and
  direct lookups. If a static file is denied or resolves to a different
  source, hide the whole skill on both paths. Recheck access on each read.
- Leave `directoryRead` off until every exposed skill namespace can support
  paginated `resources/directory/read` for all its directories. Then route
  one directory to its owner, check each immediate child, rewrite returned
  URIs and bind the cursor to the requested directory. Test a nested
  listing, a denied child and a source that drops directory support.
- Keep approval, content verification and activation with the host. A read
  grants no tools and runs no scripts. Document how a skill referring to
  `search` on east maps to `mcp.callTool("east", "search", args)`. Changing
  examples inside `SKILL.md` would invalidate its digest. A host that sees
  only one endpoint may treat all sources as one trust boundary. Separate
  endpoints are the safer deployment for mutually untrusted sources.

**Exit test.** Load two same-name skills, fetch an unlisted skill directly,
verify a checklist against its manifest, and confirm listing triggered zero
file reads. Deny only one server's checklist. Its skill must disappear from
both list and get without fetching any files. The other copy stays available.
Cover a dynamic skill, a malformed manifest and mixed directory support.

### 4. Add prompts and argument completion

Implement `prompts/list` and `prompts/get` with a unique alias prefix.
Preserve arguments, roles and content blocks. Reuse the resource mapper for
links and embedded resources. Withhold a prompt result if an embedded
resource fails policy. Route `completion/complete` by `ref/prompt` or
`ref/resource`, restore the original reference and pass `context.arguments`.
Check the selected source's `completions` capability and require the same
permission as getting the prompt or reading the resource template before
dispatch. Rate-limit requests and preserve ranking, `total` and `hasMore`.

**Exit test.** Two sources export `review`. Get one prompt, complete its
second argument using the first, then open its linked resource. Only the
selected source sees those requests. Deny the reference and verify that
completion sends no request to either server.

### 5. Expose resource, skill and prompt operations to JavaScript

Check each source and method with `policies.mcp_proxy` on the `js` surface.
Require the corresponding source capability and service approvals.
Keep the current synchronous tool catalog and asynchronous `mcp.callTool`
behavior. A host can grant content access without granting tool access.

| Promise API | Successful value |
| --- | --- |
| `mcp.listResources(server, {cursor}?)` | One page of `resources` and an optional `nextCursor` |
| `mcp.listResourceTemplates(server, {cursor}?)` | One page of `resourceTemplates` and an optional `nextCursor` |
| `mcp.readResource(server, uri)` | All `contents` blocks, including text or base64 blobs |
| `mcp.listSkills(server, {cursor}?)` | One page of `skills` and an optional `nextCursor` |
| `mcp.getSkill(server, uri)` | The validated `skill` entry, with no file fetch |
| `mcp.listPrompts(server, {cursor}?)` | One page of `prompts` and an optional `nextCursor` |
| `mcp.getPrompt(server, name, args?)` | The prompt result with its description and ordered messages |
| `mcp.complete(server, ref, argument, context?)` | The `completion` object with values and optional counts |

Use the configured server name and original identifiers throughout the JS
API. For example, a guest can inspect a manifest and read its entry in two
calls. Returning the original URI lets the guest pass it back unchanged.

```js
const skill = await mcp.getSkill("east", "skill://review/SKILL.md")
const { contents } = await mcp.readResource("east", skill.uri)
```

1. Split tool and content grants in `McpConfig::for_provider`. Update both
   [engine paths](../server/src/engine/mod.rs), the extension registration
   and `inject_mcp`. Build the JS object from the permitted methods. Recheck
   grants in Rust even when a saved JS reference outlives its original run.
   Keep `mcp.servers`, `listTools` and `callTool` behind their existing checks.
   Preserve [request-scoped host tools](../server/src/engine/host_tools.rs)
   and their precedence. A host-only provider cannot fall back to a connected
   server on a miss.
2. Register the async ops in [the client](../server/src/engine/mcp_client.rs)
   and [hook inventory](../server/src/engine/hooks/inventory.rs). Validate
   input shape, sizes, availability and capability before I/O. Pass a typed
   request to the same router as native MCP, including caller, execution ID
   and `surface = js`. Keep cursor handles scoped to that caller, method and
   server. Apply the same list filtering and per-file checks.
3. Copy owned arguments out of `OpState` before awaiting. Run peer I/O on
   the manager's Tokio runtime. Count calls, bytes and in-flight work
   against the execution's limits. Cancel pending requests on teardown,
   timeout or isolate disposal. Never snapshot live peers or grants.
4. Return the shapes above. Reject failures with a typed JS error carrying
   a safe code, method and server. Distinguish denial, unsupported method,
   missing content, cancellation and transport failure. Support interaction
   only through the live continuation mechanism in step 7. Update the JS
   reference, type declarations, sandbox help and runnable examples.

**Exit test.** Exercise all eight methods in both runtime modes. Read a
binary block and a checklist, use the second page of each list, and complete
a second argument. With content-only grants, prove that tool calls and raw
unauthorized ops cannot dispatch. Restore a heap with narrower grants and
repeat. Cancel one of two concurrent calls and check that only its peer
request ends. Run a host callback with a same-name connected tool.

### 6. Forward catalog changes and resource updates

1. Add a subscription manager shared by the primary services. Replace the
   empty client handler on proxy connections with one that routes
   notifications by connection generation and request ID. Separate
   background catalog watches from client subscriptions. Check
   `surface == "background"` without a caller for `subscriptions/listen`
   with `arguments.toolsListChanged == true` and for `tools/list`.
   Require both grants and the corresponding service approvals. Fetch
   the approved pages, publish the new catalog atomically, then signal
   clients so an immediate relist sees the change. Coalesce bursts and
   discard old-generation results. Apply the same invalidation rules to
   prompts, resources, templates and dependent skill metadata.
2. Implement `subscriptions/listen` with `toolsListChanged`,
   `promptsListChanged`, `resourcesListChanged` and `resourceSubscriptions`.
   Intersect each filter with the caller's permissions and advertised
   support. Split URI sets by owner, restore original identifiers and open
   bounded child listeners. Await each source's accepted subset. Omit
   rejected URIs. Only promise a global list-change flag when coverage
   includes every visible contributor that can change, using an approved
   refresh loop where needed.
3. **Resolve the SDK ordering constraint first.** In `rmcp` 3.14.0,
   `accepted_subscription_filter` is synchronous and the SDK acknowledges
   before `ServerHandler::listen` runs. Add an async admission step in the
   service adapter or use an SDK release with an equivalent hook. It must
   see the caller, collect child acknowledgements and return the actual
   filter before a single `notifications/subscriptions/acknowledged` is
   written. Buffer early messages within a limit. Extend the typed filter
   for `taskIds` and `eventsListChanged` in steps 9 and 10.
4. Use the outer listen request ID as `io.modelcontextprotocol/subscriptionId`
   on every outgoing message. Translate `notifications/resources/updated`
   URIs and forward only requested, still-authorized changes. Suppress
   list changes that only affect hidden entries. Keep ordered, bounded
   queues per listener. On overflow end the affected stream and require a
   fresh list. Keep other listeners independent.
5. On stdio cancellation, HTTP response-stream disconnect or policy
   revocation, remove the listener, cancel its children and release queues.
   Send a final complete result on graceful server shutdown. On downstream
   reconnect, invalidate affected state, resubscribe with the current
   permissions and refresh catalogs. End the outer stream if the old
   acknowledgement can no longer be honored or updates may have been lost.
6. For a negotiated legacy peer, map `resources/subscribe` and
   `resources/unsubscribe` to per-URI watches. Reference-count only
   equivalent authorized watches on that connection. Convert legacy
   list-change notifications for active listeners. For legacy clients,
   track their own subscriptions per initialized connection and release
   them at disconnect. Do not attach watches to sessionless HTTP requests
   after their response ends.

**Exit test.** One source accepts one of two URIs while a second accepts
both. Check the exact first frame and all three rewritten URIs. Interleave
two listeners with matching child IDs, cancel one, and verify the other
continues. Test a change before acknowledgement, hidden-only changes,
slow readers, a dropped peer, reconnect with reduced grants, and final
legacy unsubscribe. Assert zero orphan watches after shutdown.

### 7. Carry progress, cancellation and requests for input

Check `notifications/progress` and `elicitation/create` independently.
A content read can need input even when direct tool execution is denied.

1. Give each in-flight operation a record containing its authenticated
   caller or local execution scope, transport instance, outer request ID,
   selected source and generation, child ID, deadlines and cancellation
   token. Never key a global map by JSON-RPC ID alone. When the caller
   supplies `_meta.progressToken`, allocate a unique token per child
   request. Map `notifications/progress` back to the original string or
   integer token. Require increasing values, preserve
   optional totals and safe messages, rate-limit delivery and stop at
   completion. For parallel guest calls, expose progress to the owning
   callback or aggregate it monotonically for the outer execution.
2. Translate cancellation independently on each leg. Abort an HTTP
   request stream or send `notifications/cancelled` with its stdio child
   ID. Stop work on client disconnect, execution teardown or deadline.
   Release all mappings on completion or cancellation. Discard late
   results and progress. Enforce an absolute deadline even when progress
   extends the idle timeout. Once a task handle exists, use step 9 for
   cancellation of the underlying work.
3. For the modern protocol, use `read_resource_once`, `get_prompt_once`
   and, in step 8, `call_tool_once`. Match complete, `input_required`
   and supported task responses explicitly. Allow multi-round input only
   for `resources/read`, `prompts/get` and `tools/call`. Derive advertised
   input modes from the host, request and source policy. Reject unexpected
   input on other methods and undeclared modes. Never invent a response.
4. Validate each `inputRequests` entry, preserve its key, and identify the
   requesting source to the host. Support form and URL `elicitation/create`.
   Validate form answers against the requested schema. Keep sensitive
   interactions out of forms. Show the URL and source for user approval,
   let the host handle navigation and relay accept, decline or cancel.
   Accepting a URL only authorizes the interaction. Let the source decide
   on the next round whether it completed.
5. Store the exact downstream `requestState`, including whether it was
   absent, with the outstanding keys, owner, source identity, method,
   effective arguments, expiry and round count. Return an opaque proxy
   handle. Support state-only rounds. On retry, require a new request ID,
   matching operation and current approvals. Atomically claim the handle,
   validate `inputResponses` against the outstanding requests and forward
   only this round's responses. Echo source state only when it was supplied.
   Rotate the handle on another round. Store the record outside the
   request-scoped service so a new HTTP request can resume it. Bound rounds,
   storage and time.
   Reject expired, reused or mismatched handles before I/O.
6. For legacy bidirectional peers, dispatch callbacks only to the live
   parent request on an isolated channel. If a legacy peer must stay open
   across modern retries, pin its pending request to the owning process
   with a deadline. If the transport cannot preserve that association,
   withhold this capability. For JS, suspend the individual Promise via a
   host callback or an input-capable execution task. If no live bridge
   exists, fail explicitly. Never replay a JS program or retry an ambiguous
   side effect to reconstruct state.

**Exit test.** Interleave two callers with identical IDs and progress tokens.
Cover cancellation during a read, progress after completion, a state-only
round, multiple form requests, decline, a URL needing a second round and
an unsupported mode. Change the caller, arguments or grant between rounds
and check zero dispatch. Race two resumes, expire a pinned request and
verify its cleanup. A counter incremented before a suspended JS call must
still equal one afterward.

### 8. Offer executable tools and MCP Apps

**Direct tools.** Authorize `tools/list` and `tools/call` through
`mcp_proxy`. Require the `mcp_tools` chain for execution. Keep the stub
path independent.

1. Share one catalog across `list_tools`, `get_tool`, search and dispatch
   in both services. Expose an executable name such as `east__search`.
   Keep `runjs__east__search` instructional whenever configured. Preserve
   local, HTTP management, host and WASM names. Reject collisions with any
   reserved or configured prefix and invalid or overlong names before
   publication. Recheck the mapping on catalog refresh. Never truncate a
   name or guess a target.
2. Extract the effective tool call and hook handling from
   `op_mcp_call_tool` into a shared Rust dispatcher. Require proxy exposure
   and caller authorization, the existing `mcp_tools` chain and host
   approvals including `mcp.call`. Validate the final name, arguments,
   schema and permissions after pre-hook mutations. Reject a redirected
   invocation outside the approved route. Run post hooks once. Keep JS
   conversion at the boundary so native callers receive the full result.
3. Preserve input and output schemas, titles, descriptions, icons,
   annotations and permitted metadata. Validate structured output against
   its declared schema. Keep text, image, audio, `structuredContent`,
   `isError`, links and embedded resources. Route and authorize every
   resource reference. Rebuild schema-directed HTTP headers from the
   effective arguments. Separate protocol errors from tool error results.
   Honor steps 7 and 9. On an ambiguous disconnect, mark the outcome
   unknown and reconnect only for future calls.

**Apps.** Require a trusted source, separate grants for tool and resource
access, and an authenticated host declaring `io.modelcontextprotocol/ui`
with the matching MIME type. Authorize the isolated `app` surface and the
aggregate `bridge` surface independently.

1. Map `ui://reports/dashboard` to `ui://east/reports/dashboard` and use
   that mapping in tool metadata, listings, links, direct reads and results.
   Normalize the deprecated flat UI key to `_meta.ui.resourceUri`, rejecting
   conflicting values. Support preloading before tool invocation even when
   the resource is unlisted. Check access to its associated tool and UI
   resource. Preserve `text/html;profile=mcp-app`, HTML bytes and approved
   CSP, origin and permissions metadata. Never broaden requested privileges.
2. Respect `_meta.ui.visibility` for both model and app calls, including
   the default when omitted. Keep app-only tools out of model search,
   stubs and JS. Let the host sandbox, initialize and tear down the view.
   Require the host bridge to bind callback origin to the actual view and
   source, translate original names and URIs, and enforce that source's
   grants for `tools/call` and `resources/read`. An alias supplied by app
   code cannot establish origin. Keep private result metadata out of model
   content.
3. Standard hosts may pass an app's literal `search` call with no source
   attribution. Provide a source-scoped endpoint exposing original tool
   names and resources for these hosts. If neither a trusted bridge nor
   an isolated endpoint is available, omit UI metadata and offer the
   authorized model-visible tool's ordinary output. Keep UI references off
   instructional stubs. Never patch bundled HTML to rename callbacks.

**Exit test.** Expose two same-name tools and two identical UI URIs. Check
stub, JS and direct behavior, hook vetoes and mutations, structured errors,
binary output, malformed schema and one physical call on disconnect. In
an Apps host, preload each view, invoke its original callback and read its
linked resource. Verify source isolation, model-only and app-only visibility,
view teardown, denied permissions and fallback in a client without Apps.

### 9. Route remote tasks through the existing task handlers

1. Negotiate `io.modelcontextprotocol/tasks` for eligible `tools/call`
   requests. Require the caller's declaration, an authorized tool call,
   source support and an owner that can be verified on later requests.
   Otherwise omit task support on the source request. A source can choose
   an immediate answer, another input round or a task. Accept all three
   declared shapes. Reject an undeclared task without trying the call again.
   Keep existing local `run_js`, `wait` and JS return behavior.
2. Add a remote task store next to the shared `TaskManager` in
   [transport setup](../server/src/main.rs). Open guarded metadata on
   first use for remote tasks and Events. Route both services'
   `get_task`, `update_task` and `cancel_task` through a common resolver.
   Give remote handles a reserved, disjoint namespace with random IDs.
   Local IDs still go to the local manager. An unrecognized remote ID
   cannot fall through to a local task or another source.
3. Reserve capacity before dispatch. Persist owner, stable source identity,
   original task ID, effective tool and authorization scope, timestamps,
   TTL, poll interval and pending input keys before returning the flat
   `resultType: "task"` response. Bind the mapping to the stable source
   across reconnects. A reassigned alias cannot inherit it. Use shared
   storage across HTTP replicas. If saving a received handle fails, record
   the failure for reconciliation and report an indeterminate outcome.
   Never create the tool call a second time.
4. Require current ownership, underlying tool permission and the method's
   service approval on every operation. Restore the original task ID for
   the source and the proxy ID for all responses and notifications.

   | Method | Required behavior |
   | --- | --- |
   | `tasks/get` | Preserve `working`, `input_required`, `completed`, `failed` and `cancelled`, status messages and times. Validate and rewrite completed tool output as in step 8. A result with `isError: true` is still completed. Preserve the JSON-RPC error on failure. |
   | `tasks/update` | Validate partial `inputResponses` for pending keys using step 7. Ignore unknown or already satisfied keys. Forward accepted answers once and return the empty acknowledgement. Poll for the resulting state. |
   | `tasks/cancel` | Forward cancellation and relay the acknowledgement. Continue to accept the source's authoritative terminal result if it finishes before cancellation takes effect. |

5. Preserve the source's suggested polling interval and compute the exposed
   TTL from creation, bounded by proxy retention. Handle a changing or
   unlimited TTL explicitly. Ignore stale updates after a terminal state,
   purge expired records and distinguish transient outages from expiration.
   Reconcile uncertain updates or cancellation with `tasks/get`. Never
   synthesize a terminal failure for a transport timeout.
6. Support `taskIds` on the step 6 stream. Group authorized IDs by owner,
   map acknowledgements back, and apply the same validation to each
   `notifications/tasks` payload as to a poll. Keep polling available
   without notifications. The stable extension carries results on
   `tasks/get`. Isolate the older experimental `tasks/result` and
   `tasks/list` protocol from this path.

**Exit test.** Use two sources returning the same ID alongside a local task.
Poll from a different HTTP service and restart the proxy between requests.
Check partial inputs, repeated keys, cancel versus complete, a tool error
versus a protocol failure, task notifications, store failure and expiry.
Verify that a second principal, a replacement source and a revoked caller
cannot use the old handle. Count exactly one originating tool call.

### 10. Implement Events discovery, polling, push and webhooks

Pin the [beta Events specification](https://github.com/modelcontextprotocol/ext-events/blob/main/specification/beta/events/events.mdx)
and its schema to the same reviewed revision when implementing. The beta
can change under its existing identifier. Add typed request, result and
notification codecs for the methods below. Use the SDK's custom request
path for one-shot calls where supported. Test long-lived HTTP and stdio
dispatch separately. Expose each delivery mode only when its source, caller and
service requirements are met.

**10a. Discover event types and poll.**

1. Require a modern peer advertising `io.modelcontextprotocol/events`.
   Implement paginated `events/list` with names such as
   `east__issue.updated`. Preserve titles, descriptions, input and payload
   schemas. Intersect each `delivery` list with supported and authorized
   `poll`, `push` and `webhook` modes. Omit types with no remaining mode.
   Use the step 6 `eventsListChanged` filter for
   `notifications/events/list_changed` when supported. Refresh changed
   descriptors and terminate incompatible subscriptions.
2. Resolve one source per `events/poll`. Validate arguments and requested
   mode. For every named Events method validate incoming `Mcp-Name` and
   schema-declared `Mcp-Param-*` headers, then rebuild them with the
   original name and arguments on the HTTP source leg. Keep `events/list`
   free of `Mcp-Name`. Enforce request, batch, payload and caller limits.
3. Keep event positions separate from short-lived catalog page cursors.
   Bind non-null positions to the caller, source identity, type and
   canonical arguments so they survive restart. Treat an omitted or null
   cursor as starting now. Preserve null for sources without replay.
   Pass through `maxAgeMs`, `maxEvents`, `hasMore`, `nextPollMs` and
   `truncated`. Return the batch cursor even on empty polls. Respect
   replay gaps. A client can drain a backlog immediately when `hasMore`
   is true.
4. Validate each occurrence against the chosen descriptor. Rewrite the
   event name and cursor, preserve stable `eventId`, timestamp and data,
   and keep source order within a poll or push subscription. Treat payloads
   as untrusted data. Let clients deduplicate by subscription and event ID.
   Reusing a valid cursor must allow replay after a lost response while
   the source retains that history. Never invoke a tool, script or schedule
   upon delivery.

**10b. Stream events.** Implement `events/stream` as one long-lived request
per subscription. Its traffic is separate from the catalog listener.
Translate `io.modelcontextprotocol/subscriptionId` to the outer request
ID. Under `notifications/events/`, forward `active` first, then `event`,
`heartbeat` and recoverable `error` messages. Preserve the granted
`heartbeatMs`, cursor advances during quiet periods and a new `active`
with `truncated: true` after a gap. Treat `terminated` as final. Send the
completion frame on graceful server closure. On HTTP abort or stdio
cancellation release the child stream immediately. Bound buffering,
detect missed heartbeats and close a stalled stream so the client can
resume with its last delivered cursor.

**10c. Deliver webhooks.** Enable this mode only with authenticated
principals, explicit callback consent, durable state and approved HTTPS
delivery. The proxy must mediate both legs because rewriting an event
changes the signed payload.

1. Implement `events/subscribe` as an idempotent upsert keyed by principal,
   verified callback URL, qualified name and canonical arguments. Derive
   a stable public subscription ID. Verify destination ownership before
   activation and apply the host's outbound policy to every delivery.
   Register a distinct proxy receiver with the source. Keep the two
   registrations, signing materials and IDs separate, protected at rest
   and out of logs. Reserve the route before activation to handle an
   early verification callback.
2. Verify each incoming Standard Webhooks delivery over its original
   bytes and check freshness and message identity. Confirm the source,
   subscription and current authorization. Persist accepted messages
   before acknowledging receipt. Transform the occurrence or control
   envelope and sign the outgoing bytes for the approved destination.
   Keep the outbound delivery ID stable across retries and scope
   deduplication by subscription. Keep the client cursor behind any
   outstanding earlier deliveries.
3. Handle verification, gap and termination envelopes. Retry transient
   failures with bounded backoff, record permanent failures and expose
   `deliveryStatus` on refresh. Support signing key rotation and recover
   the queue after restart. Return the actual `refreshBefore` deadline
   and safe cursor. Renew the source lease for the authorized lifetime.
   Only grant no expiry when explicitly requested and durably supported.
4. Resolve `events/unsubscribe` by the same compound key. Stop local
   delivery immediately, remove the source registration and retry failed
   cleanup separately. On expiry, revocation or removal, stop renewals,
   clear pending work and apply the mode's termination signal. Return
   the specified Events error for invalid input, unavailable mode, missing
   type, forbidden access, exhausted capacity or callback failure.

**Exit test.** Run a deterministic producer and recording HTTPS receiver.
Cover duplicate names and IDs across sources, empty polls, paging,
`hasMore`, gaps, null cursors and restart. Interleave two streams, drop a
heartbeat and cancel only one. Exercise verification, refresh, early
delivery, duplicate and out-of-order callbacks, a failed signature,
rotation, retry, expiry, revocation and unsubscribe. Verify no delivery
after cleanup and no cursor advancement past unacknowledged work.

### 11. Isolate compatibility with deprecated features

The [2026-07-28 changelog](https://modelcontextprotocol.io/specification/2026-07-28/changelog)
marks all four features below deprecated and discourages new adoption.
Keep them out of the default profile. For deployments with existing
clients that require them, implement each adapter behind an independent
compatibility setting. Record the negotiated version on each leg and
document an equivalent migration path. Never restore a removed wire
method on a modern connection.

1. **Roots.** Gate `roots/list` on explicit host and per-source permission.
   For modern requests use step 7's input exchange. For legacy peers,
   correlate the callback to one active client and relay
   `notifications/roots/list_changed` only where negotiated. Filter the
   answer to the approved `file://` roots for that source. A root grants
   no file reads. Clear cached roots on scope changes or disconnect.
   Migrate to explicit tool parameters or resource URIs.
2. **Sampling.** Route `sampling/createMessage` only to the requesting
   caller's consenting host via the corresponding modern input round or
   legacy callback. Check model and token budgets, tool support, nested
   depth and approval of the prompt and result. Omit cross-server context
   and reject unsupported context requests. Do not automatically run tools
   returned by sampling. Prefer a host-managed model integration.
3. **Protocol logging.** On modern requests propagate the allowed
   `io.modelcontextprotocol/logLevel` only for that request. Relay
   `notifications/message` at the requested severity or higher on its
   response stream before completion. Without a requested level send
   nothing. Keep legacy `logging/setLevel` on isolated legacy connections.
   Redact private data, bound the rate and never broadcast logs on
   subscription streams. Prefer host diagnostics or tracing.
4. **HTTP+SSE.** Extend [the legacy adapter](../server/src/mcp_sse.rs)
   separately from Streamable HTTP. Keep `GET /sse` and `POST /message`
   tied to one authorized connection. Convert the supported tool, prompt,
   resource and subscription shapes at the adapter boundary using the same
   router and policies. Return method-not-found for unsupported methods.
   Never advertise modern-only semantics on the older SDK. Cancel pending
   work when the event stream closes. Document moving to `--http-port`.

**Exit test.** Run a modern client and a legacy client concurrently with
each switch off, then on independently. Verify root isolation, sampling
decline and budget exhaustion, per-request log filtering, SSE disconnect
and no stray callback after shutdown. Assert that removed methods, private
messages and connection-local settings never cross into the other client.

## Release checks

Add a recording fixture under `server/tests/fixtures` and a
`mcp_proxy_e2e` suite. Run each exit test over stdio and Streamable HTTP
with both runtime modes. Exercise modern request metadata and HTTP headers,
legacy initialization, denied metadata and reads, reconnects, timeouts,
and cancellation. Assert the exact source methods and arguments received.
With `policies.mcp_proxy` omitted and compatibility settings at their
defaults, compare tool stubs and the four local docs to the baseline
and check that legacy SSE advertises no new features.

For each step, submit the implementation, its policy inventory and examples,
protocol fixtures, regression tests and user documentation together. Include
a disabled, allowed, denied and revoked case. Use a controllable clock for
timeouts and leases, bounded queues for overload tests and a second HTTP
replica for durable handles. Capture request counts and final open handles.
Round-trip at least one real client per advertised extension before enabling
it for production. Exercise Apps in a sandboxed host and webhooks against
an isolated test receiver. Verify that revoking permission stops new work,
closes its active streams and cleans up registrations or retained state.

Keep [stub and no-replay tests](../server/tests/mcp_stub_e2e.rs),
[sessionless HTTP](../server/tests/sessionless_http_e2e.rs),
[OAuth](../server/tests/mcp_oauth_browser_e2e.rs) and
[local tasks](../server/tests/tasks_e2e.rs) green. Update the
[client guide](../site-docs/how-to/mcp-client.md) and policy examples as
each feature ships.

## Protocol references

[Discovery](https://modelcontextprotocol.io/specification/2026-07-28/server/discover) ·
[Resources](https://modelcontextprotocol.io/specification/2026-07-28/server/resources) ·
[Skills specification](https://github.com/modelcontextprotocol/ext-skills/blob/main/specification/beta/skills.mdx) ·
[Prompts](https://modelcontextprotocol.io/specification/2026-07-28/server/prompts) ·
[Completion](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/completion) ·
[Pagination](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/pagination) ·
[Caching](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/caching) ·
[Subscriptions](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions) ·
[Multi round-trip requests](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr) ·
[Progress](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/progress) ·
[Cancellation](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/cancellation) ·
[Elicitation](https://modelcontextprotocol.io/specification/2026-07-28/client/elicitation) ·
[Apps specification](https://github.com/modelcontextprotocol/ext-apps/blob/main/specification/2026-01-26/apps.mdx) ·
[Tasks lifecycle](https://modelcontextprotocol.io/extensions/tasks/overview) ·
[Tasks schema](https://github.com/modelcontextprotocol/ext-tasks/blob/main/schema/2026-07-28/schema.ts) ·
[Events schema](https://github.com/modelcontextprotocol/ext-events/blob/main/schema/beta/schema.ts) ·
[Roots](https://modelcontextprotocol.io/specification/2026-07-28/client/roots) ·
[Sampling](https://modelcontextprotocol.io/specification/2026-07-28/client/sampling) ·
[Logging](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging) ·
[Extension status](https://modelcontextprotocol.io/extensions/overview)
