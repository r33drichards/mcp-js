# Network access with fetch

Recipes for enabling outbound HTTP, restricting which URLs are reachable, and
injecting authentication headers server-side.

`fetch()` negotiates HTTP/2 via ALPN on `https` URLs when the server supports
it, and falls back to HTTP/1.1 otherwise; plaintext `http` URLs always use
HTTP/1.1 (h2c requires prior knowledge). The negotiated protocol does not
change any JS-observable behavior.

## Enable fetch with a domain allowlist

`fetch()` is available in JS only when the server is started with a
`--policies-json` configuration that includes a `fetch` section. Without it,
any `fetch()` call throws an error.

Create a policy that allows only specific domains (`fetch.rego`):

```rego
package mcp.fetch

default allow = false

allow if {
    input.method == "GET"
    input.url_parsed.host == "api.example.com"
}
```

Create the policies configuration (`policies.json`):

```json
{
  "fetch": {
    "policies": [
      { "url": "file:///path/to/fetch.rego" }
    ]
  }
}
```

Start the server:

```bash
mcp-v8 --http-port=8080 --policies-json=/path/to/policies.json
```

Any `fetch()` call where the policy returns `false` raises a JS error:
`fetch denied by policy: GET https://other.example.com/ is not allowed`.

For the full policy input shape, see
[Concepts: Security policies](../concepts/policies.md#per-category-input-documents).

## Check approval before dispatch

An empty `policies` list grants nothing. For example, this configuration
allows GET requests to one HTTPS host and the corresponding transport steps.

```json
{
  "fetch": {
    "pre": [{"url":"inline:js:function pre(i) { return {allow: i.method === 'GET' && i.url_parsed.scheme === 'https' && i.url_parsed.host === 'api.example.com'} }"}]
  }
}
```

## Inject a static auth header

Use `--fetch-header` to attach a fixed header value to every request targeting
a specific origin. The policy sees a redacted reference. The real executor resolves the header after approval.

```bash
mcp-v8 --http-port=8080 \
  --policies-json=/path/to/policies.json \
  --fetch-header "host=api.example.com,header=Authorization,value=Bearer my-token"
```

Rules default to `scheme=https` and port `443`. The scheme, host, and effective
port must all match before a credential is injected. To target another origin,
set it explicitly, for example
`scheme=http,host=127.0.0.1,port=8080`; this never authorizes HTTPS or another
port on the same host.

Restrict injection to specific HTTP methods with `methods=` (semicolon-separated):

```bash
--fetch-header "host=api.example.com,methods=GET;POST,header=X-Api-Key,value=abc123"
```

By default a static injection **overwrites** a header of the same name that the
JS code already set, so an SDK that pre-sets a placeholder for the injected
header cannot defeat the operator-supplied value. To instead fill the header
only when the caller left it unset, add `override=false`:

```bash
--fetch-header "host=api.example.com,header=Authorization,value=Bearer my-token,override=false"
```

(`override` applies to the static `value` form only; OAuth client-credentials
injection is always fill-only-if-absent.)

The flag is repeatable; each `--fetch-header` adds one rule. Rules are
evaluated in declaration order and the first matching rule wins per header.

## Inject OAuth client-credentials tokens

For services that require a bearer token from an OAuth token endpoint, use the
OAuth form of `--fetch-header`:

```bash
mcp-v8 --http-port=8080 \
  --policies-json=/path/to/policies.json \
  --fetch-header "host=api.example.com,header=Authorization,token_url=https://auth.example.com/token,client_id=my-client,client_secret=my-secret,scope=read:all"
```

Alongside the fetch grants, configure a separate `oauth` chain in
`policies.json`. For example, this entry authorizes token requests to one
issuer for the Authorization header.

```json
{
  "oauth": {
    "pre": [{"url":"inline:js:function pre(i) { return {allow: i.origin === 'https://auth.example.com' && i.header.toLowerCase() === 'authorization' && ['client_credentials','refresh_token'].includes(i.operation)} }"}]
  }
}
```

Each refresh and fallback request needs its own decision. Post hooks see
the HTTP status as `output.result`. Tokens, secrets and request bodies stay
private. A cache hit skips the issuer request. Credential attachment still
requires approval for the target request.

The server acquires a token via the `client_credentials` grant, caches it in
memory, and refreshes it automatically before expiry. The default refresh
buffer is 30 seconds (token is considered expired 30 s before its stated
expiry). Override with `refresh_buffer_secs=`:

```bash
--fetch-header "host=api.example.com,header=Authorization,token_url=https://auth.example.com/token,client_id=my-client,client_secret=my-secret,scope=read:all,refresh_buffer_secs=60"
```

The injected header value has the form `<token_type> <access_token>`, where
`token_type` comes from the token endpoint response (defaults to `Bearer`).

If the token endpoint also returns a `refresh_token`, the server uses the
refresh-token grant on subsequent refreshes and falls back to
`client_credentials` if the refresh fails.

You cannot mix `value=` and OAuth keys (`token_url`, `client_id`,
`client_secret`) in the same `--fetch-header` entry.

## Use a --fetch-header-config JSON file

For many rules or for secrets that should not appear on the command line, put
rules in a JSON file:

```bash
mcp-v8 --http-port=8080 \
  --policies-json=/path/to/policies.json \
  --fetch-header-config=/path/to/header-rules.json
```

The file must be a JSON array of rule objects. Each rule has:

- `host` (string, required) — exact hostname or `*.suffix` wildcard.
- `scheme` (string, optional) — `http`, `https`, `ws`, or `wss`; defaults to
  `https`.
- `port` (integer, optional) — effective destination port; defaults to the
  standard port for the selected scheme.
- `methods` (array of strings, optional) — restrict to these HTTP methods;
  omit or use `[]` to match all methods.
- Exactly one of:
  - `headers` — object mapping header names to static values.
  - `auth` — OAuth client-credentials configuration object.

Static example:

```json
[
  {
    "host": "api.example.com",
    "methods": ["GET", "POST"],
    "headers": {
      "Authorization": "Bearer my-token",
      "X-Tenant-Id": "acme"
    }
  }
]
```

OAuth example:

```json
[
  {
    "host": "api.example.com",
    "auth": {
      "type": "oauth_client_credentials",
      "header": "Authorization",
      "token_url": "https://auth.example.com/token",
      "client_id": "my-client",
      "client_secret": "my-secret",
      "scope": "read:all",
      "refresh_buffer_secs": 30
    }
  }
]
```

`headers` and `auth` are mutually exclusive per rule. The only supported
`auth.type` value is `"oauth_client_credentials"`. Unknown JSON fields cause a
startup error.

`--fetch-header` (CLI) and `--fetch-header-config` (file) can be used
together; CLI rules are appended first.

## Use a wildcard host pattern

Both `--fetch-header` and the JSON config support a `*.` prefix to match a
hostname and all its subdomains:

```bash
--fetch-header "host=*.github.com,header=Authorization,value=Bearer ghp_token"
```

`*.github.com` matches `api.github.com`, `raw.github.com`, and `github.com`
itself. Matching is case-insensitive.

Header-injection rules also apply to WebSocket handshakes for matching hosts —
see [WebSocket connections](websocket.md).

## See also

- [How-to: WebSocket connections](websocket.md)
- [Concepts: Network access with fetch](../concepts/fetch.md)
- [Concepts: Security policies](../concepts/policies.md)
- [Reference: CLI flags](../reference/cli-flags.md)
