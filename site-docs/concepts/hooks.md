# Hooks: the programmable effect boundary

JavaScript inside the sandbox has no host access of its own. Every effect it can cause — a `fetch()`, an `fs.writeFile`, a subprocess, a module import, an upstream MCP tool call — crosses the isolate boundary through exactly one place: an **operation**. Hooks make that crossing programmable.

For each operation category, an ordered **hook chain** runs around execution:

- **Pre hooks** see the operation's input and may observe, approve, deny or rewrite it.
- **Post hooks** see the input and the output and may **deny** the result or **rewrite** the output.

Policies — the allow/deny gates documented in [Security policies](policies.md) — are not a separate mechanism. Internally a policy chain *is* a pre hook: it is appended as the **last** pre hook, so it always evaluates the effective (post-mutation) input. The `policies` config key is the compatibility spelling of a gate-only hook, and the long-term direction is for hooks to be the primary vocabulary.

```mermaid
flowchart LR
    G[guest JS<br/>fetch / fs / exec / …] --> P1[pre hook 1]
    P1 --> P2[pre hook 2]
    P2 --> POL[policy<br/>final pre hook]
    POL --> A{Explicit approval?}
    A -- no --> D
    A -- yes --> X[execute<br/>effective input]
    X --> Q1[post hook 1]
    Q1 --> Q2[post hook 2]
    Q2 --> R[result back to guest]
    P1 -. deny .-> D[JS error]
    P2 -. deny .-> D
    POL -. deny .-> D
    Q1 -. deny .-> D
    Q2 -. deny .-> D
```

Each attempt starts without approval. Pre hooks run once in declaration order.
A veto, malformed result, exception or timeout stops the chain immediately.
A post hook cannot grant access. An observer-only fetch fails with
`fetch denied because no pre-hook approved the operation` before dispatch.

For example, these four functions can be registered as successive pre hooks.

```js
function observe(input) { return true }
function first(input) { if (input.operation === "fetch") return { input: { ...input, method: "GET" } } }
function check(input) {
  const expected = input.operation === "fetch" ? "GET" : "HEAD"
  return { allow: input.method === expected && input.url_parsed.host === "example.org" }
}
function last(input) { if (input.operation === "fetch") return { input: { ...input, method: "HEAD" } } }
```

For a request to `example.org`, the executor receives HEAD. Each subsequent transport step checks the effective method and host again. Approval survives the last rewrite. The host owns
the composition of trusted hooks. Put destination checks last if they must
see the final destination. A configured policy chain always runs last.

## Configuration

Hooks are configured per operation in `--policies-json`, alongside (or instead of) `policies`:

```json
{
  "fetch": {
    "policies": [{"url": "file:///etc/policies/fetch.rego"}],
    "pre":      [{"url": "file:///etc/policies/fetch_hooks.js"},
                 {"url": "file:///etc/policies/fetch_hooks.rego"}],
    "post":     [{"url": "http://opa:8181", "policy_path": "mcp/fetch/post"}]
  },
  "evaluator": {"url":"file:///etc/policies/evaluator.rego"},
  "hook_filesystem": {"policies":[{"url":"file:///etc/policies/audit.rego"}]},
  "filesystem": {
    "policies":[{"url":"file:///etc/policies/filesystem.rego"}],
    "pre": [{"url": "file:///etc/policies/audit_fs_hooks.js",
             "capabilities": ["fs"]}]
  }
}
```

Each hook source is:

