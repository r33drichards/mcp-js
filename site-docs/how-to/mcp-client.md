# Calling upstream MCP servers

Recipes for connecting upstream MCP servers to mcp-v8 and using them from JavaScript.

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

## Call an upstream tool from JavaScript

Inside a `run_js` execution the global `mcp` object is available when servers and an
`mcp_tools` policy, pre-dispatch hook, or authorizing stack are configured. Connecting
a server without that authorization configuration does not expose it to guest JavaScript.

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

With stubs disabled, upstream tools do not appear in `list_tools` at all; authorized
tools remain callable from JavaScript via `mcp.callTool`.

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

## See also

- [Concepts](../concepts/mcp-client.md)
- [Security policies](../concepts/policies.md)
- [MCP tools reference](../reference/mcp-tools.md)
