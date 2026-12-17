# Connect and forward downstream MCP tools on WASIX

Use the [WASIX package](wasm-server.md) and a trusted Streamable HTTP
server. The host manages authentication, discovery and sessions for
downstream calls. Leave `MCP_JS_FETCH` and `MCP_JS_IMPORTS` unset if
scripts only need access to managed tools.

The examples use the [tutorial's stock service](../tutorials/wasm-server.md#2-start-the-stock-service).
Start it on loopback or substitute an endpoint and tool you control.

## Register a downstream server

From the WASIX package's `wasm/` directory, assign an alias to the full
MCP endpoint and make a working copy of the supplied policy.

```sh
export MCP_JS_SERVERS='[{"name":"east","transport":"http","url":"http://127.0.0.1:18999/mcp"}]'
cp managed.rego stock.rego
```

For a second server, append another object to the JSON array with a
unique alias. Update the Rego rules for each server and tool you want
to permit. The alias is part of the public tool name, so keep it stable
when changing the endpoint.

## Choose who can call the tool

`managed.rego` starts with `default allow := false` and grants both call
paths for `east`'s `search` tool. Pass the **contents** of your policy
as `MCP_JS_POLICY`. Supplying a file path will fail.

| Desired access | Rules to keep in `stock.rego` |
|---|---|
| Scripts and direct MCP clients | Keep all rules for the initial test. |
| Scripts only | Keep `run_js` and `mcp_tools`. Remove both `mcp_proxy` rules. |
| Direct MCP clients only | Keep both `mcp_proxy` rules and the `mcp_tools` rule for `mcp_call_tool`. Remove the guest discovery, `run_js`, `get_execution` and `get_execution_output` grants. `run_js` remains listed but execution is denied. |

Discovery and execution have separate grants. In scripts, `list_servers`
allows `mcp.servers` and `list_tools` on `east` allows `mcp.listTools("east")`
to see that server's catalog. The example policy denies an unscoped
`mcp.listTools()`. Omit discovery grants when scripts already know
the tool name and should have no access to the catalog.

For direct discovery, the host evaluates `mcp_proxy` for `tools/list`
first without a name, then with each original tool name. The sample
uses `object.get(input, "name", "search")` to allow the initial check
and select `search`. Direct execution requires a `tools/call` rule
and the same `mcp_call_tool` grant as a script. Hiding a tool from a
listing alone leaves any execution grants in place.

## Test both paths

Keep all the sample rules for this check. Grant Wasmer outbound access
to the stock service port. Each line between the `RPC` markers is one
message.

```sh
wasmer run --net=ipv4:allow=127.0.0.1:18999/out \
  --env "MCP_JS_SERVERS=$MCP_JS_SERVERS" \
  --env "MCP_JS_POLICY=$(cat stock.rego)" -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/list"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"east__search","arguments":{"q":"tea"}}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const r = await mcp.callTool('east', 'search', {q: 'coffee'}); console.log(r.content[0].text)"}}}
RPC
```

1. Check that `tools/list` includes `east__search` with the input schema
   for `search`.
2. The direct call uses the **qualified** name `east__search`. Expect
   `12` in `result.content[0].text`.
3. The script passes the alias and **original** name separately. Decode
   the first text block as JSON and check that `output` is `"30"`.
   Only this `run_js` call gets a local `execution_id`. You can also send
   this script to [`POST /api/exec`](wasm-server.md#verify-http-access).

## Restrict arguments on both paths

Replace the existing `mcp_call_tool` rule in `stock.rego` with this one.
Adding another `allow` rule would leave the broader grant in effect.

```rego
allow if {
    input.capability == "mcp_tools"
    input.operation == "mcp_call_tool"
    input.server == "east"
    input.tool == "search"
    input.arguments.q == "tea"
}
```

Repeat the test. The direct tea lookup still returns `12` and the
coffee lookup now produces a script error. Change the direct request
to `coffee` to check that it also fails with `-32001`.

To restrict both calls to one user, configure [JWT verification](../reference/wasm-server.md#environment-variables)
and add a condition such as `input.claims.sub == "inventory-reader"`
inside this rule. Apply the same condition to the discovery rules to
restrict catalog visibility. Stdio and shared tokens supply empty claims.

## Connect a deployed server

Set `MCP_JS_SERVERS` on the host with a reachable HTTPS endpoint.
Replace the example domain with your server's domain.

```json
[{"name":"east","transport":"http","url":"https://east.example.org/mcp"}]
```

- If the server requires a token, include a `bearer_token` field without
  the `Bearer ` prefix. Store the whole JSON array in an app secret.
  Avoid passing credentials on the command line or embedding them in
  scripts. The downstream credential is independent of `MCP_JS_TOKEN`.
- Set `MCP_JS_POLICY` to the reviewed source and allow network access
  to that host and port. For local Wasmer with a public test endpoint,
  replace the loopback filter with `--net=dns:allow=east.example.org:443`.
- [Redeploy and authenticate](wasm-server.md#deploy-to-wasmer-edge).
  Send the test messages individually to `POST /mcp` and check both
  permitted and denied arguments.

## Diagnose a missing tool or failed call

| Symptom | What to check |
|---|---|
| No forwarded tools appear | Check the WASIX package, both listing checks, the endpoint, TLS trust and the host network grant. Direct discovery skips unavailable sources. |
| Listing works but the call is denied | Check `mcp_tools` for both paths and `mcp_proxy` for direct calls. Compare the original name and arguments with the [policy inputs](../reference/wasm-server.md#policy-inputs). |
| The downstream tool returned `isError: true` | Direct callers receive the error result. In a script, catch `McpToolError` and inspect `serverName`, `toolName` and `result`. |
| A call timed out or lost its reply | Check the operation's outcome downstream before retrying a write. The host never retries tool calls. |

For budgets and session lifetime, see [how downstream calls work](../concepts/wasm-server.md).
For supported schemas, names and response formats, see the
[managed MCP reference](../reference/wasm-server.md#managed-mcp-tools).