| Field | Meaning |
|---|---|
| `url` | `file://*.js` → JavaScript hook; `file://*.cedar` → Cedar policy set; other `file://` → Rego (regorus) file or directory; `http(s)://` → OPA-style REST endpoint |
| `rule` | Rego: the eval rule (default derives from the operation's policy rule, `.allow` → `.pre`/`.post`). JS: the global function name (default `pre`/`post`) |
| `policy_path` | Remote: the REST data path (default: the operation's policy path + `/pre` or `/post`, e.g. `mcp/fetch/pre`; note `mcp_tools` → `mcp/tools/pre`) |
| `timeout_ms` | JS: per-call bound, default 5000; expiry terminates the script and fails the operation closed |
| `capabilities` | JS: guest APIs granted to the hook isolate (`"fs"`, `"fetch"`) — see [Hook capabilities](#hook-capabilities) |

## The hook contract

Rego, JavaScript, and remote hooks can return these results:

| Result | Meaning |
|---|---|
| *nothing* (undefined Rego rule, JS `undefined`, absent remote result) | Abstain without granting permission |
| bare `true` / `false` | Abstain / veto |
| `{"allow": bool, "reason": "...", "input"\|"output": {...}}` | Explicit true approves, false vetoes. A replacement alone abstains. |
| `{"allow": true, "trust_origin": {...}}` | Only for [`identity.trustOrigin`](../how-to/authentication.md#oauth-endpoint-origins). The object must match the complete service metadata. |

Abstention is what makes partial hooks compose: a hook only speaks when its condition matches, and silence costs nothing. Denials surface in the guest as thrown errors carrying the reason — `denied by pre hook (credentials in query string)` — and the first denial short-circuits the rest of the chain.

Pre hooks receive the operation's input document. For fetch it contains `{url, method, headers, url_parsed}`. For filesystem operations it contains `{operation, path, destination, …}`. Post hooks receive the input and the operation output. Rego reads `input.input` and `input.output`. JS gets two arguments. For fetch, the post hook's input includes pre-hook rewrites and caller-supplied headers as they stood before native credential injection.

The same rewrite in Rego and JavaScript:

```rego
package mcp.fetch

pre := {"input": object.union(input, {"url": u})} if {
    startswith(input.url, "http://")
    u := concat("", ["https://", substring(input.url, 7, -1)])
}
```

```js
function pre(input) {
    if (input.url.startsWith("http://")) {
        return { input: { ...input, url: "https://" + input.url.slice(7) } };
    }
}
```

## Cedar hooks

Use a local `.cedar` file as a pre hook, post hook, or gate in a stack. Cedar uses its standard authorization semantics. A matching `permit` is required, any matching `forbid` takes precedence, and evaluation errors fail the operation. Cedar hooks only make allow/deny decisions. The hook source takes just the `url` field.

The shipped `policies/fetch_hooks.cedar` requires HTTPS before fetch runs and withholds responses carrying an `x-internal-trace` header. To upgrade HTTP requests before enforcing HTTPS, place the Rego or JavaScript rewrite first in the pre-hook chain.

```json
{
  "fetch": {
    "pre":  [{"url": "file:///etc/policies/fetch_hooks.cedar"}],
    "post": [{"url": "file:///etc/policies/fetch_hooks.cedar"}]
  }
}
```

### Cedar request context

Every request uses `HookPrincipal::"sandbox"`, a fixed principal for sandbox operations. Caller and session identity are outside the principal model. On operations that supply `mcp_headers`, policies can inspect those headers as input fields. The resource is `HookResource::"<operation>"`. The action is `Action::"pre"` for pre hooks and stack gates, and `Action::"post"` for post hooks.

Cedar reads the same effective operation document that Rego sees, under `context.input`. Post hooks also receive the current result under `context.output`.

| Operation | Input fields | Post-hook output |
|---|---|---|
| `fetch` | `operation`, `url`, `method`, `headers`, `url_parsed` (`scheme`, `host`, `port`, `path`, `query`) | `status`, `statusText`, `url`, `headers`, base64 `body`, `bodyEncoding`, `redirected` |
| `subprocess` | `operation`, `command`, `args`, `stdin`, optional `cwd` and `env` | `code`, `stdout`, `stderr` |
| `mcp_tools` | `operation`, `server`, `tool`, `arguments` | MCP tool result |
| [`mcp_proxy`](policies.md#mcp_proxy) | `surface`, `operation`, `method`, `server`, `caller` except for background watches, optional `uri`, `name`, `arguments` and webhook `destination` | — |
| `filesystem` | `operation`, `path`, optional `destination`, `recursive`, `encoding`, `mcp_headers` | — |
| `run_js_file` | `operation`, `path`, optional `mcp_headers` | — |
| `websocket` | `operation`, `url`, `protocols`, `headers`, `url_parsed` | — |
| `http2` | Connect uses `operation`, `url`, `url_parsed`. Requests use `operation`, `scheme`, `authority`, `method`, `path`, `headers` | — |
| `modules` | `specifier`, `specifier_type`, `resolved_url`, `url_parsed` | — |
| `fs_snapshot` | `op`, `label`, `ca_id` | — |

Fetch response `headers` is a record keyed by lowercase header names. Cedar record lookups are case-sensitive, so use `context.output.headers has "x-internal-trace"` to match that header. The response body stays encoded even for JSON responses.

JSON objects become Cedar records, arrays become unordered sets, and `null` becomes `Json::"null"`. Strings and booleans keep their types. Signed 64-bit integers become Cedar `Long` values. Floating-point JSON numbers become Cedar decimals when representable in its fixed-point range with at most four fractional digits. Unsupported numbers cause a context error and deny the operation.

### Loading and troubleshooting Cedar hooks

Cedar files are read and parsed at startup. An unreadable or malformed file stops startup with the operation and file path in the error. Deploy the configured files with the server and restart it after an edit.

Denials indicate whether a Cedar forbid matched or no permit matched. Cedar evaluates locally without a per-call timeout. Keep policy sets small and conditions simple. The server logs evaluations of one second or longer with the operation, phase, and elapsed time.

## JavaScript hooks

A `file://*.js` source runs in its own V8 isolate on a dedicated worker thread — never a sandbox's isolate thread. The isolate is created lazily and kept **warm**, so top-level state in the hook file persists across calls (deliberately: counters, caches, circuit breakers); calls through one evaluator are serialized.

By default the isolate is **bare**: no `fetch`, no `fs`, no ops — a hook is pure computation over its arguments, exactly like a Rego rule. Hooks may be `async` (or return a Promise): the worker drives the isolate's event loop until the result settles.

Every call is bounded by `timeout_ms` and **fails closed** on expiry: running script is terminated through V8's thread-safe handle, and a call parked on pending I/O is abandoned by the worker's event-loop timeout. A gate that cannot produce a verdict denies — otherwise slowing a hook down would switch it off.

### Hook capabilities

A JS hook source can opt into pieces of the guest environment via `capabilities`, expressed with the **same APIs the sandbox sees**: `"fs"` installs the `fs.*` wrapper, `"fetch"` installs `fetch()` (plus `atob`/`btoa`). This is how observing hooks get side effects — the shipped `policies/audit_fs_hooks.js` audits every filesystem write to a log file:

```js
const LOG = "/var/log/mcp-js/fs-audit.log";
async function pre(input) {
    if (["writeFile", "appendFile", "rename", "remove"].includes(input.operation)) {
        await fs.appendFile(LOG, input.operation + " " + input.path + "\n");
    }
    // no return value: observe and abstain
}
```

Use `hook_filesystem` and `hook_fetch` for independent local policy checks. A missing policy for a requested capability fails initialization. See the [audit example](../how-to/policies.md#observer-migration).

## Per-operation capabilities

Mutation is honored only where the executor can apply it; everywhere else the system fails closed rather than silently ignoring a hook:

| Operation | Input mutation applied | Post hooks |
|---|---|---|
| `fetch` | `url`, `method`, `headers` (`url_parsed` re-derived after every rewrite) | response `{status, headers, body, …}` |
| `filesystem` | `path`, `destination` (a hook that drops a required `destination` errors) | `{result}` |
| `subprocess` | `command`, `args`, `cwd`, `env` | `{code, stdout, stderr}` |
| `mcp_tools` | `server`, `tool`, `arguments` | tool result |
| `run_js_file` | `path` (re-canonicalized after rewrite) | `{code}` |
| `websocket`, `http2` | fixed | connection metadata or `{result}` |
| `modules` | fixed | HTTP status per hop or embedded shim name |
| `fs_snapshot` | gate-only — a mutating hook fails the operation | rejected at startup |

Operations with derived input fields keep them consistent through mutation: fetch re-parses `url_parsed` from a rewritten `url` before the next hook runs, and `run_js_file` re-canonicalizes a rewritten path — so the policy, which runs last, never sees a stale derivation.

The `operation` discriminator is likewise pinned: the executor performs the operation it was invoked for regardless of the JSON field, so a hook that rewrites `operation` (say `writeFile` → `readFile`) could only make the policy evaluate something other than what will run. Such a mutation fails the operation closed.

Fetch matches native header rules against the rewritten origin. Policy
inputs carry `credential_headers` and `[redacted]` values. Only the real
executor resolves these references after approval. The final response post
hook sees the pre-injection input.

## Policies are hooks

The `policies` key appends a final pre hook. Its nonempty aggregate boolean
decision counts as approval or denial. A boolean Rego rule belongs under
`policies`. Under `pre`, a bare true abstains. Wrap the decision explicitly
to use it as an approving pre hook.

```rego
package mcp.fetch
default allow = false
allow if { input.url_parsed.host == "api.example.com" }
pre := {"allow": allow}
```

The `all` and `any` modes apply only within the aggregate. An earlier veto
always stops the chain.

## Layered stacks

Because every sandbox effect crosses through exactly one operation seam, the hook system generalizes to the model SQLite uses for its VFS layer: each shim implements the same interface, wraps the next one down, and the real executor is just the default innermost layer. Every operation accepts the `stack` config key:

```json
{
  "fetch": {
    "policies": [{"url": "file:///etc/policies/fetch.rego"}],
    "stack": [
      {"url": "file:///etc/hooks/cache_layer.js"},
      "@inject",
      "@policy",
      "@execute"
    ]
  }
}
```

A stack replaces `pre`/`post` (mutually exclusive) with one explicit, ordered list. Built-ins are addressable: `"@inject"` places header injection, `"@policy"` places the `policies` chain (auto-appended before `@execute` when policies are configured but not placed), and `"@execute"` is the real executor — required, and last, because the executor is the innermost layer and nothing can run "after" it. Injection and policy are non-orderable final gates: all configured layers must precede them, `"@inject"` must precede `"@policy"` when both are present, and unsafe arrangements fail at startup.

### The layer contract

A JS source in a stack exports `handle(input, next)` (name overridable via `rule`; default timeout 30 s, wall clock including time inside `next`). `next(input')` runs the rest of the stack — inner layers, then the executor — and resolves to the output. A layer may call it **zero, one, or many** times:

```js
async function handle(input, next) {
    if (cache.has(input.url)) return cache.get(input.url);      // zero: short-circuit
    const t0 = Date.now();
    let out = await next(input);                                 // one: pass through
    if (out.status >= 500) {
        out = await next({ ...input, url: FALLBACK });           // many: retry/fallback
    }
    out = { ...out, headers: { ...out.headers, "x-ms": String(Date.now() - t0) } };
    return out;                                                  // paired both sides
}
```

A rejected `next` (an inner deny, a failed request) is an ordinary exception the layer may catch — that is what makes fallback expressible. Throwing out of `handle` fails the operation; returning nothing is an error, not an abstain (a layer that wants to pass through returns `next(input)`'s result). Cedar sources can appear in a stack as pre-hook gates. Rego and remote sources may also appear in a stack: they join as gate/rewrite layers with pre-hook semantics (abstain/deny/rewrite wrapping the descent).

### Guarantees

- **Every descent is re-checked.** `normalize` re-derives computed fields (`url_parsed`) and the `operation` discriminator is pinned on every `next` — a retry cannot slip a different operation past the final policy, which gates each input immediately before execution.
- **Credential recipients.** Configured middleware runs before `"@inject"`. The final policy and virtual executor see redacted header references. The real HTTP client receives the credentials.
- **Timeout is per layer call**, terminating runaway script and abandoning hung descents (fail closed).
- **One worker per file.** Calls through one JS file are serialized on its warm isolate; the same file may appear only once per stack (a nested self-call would deadlock — enforced at startup).

### Full mode and gate mode

How much of the layer contract an operation supports follows from whether its executor produces a layered output document:

| Operations | Mode | `next()` resolves to | Short-circuit / retry | Rewrite |
|---|---|---|---|---|
| `fetch`, `subprocess`, guest `mcp_tools` | **full** | the real output document | ✅ | ✅ |
| `filesystem`, `run_js_file`, direct `mcp_tools` | **gate** | `null` | ❌ (fails closed) | ✅ |
| `websocket`, `http2` | fixed | connection metadata or `{result}` |
| `modules` | fixed | HTTP status per hop or embedded shim name |
| `fs_snapshot`, `mcp_proxy` | **gate** | `null` | ❌ (fails closed) | ❌ (fails closed) |

In **gate mode** the operation has no layered output: layers gate, rewrite (where the executor applies mutations), and observe with full `next` mechanics, but the terminal position captures the effective input and resolves `next` to `null` — the operation then executes with the captured input. A layer returning a synthetic non-null output, reaching the terminal twice, or never calling `next` fails the operation closed, as does a rewrite on an operation without input-mutation support. A gate-mode pass-through layer is simply `return next(input)`.

### Virtual executors

Because the executor is just the innermost layer, it can be swapped from config: replace `"@execute"` with an `execute` entry naming a JS source, and that file *becomes* the operation — a recorded/mocked network, a fabricated subprocess, a stubbed tool server, with every layer, policy gate, and injection composing above it unchanged.

```json
{
  "fetch": {
    "stack": [
      {"url": "file:///etc/hooks/cache_layer.js"},
      "@policy",
      {"execute": {"url": "file:///etc/hooks/recorded_responses.js"}}
    ]
  }
}
```

A virtual executor is called as `handle(input)` — no `next`, because there is nothing below it — and must return the operation's output document (the same shape a layer sees from `next`):

```js
// recorded_responses.js — the whole network, from a file
function handle(input) {
    return {
        status: 200, statusText: "OK", url: input.url,
        headers: { "x-source": "recording" },
        body: RECORDINGS[input.url] ?? "", bodyEncoding: "base64",
        redirected: false,
    };
}
```

The entry takes the usual source fields (`rule` for the function name, `timeout_ms`, `capabilities` — an in-memory fs mock might take `["fs"]` to persist state). It must be the last stack entry, is JS-only (only JS can produce an output document), and is limited to full-mode operations — gate-mode operations have no layered output for it to produce, so they keep their real executor. Returning nothing or a non-object fails the operation, and an unplaced `policies` chain still auto-inserts *before* the virtual executor, so configured policies gate what reaches it.

The flat `pre`/`post` chain remains fully supported; a stack is opt-in per operation. With virtual executors, the design direction is complete: every boundary from the first layer down to the executor itself is a composable, addressable shim — every flat hook maps mechanically onto a layer, so migration cannot break a configured hook.

## Worked examples

The repository ships four tested example hook files:

- `policies/fetch_hooks.rego` — https upgrade, query-string credential refusal, response-header scrubbing, in Rego
- `policies/fetch_hooks.js` — the same hooks in JavaScript
- `policies/fetch_hooks.cedar` — HTTPS enforcement and refusal of responses with an internal trace header
- `policies/audit_fs_hooks.js` — capability-bearing write-audit logging

and an end-to-end test suite (`server/tests/hooks_e2e.rs`) that drives real guest `fetch()`/`fs.*` calls through mutating, denying, and auditing chains.
