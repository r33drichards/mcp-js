# Security policies (OPA/Rego)

Policies are written in [Rego](https://www.openpolicyagent.org/docs/latest/policy-language/) and are evaluated before each capability call. This guide shows focused recipes for common gating tasks. See [Concepts: Security policies](../concepts/policies.md) for the evaluation model and the input documents each capability receives.

> Policies are implemented as [hooks](../concepts/hooks.md) — pre hooks that only gate. When a recipe needs to *rewrite* a request, observe operations (audit logging), or inspect outputs, write a hook instead: the same Rego (or JavaScript) vocabulary, configured under `pre`/`post` alongside `policies`.

## Start a local server

Review the repository’s `policies/service.rego` before installing it as
`/etc/mcp/service.rego`. This development profile permits local runtime
storage, worker processes, stdio and IPv4 loopback listeners. A production
policy should limit operations to the transport and stores in use. Keep
credentials, approved directories and policy files under operator control.

```bash
mcp-v8 --heap-store none --http-port 3000 --bind-host 127.0.0.1 \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]}}'
```

This configuration permits pure guest computation. `console.log(42)`
will fail. Add `"console":{"pre":[{"url":"inline:js:function pre(i) { return {allow:i.level===0} }"}]}`
beside `service` for log output. The remaining examples show guest categories.
Retain the service entry in each server configuration and review the
[service inventory](../concepts/policies.md#service-operations) for additional
grants such as upstream MCP or OAuth. An embedded engine with no persistence
or external integrations can omit the service entry.

## Gate network access by host and method

Write a `fetch.rego` that restricts to GET-only on a specific host:

```rego
package mcp.fetch

default allow = false

allow if {
    input.method == "GET"
    input.url_parsed.host == "api.example.com"
}
```

Enable it:

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port 3000 \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"fetch":{"policies":[{"url":"file:///etc/mcp/fetch.rego"}]}}'
```

To allow a set of hosts, use a Rego set:

```rego
package mcp.fetch

default allow = false

allowed_hosts := {"api.example.com", "cdn.example.com"}

allow if {
    allowed_hosts[input.url_parsed.host]
    input.method == "GET"
}
```

To allow wildcard subdomains (e.g., `*.example.com`):

```rego
allow if {
    endswith(input.url_parsed.host, ".example.com")
}
```

## Gate filesystem access by path prefix

Write a `filesystem.rego` that restricts reads and writes to a specific directory:

```rego
package mcp.filesystem

default allow = false

# Operations with no destination (readFile, writeFile, mkdir, etc.)
allow if {
    startswith(input.path, "/data/workspace/")
    not input.destination
}

# For operations with a destination (rename, copyFile), check both paths.
allow if {
    startswith(input.path, "/data/workspace/")
    startswith(input.destination, "/data/workspace/")
}
```

Enable it:

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port 3000 \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"filesystem":{"policies":[{"url":"file:///etc/mcp/filesystem.rego"}]}}'
```

The `input.operation` field carries the exact operation name (`readFile`, `writeFile`, `mkdir`, `rm`, `rename`, `copyFile`, `appendFile`, `stat`, `exists`, `readdir`). Gate specific operations by checking it:

```rego
# Allow reads everywhere but restrict writes.
allow if {
    input.operation == "readFile"
    startswith(input.path, "/data/")
}

allow if {
    input.operation == "writeFile"
    startswith(input.path, "/data/workspace/")
}
```

## Gate subprocess execution by command

Write a `subprocess.rego` that allows only specific commands:

```rego
package mcp.subprocess

default allow = false

# Deno.Command: allow echo and cat.
allowed_commands := {"echo", "cat"}

allow if {
    input.operation == "command_output"
    allowed_commands[input.command]
}

# child_process.exec: allow commands starting with "echo" or "cat".
allowed_exec_patterns := {"echo", "cat"}

allow if {
    input.operation == "exec"
    some pattern in allowed_exec_patterns
    startswith(input.args[1], pattern)
}
```

Enable it:

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port 3000 \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"subprocess":{"policies":[{"url":"file:///etc/mcp/subprocess.rego"}]}}'
```

The `input.operation` field is `"command_output"` for `Deno.Command`, and `"exec"` for `child_process.exec`. For `exec`, `input.args[1]` is the shell command string.

To allow all subprocess calls only within a specific working directory:

```rego
allow if {
    input.cwd != null
    startswith(input.cwd, "/tmp/sandbox/")
}
```

## Gate ES module imports

Enable external module imports and gate them by package:

```rego
package mcp.modules

default allow = false

# Allow specific npm packages via esm.sh.
allowed_npm := {"lodash-es", "uuid"}

allow if {
    input.specifier_type == "npm"
    input.url_parsed.host == "esm.sh"
    some pkg in allowed_npm
    startswith(input.url_parsed.path, sprintf("/%s", [pkg]))
}

# Allow any URL from trusted CDN hosts.
trusted_hosts := {"cdn.jsdelivr.net", "unpkg.com"}

allow if {
    input.specifier_type == "url"
    trusted_hosts[input.url_parsed.host]
}
```

Enable both flags — `--allow-external-modules` unlocks the import mechanism, and the `modules` policy gates individual imports:

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port 3000 \
  --allow-external-modules \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"modules":{"policies":[{"url":"file:///etc/mcp/modules.rego"}]}}'
```

