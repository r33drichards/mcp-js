# Enable fetch and remote imports on WASIX

Use the [WASIX package](wasm-server.md) and a host that supports WASIX
sockets. Choose the smallest grant for each task.

| Task | Setting | Example value |
|---|---|---|
| Read data with `fetch()` | `MCP_JS_FETCH` | `https://api.example.org` |
| Load code with `import` or `import()` | `MCP_JS_IMPORTS` | `https://cdn.example.org` |
| Call a configured MCP tool | [Managed MCP settings](wasix-mcp.md) | Neither origin grant needed |

Each origin list accepts comma-separated origins with an exact scheme,
host and effective port. Omit paths and wildcards. Leave unused settings
unset. The host must also allow connections to each destination.

## Verify the grants locally

In one terminal, serve two test files from an empty directory. Keep this
terminal open during the test.

```sh
files=$(mktemp -d)
printf '%s\n' '{"n":21}' > "$files/value.json"
printf '%s\n' 'export const twice = (n: number) => n * 2' > "$files/twice.ts"
python3 -m http.server 18888 --bind 127.0.0.1 --directory "$files"
```

In a second terminal, enter the extracted WASIX package's `wasm/` directory.
Allow outbound connections only to the local test port. Keep each JSON-RPC
request on one line.

```sh
origin=http://127.0.0.1:18888
wasmer run --net=ipv4:allow=127.0.0.1:18888/out \
  --env "MCP_JS_FETCH=$origin" \
  --env "MCP_JS_IMPORTS=$origin" \
  -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"import { twice } from 'http://127.0.0.1:18888/twice.ts'; const r = await fetch('http://127.0.0.1:18888/value.json'); console.log(twice((await r.json()).n))"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const { twice } = await import('http://127.0.0.1:18888/twice.ts'); console.log(twice(5))"}}}
RPC
```

Read the JSON string in each response's `result.content[0].text`.
The `output` field should be `"42"` for the static import and JSON fetch
and `"10"` for the dynamic import. Each run has its own `execution_id`.

To verify isolation, repeat the command with one `--env` line removed.

| Omitted setting | First request | Second request |
|---|---|---|
| `MCP_JS_FETCH` | `fetch is not defined` | `10` |
| `MCP_JS_IMPORTS` | `Remote module origin denied` | `Remote module origin denied` |

## Allow only specific URLs under a policy

When `MCP_JS_POLICY` is set, the policy must allow `run_js` and each
network operation. The bundled `managed.rego` grants script execution,
history lookups and managed MCP access. To add the two test URLs,
copy it to `network.rego` and append these rules.

```rego
allow if {
    input.capability == "fetch"
    input.method == "GET"
    input.url == "http://127.0.0.1:18888/value.json"
}

allow if {
    input.capability == "module"
    input.url == "http://127.0.0.1:18888/twice.ts"
}
```

Add `--env "MCP_JS_POLICY=$(cat network.rego)"` before `-e stdio` in
the command above. Keep both origin grants. Check that the results are
still `42` and `10`, then press Ctrl+C in the first terminal.

If you send a `FormData` body, also grant `entropy` for
`input.operation == "getRandomValues"` with `input.out_length == 12`.
The serializer needs those bytes to generate the multipart boundary.

## Configure production origins

Use HTTPS. Imported code runs with the caller's permissions, so choose
trusted sources and pin versions. For Wasmer Edge, merge the settings
you need into the `env` section of `app.yaml`, substituting your origins.

```yaml
env:
  MCP_JS_FETCH: "https://api.example.org"
  MCP_JS_IMPORTS: "https://cdn.example.org"
```

Update any policy rules to match your production URLs, confirm the host
allows outbound DNS and sockets, then [redeploy](wasm-server.md).
Check every dependency's origin, including relative imports. Use final
URLs that serve UTF-8 ESM directly. The loader never follows redirects.
See [network behavior](../reference/wasm-server.md#network-behavior)
for `npm:` and `jsr:` resolution and [limits](../reference/wasm-server.md#limits)
for the shared request budget.
