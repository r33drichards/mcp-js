# Proxy resources, skills and prompts through mcp-js

**Design proposal** · Based on `40f4182` and MCP `2026-07-28`.
The new configuration and APIs below have yet to ship.

Let an MCP client browse and read content from several configured servers
through one mcp-js endpoint. Start with native resources and resource
templates. Skills reuse the read path, and prompts reuse the same routing
when they return resource links. Keep tool execution in `run_js` by default.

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

## Where the code stands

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

### 1. Negotiate capabilities and refresh connections

1. Test a primary SDK upgrade in isolation. [The server](../server/Cargo.toml)
   resolves to `rmcp` 3.5.1 in the root lockfile. [3.9.0 added typed Skills
   support](https://github.com/modelcontextprotocol/rust-sdk/releases/tag/rmcp-v3.9.0).
   Test 3.14.0 first. It includes later manifest and cache fixes and keeps
   the same minimum Rust version. Leave `rmcp_legacy` and the separate
   scheduler workspace alone. Proxying remote files needs no `skills-fs` feature.
2. Parse the per-server `proxy` setting described in step 2, then factor
   the common setup out of the stdio and HTTP connection paths.
   The current client call to `().serve(checked(...))` uses legacy initialization.
   For opted-in sources use `serve_with_lifecycle` with
   `ClientLifecycleMode::Auto` to try `server/discover` and fall back to
   legacy `initialize`. Keep the current startup path for existing
   configurations and disposable execution workers. Test a peer that ignores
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
proxy = ["resources", "skills"]

[policies.mcp_proxy]
policies = [{ url = "file:///etc/mcp/proxy.rego", rule = "data.mcp.proxy.allow" }]
```

- **Exposure.** Default `proxy` to empty. Validate feature names and
  dependencies at startup. Require a pre-dispatch authorizer for new
  surfaces. Keep `--mcp-stubs`, compact `--mcp-server`, local docs and
  existing tool policy behavior unchanged. Use a config wrapper to avoid
  breaking Rust callers that construct `McpServerConfig` directly.
- **Capabilities.** Keep local capabilities. Add a feature only when an
  enabled source advertises it and the proxy implements it for the caller's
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
- **Caller policy.** Check server and method before dispatch, filter individual
  list entries and check every direct lookup again. Include the verified
  caller when available, surface (MCP or JS), server alias, method, original
  URI or name, and relevant arguments. Explicitly distinguish local stdio
  and anonymous HTTP. Use the configured source credentials. Never relay
  caller bearer tokens or treat a session header as authorization. Require
  both caller and service approval before sending a proxied request.
- **Routing.** Use unique, stable aliases matching `[a-z][a-z0-9-]*` for
  opted-in sources. This keeps the alias valid at the start of a scheme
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
  list. Local reads and other sources' direct reads stay available. Map unknown resources
  to `-32602` on modern MCP and unsupported methods to `-32601`.

**Exit test.** List two paginated servers alongside the built-ins. Expand
a template with escaped characters and read text and binary results. On a
fresh connection, round-trip `file:///a%20b`, `memo:insights` and a URI
with a `+` in its original scheme. Deny a known URI and prove the source
received no read. Independently deny service approval for a continuation
page and verify that the proxy sends no request and starts no reconnect.

### 3. Relay the Skills extension

Enable the [beta Skills extension](https://modelcontextprotocol.io/extensions/skills/overview)
for `2026-07-28` clients when a configured source declares both `resources`
and `io.modelcontextprotocol/skills`. Require the operator to enable both.
The Skills switch controls discovery and lookup. The resource policy still
controls file access, including through ordinary resource listings and reads.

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
  paginated `resources/directory/read` for all its directories.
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

## Follow-up work, in priority order

| Feature | Implementation boundary |
| --- | --- |
| JavaScript composition | Add async `mcp.listResources`, `listResourceTemplates`, `readResource`, `listSkills`, `getSkill`, `listPrompts`, `getPrompt` and `complete` with explicit server names and original identifiers. Reuse the router, policy and owning Tokio runtime. Split guest method grants in `McpConfig::for_provider` so read-only configurations expose no tool execution. Preserve request-scoped host tools. |
| Live changes | Use `subscriptions/listen` for list changes and per-URI updates. Start with tool catalog refresh. Acknowledge only authorized, supported filters, translate URIs and subscription IDs, bound queues and clean up on disconnect. Invalidate and resubscribe on reconnect. Handle legacy `resources/subscribe` separately. |
| Progress and elicitation | Correlate progress tokens and cancellation per request. Use `read_resource_once` and `get_prompt_once` to detect `input_required`. Only relay supported interactions. Bind opaque continuation state to the caller, target, arguments and expiry. Never rerun an entire JS program to resume one call. |
| Executable tools and Apps | Make direct execution a separate opt-in. First extract shared tool authorization and preserve `structuredContent`, output schemas, resource links and permitted metadata. Apps also need routed `ui://` resources, `_meta.ui.resourceUri` and working UI tool callbacks. Keep these off instructional stubs. |
| Remote tasks | Keep local `run_js` tasks separate. A forwarded task needs an owner-bound handle mapping to the server and original ID for `tasks/get`, `tasks/update` and `tasks/cancel`, with expiry and recovery. |
| Events | Start with namespaced `events/list` and `events/poll` and source-specific cursors. Streaming and webhook delivery require separate lifecycle and consent work. |

Defer new work on roots, sampling, protocol logging and legacy HTTP+SSE.
The [2026-07-28 changelog](https://modelcontextprotocol.io/specification/2026-07-28/changelog)
marks them deprecated.

## Release checks

Add a recording fixture under `server/tests/fixtures` and a
`mcp_proxy_e2e` suite. Run each exit test over stdio and Streamable HTTP
with both runtime modes. Exercise modern request metadata and HTTP headers,
legacy initialization, denied metadata and reads, reconnects, timeouts,
and cancellation. Assert the exact source methods and arguments received.
With all new flags off, compare tool stubs and the four local docs to the
baseline and check that legacy SSE advertises no new features.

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
[Extension status](https://modelcontextprotocol.io/extensions/overview)