The `input.specifier_type` is `"npm"` for `npm:` imports resolved via esm.sh, `"jsr"` for `jsr:` imports, and `"url"` for direct URL imports.

## Gate upstream MCP tool calls

Write a `mcp_tools.rego` that allows specific server/tool combinations:

```rego
package mcp.tools

default allow = false

# Allow all tools on the "math" server.
allow if {
    input.server == "math"
}

# Allow only the "query" tool on the "db" server.
allow if {
    input.server == "db"
    input.tool == "query"
}
```

Enable it (requires `--mcp-server` to be configured first):

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port 3000 \
  --mcp-server math=stdio:math-server \
  --mcp-server db=stdio:db-server \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"mcp_tools":{"policies":[{"url":"file:///etc/mcp/mcp_tools.rego"}]}}'
```

The `input.arguments` field contains the tool call arguments as a JSON object (or null if no arguments were provided). Inspect argument values to enforce fine-grained access:

```rego
allow if {
    input.server == "db"
    input.tool == "query"
    input.arguments.database == "readonly_db"
}
```

## Use a remote OPA server instead of a local Rego file

Point the policy URL at a running [OPA](https://www.openpolicyagent.org/) server using `http://` or `https://`:

```json
{
  "evaluator": {"url":"file:///etc/mcp/evaluator.rego"},
  "fetch": {
    "policies": [{
      "url": "http://opa.internal:8181",
      "policy_path": "mcp/fetch"
    }]
  }
}
```

The local `evaluator.rego` must approve every POST, including retries.

```rego
package mcp.evaluator
default allow = false
allow if {
    input.method == "POST"
    input.url == "http://opa.internal:8181/v1/data/mcp/fetch"
}
```

The server posts the input document to `POST /v1/data/{policy_path}` and reads `result.allow`. The default `policy_path` is `mcp/<category>` (for example `mcp/fetch`). Override it with `"policy_path"` when your OPA policy lives at a different path.

The OPA server must expose the standard OPA REST API. Start one with:

```bash
opa run --server --addr :8181 fetch.rego
```

## Load a Rego file via file URL

Use a `file://` URL with an absolute path:

```json
{
  "fetch": {
    "policies": [{"url": "file:///etc/mcp/fetch.rego"}]
  }
}
```

Override the default rule name with `"rule"` if your package path differs:

```json
{
  "fetch": {
    "policies": [{
      "url": "file:///etc/mcp/fetch.rego",
      "rule": "data.custom.pkg.allow"
    }]
  }
}
```

## Load a directory of Rego files

Point the `file://` URL at a directory and all `.rego` files in it are loaded into one regorus engine instance. Files are loaded in alphabetical order:

```json
{
  "fetch": {
    "policies": [{"url": "file:///etc/mcp/policies/"}]
  }
}
```

This lets you split a policy into multiple files (e.g., a base file with a default deny and one file per allowed domain).

## Chain multiple policies with `any` mode

By default, all policies in the list must allow (`mode: "all"`). Use `mode: "any"` to allow the call if at least one policy permits it:

```json
{
  "evaluator": {"url":"file:///etc/mcp/evaluator.rego"},
  "fetch": {
    "mode": "any",
    "policies": [
      {"url": "file:///etc/mcp/fetch-org.rego"},
      {"url": "http://opa.internal:8181", "policy_path": "mcp/fetch"}
    ]
  }
}
```

Mix local and remote evaluators in the same chain. For example, use a fast local allowlist as the first entry and a remote OPA as the authoritative fallback.

## See also

- [Concepts: Security policies](../concepts/policies.md)
- [How-to: Network access with fetch](../how-to/fetch.md)
- [How-to: Filesystem access](../how-to/filesystem.md)
- [How-to: Subprocess execution](../how-to/subprocess.md)
- [How-to: ES module imports](../how-to/module-imports.md)
- [How-to: Calling upstream MCP servers](../how-to/mcp-client.md)

## Observer migration

Before this change, `{"filesystem":{"pre":[{"url":"file:///etc/observe.js"}]}}`
could run with an observer returning true. It now denies. A policy-only
replacement is `{"filesystem":{"policies":[{"url":"file:///etc/files.rego"}]}}`.
Use the same JSON with the server's `--policies-json` or the embedded
`EngineConfig.policies_json` field. For a single permitted file use this rule.

```rego
package mcp.filesystem
default allow = false
allow if { input.operation == "writeFile"; input.path == "/tmp/report.txt" }
```

To audit writes, add the observer back with its own restricted authority.

```json
{
  "filesystem": {
    "pre": [{"url":"file:///etc/audit_fs_hooks.js","capabilities":["fs"]}],
    "policies": [{"url":"file:///etc/files.rego"}]
  },
  "hook_filesystem": {"policies":[{"url":"file:///etc/audit.rego"}]}
}
```

Install the shipped `policies/audit_fs_hooks.js` and use this for `audit.rego`.
The hook runs before the final decision, so the log records attempts.

```rego
package mcp.hook_filesystem
default allow = false
allow if {
    input.operation == "appendFile"
    input.path == "/var/log/mcp-js/fs-audit.log"
}
```

For remote evaluation configure a separate `evaluator` source using
`file://` or `inline:rego:` followed by the Rego source. Its default rule is `data.mcp.evaluator.allow`. Restrict it
to the intended POST URL. Each transport retry needs approval again.
