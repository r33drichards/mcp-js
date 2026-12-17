# Authentication (JWT/JWKS)

These recipes cover enabling JWT/JWKS verification on mcp-v8 and presenting tokens from various clients. See the [CLI flags reference](../reference/cli-flags.md) for the complete flag specification.

## Enable JWKS verification

JWKS verification is optional. It activates only when `--jwks-url` is supplied
(or the `JWKS_URL` environment variable is set). Enabling it also requires the
exact token issuer, service audience, owner subject, and accepted signature
algorithm. The server refuses to start if any of these settings is missing.
Use HTTPS for the JWKS endpoint. The local example below opts into HTTP on a literal loopback address.

Add a local hook to the `service.pre` array in your server's
`policies.json`. The following hook approves key retrieval from one
origin. Keep the service grants for server transport and storage in
the same file. The local verifier needs a new approval on each fetch,
including a key refresh. Signature verification with a cached key runs
in memory.

```js
function pre({ operation, metadata }) {
  if (operation === "identity.jwks") {
    return { allow: metadata.origin === "https://idp.example.com" }
  }
}
```

Run the server with the configured policies and issuer.

```bash
mcp-v8 --policies-json policies.json --http-port=3000 \
       --jwks-url=https://idp.example.com/.well-known/jwks.json \
       --jwks-issuer=https://idp.example.com/ \
       --jwks-audience=mcp-v8 \
       --jwks-subject=service-account-mcp-v8 \
       --jwks-algorithm=RS256
```

**Environment variable (useful in containers):**

```bash
export JWKS_URL=https://idp.example.com/.well-known/jwks.json
export JWKS_ISSUER=https://idp.example.com/
export JWKS_AUDIENCE=mcp-v8
export JWKS_SUBJECT=service-account-mcp-v8
export JWKS_ALGORITHM=RS256
mcp-v8 --policies-json policies.json --http-port=3000
```

The server fetches keys from the JWKS endpoint at startup. If a token arrives
with an unknown `kid`, the keys are refreshed automatically from the same URL.
Accepted tokens must carry the configured `iss`, `aud`, and exact `sub`, include
`exp` and `iat`, use the configured algorithm, and have a valid signature.
`nbf` is validated when present, with 60 seconds of clock skew. This is a
single-principal model: all admitted sessions, executions, artifacts, and
stored state belong to that configured issuer/subject pair.

For local development, plain HTTP can be enabled with `--allow-insecure-loopback-jwks` (or `MCP_V8_ALLOW_INSECURE_LOOPBACK_JWKS=true`). This exception accepts only literal loopback IPs such as `http://127.0.0.1:8080/...` and `http://[::1]:8080/...`; remote addresses and hostnames remain rejected.

## Browser OAuth for upstream MCP

Use `oauth_browser` in a configured HTTP upstream's `auth` section.
The [upstream MCP client](../concepts/mcp-client.md#service-operations)
checks each connection and send. The following **additional** operations
run under `service`, including during automatic reconnects. Grant the
minimum set for the configured issuer and token cache.

| Operation | Fixed metadata and timing |
| --- | --- |
| `identity.discover`, `identity.register` | `origin` on each discovery or client registration request, including redirects |
| `identity.exchange`, `identity.refresh` | `origin` of the token endpoint on each exchange or refresh |
| `identity.cachePath` | `name` of a default cache location source, such as `HOME`. An explicit `token_cache` path skips this lookup |
| `identity.readCredential` | `path` and `action` of `metadata` or `read`, including during invalidation |
| `identity.writeCredential` | Target `path` and `action` of `mkdir`, `create`, `write`, `sync`, `rename` or `permissions` |
| `identity.clearCredential` | `path` before deleting credentials |
| `identity.nonce` | `purpose` of `oauth_state` or `cache_write` |
| `identity.listen` | Requested loopback `port`, with zero selecting an available port |
| `identity.accept`, `identity.readCallback`, `identity.writeCallback` | Empty metadata before each callback operation |
| `identity.prompt`, `identity.launch` | Authorization endpoint `origin` before printing the login link or opening the browser |

Network metadata omits queries, tokens, state, authorization codes and
client secrets. Cache actions expose the configured path. A denied write
may still remove its own unpublished temporary file. The separate
[`oauth` chain for fetch](fetch.md#inject-oauth-client-credentials-tokens)
controls client-credentials header injection.

### OAuth endpoint origins

By default, the authorization, token and dynamic registration endpoints
must share the selected OAuth authorization server's scheme, host and
effective port. The MCP resource itself can be on a different host.
Discovery checks every advertised endpoint, including optional registration.

Set `auth.trusted_origins` on an individual upstream to allow an exception.
Omitting the list or setting it to `[]` keeps the same-origin default.
This `--mcp-config` example lets a public client use a separate token
origin when the discovered authorization server is `https://login.example.com`.

```json
[
  {
    "name": "calendar",
    "transport": "http",
    "url": "https://calendar.example.com/mcp",
    "auth": {
      "type": "oauth_browser",
      "client_id": "calendar-cli",
      "trusted_origins": [
        {
          "authorization_server_origin": "https://login.example.com",
          "endpoint": "token",
          "origin": "https://tokens.example.com"
        }
      ]
    }
  }
]
```

For the same configuration in a TOML file passed to `--config`, use

```toml
[[mcp_servers]]
name = "calendar"
transport = "http"
url = "https://calendar.example.com/mcp"

[mcp_servers.auth]
type = "oauth_browser"
client_id = "calendar-cli"

[[mcp_servers.auth.trusted_origins]]
authorization_server_origin = "https://login.example.com"
endpoint = "token"
origin = "https://tokens.example.com"
```

Each entry matches one authorization server origin, one endpoint type
(`authorization`, `token` or `registration`) and one destination origin.
Use exact origins without wildcards, credentials, paths, queries or fragments.
The default port and a trailing slash are optional. The example grants no
exception for registration or for other upstreams. The service policy still
has to approve each request, including `identity.exchange` and
`identity.refresh`. A service hook cannot add trusted origins.

The issuer must stay on the authorization server's origin. A configured
`authorization_server` still requires that exact issuer and a same-origin
token endpoint, including when a static client secret is used. The client
rejects conflicting entries before connecting. Registration
redirects must stay on the original registration origin. OAuth endpoints
must use HTTPS except on loopback and cannot contain URL credentials.

### OAuth response limits

Each upstream browser OAuth response has a **1 MiB (1,048,576 byte)** limit
by default. The limit applies separately to discovery documents, dynamic
client registration, authorization code exchange and token refresh. The
server counts bytes as they arrive, including when the provider omits
`Content-Length`. A response exactly at the limit is allowed. Discovery can
try another metadata endpoint after rejecting an oversized document.

Set a byte count from 1 through 16,777,216 (16 MiB), the existing network
body ceiling. Zero is invalid. To set a 512 KiB cap for all upstream
connections, use `--oauth-max-response-bytes 524288` or set
`MCP_V8_OAUTH_MAX_RESPONSE_BYTES=524288`. The top-level TOML setting is

```toml
oauth_max_response_bytes = 524288
```

JSON accepts the same numeric key. The CLI flag takes precedence over the
environment variable, then the configuration file, then the default.

Rust hosts can configure a service handle before passing it to
`McpClientManager::connect_with_service` or `build_storage_engine_with_service`.
For example, given a service handle with the required permissions,

```rust
let io = service_io.with_oauth_max_response_bytes(524_288)?;
let manager = McpClientManager::connect_with_service(servers, io).await?;
```

Clones of the configured handle keep this limit across reconnects. Other
hosts in the same process keep their own settings. The setting leaves
service permissions, the shared native I/O budget and the separate fetch
client-credentials flow unchanged.

## Pass a token via Authorization: Bearer

Send the JWT as the value of the standard `Authorization` header on the `initialize` request. The `Bearer ` prefix (including the trailing space) is required; the server strips it before verification.

```bash
TOKEN="<your-jwt>"

curl -s -X POST http://localhost:3000/mcp \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer ${TOKEN}" \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
      "protocolVersion": "2024-11-05",
      "capabilities": {},
      "clientInfo": {"name": "my-agent", "version": "1.0"}
    }
  }'
```

## Pass a token via agent-session header

As an alternative to `Authorization: Bearer`, supply the raw JWT in the `agent-session` header. No prefix is needed.

```bash
curl -s -X POST http://localhost:3000/mcp \
  -H "Content-Type: application/json" \
  -H "agent-session: ${TOKEN}" \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
      "protocolVersion": "2024-11-05",
      "capabilities": {},
      "clientInfo": {"name": "my-agent", "version": "1.0"}
    }
  }'
```

If both `Authorization: Bearer` and `agent-session` are present, `Authorization: Bearer` takes precedence.

## Use Keycloak as the JWKS issuer

The repository ships a pre-built Keycloak realm at
`keycloak/mcp-realm.json`. The realm is named `mcp` and contains a confidential
client `mcp-client`. Set a unique client secret and a separate administrator password before the first realm import. Keep these values in your shell for the commands below.

**Start the stack:**

```bash
export MCP_CLIENT_SECRET="$(openssl rand -hex 32)"
export KC_BOOTSTRAP_ADMIN_PASSWORD="$(openssl rand -hex 32)"
docker compose -f docker-compose.secure-sessions.yml up --build -d
```

**Configure mcp-v8 to trust Keycloak's keys:**

```bash
JWKS_URL=http://127.0.0.1:8080/realms/mcp/protocol/openid-connect/certs
MCP_V8_ALLOW_INSECURE_LOOPBACK_JWKS=true
JWKS_ISSUER=http://localhost:8080/realms/mcp
JWKS_AUDIENCE=mcp-client
JWKS_SUBJECT=b58a0271-1732-43b4-a640-1227a1b205a1
JWKS_ALGORITHM=RS256
```

The Compose example sets these values and shares Keycloak's network namespace for loopback access. Its realm mapper adds `mcp-client` to the access token's audience, and Keycloak advertises the configured `localhost` issuer. The demo pins the service account's imported user ID as the JWT subject.

**Acquire a client-credentials token:**

Set `MCP_CLIENT_SECRET` to the client secret provisioned for this deployment;
do not commit it to the repository.

```bash
TOKEN=$(curl -s \
  -X POST http://localhost:8080/realms/mcp/protocol/openid-connect/token \
  -d grant_type=client_credentials \
  -d client_id=mcp-client \
  --data-urlencode "client_secret=${MCP_CLIENT_SECRET}" \
  | jq -r .access_token)
```

**Use the token with an MCP client (Deno/TypeScript):**

```ts
import { Client } from "npm:@modelcontextprotocol/sdk@1.12.1/client/index.js";
import { StreamableHTTPClientTransport } from "npm:@modelcontextprotocol/sdk@1.12.1/client/streamableHttp.js";
import { ClientCredentialsProvider } from "./scripts/oauth-client-credentials-provider.ts";

const provider = new ClientCredentialsProvider({
  tokenUrl: "http://localhost:8080/realms/mcp/protocol/openid-connect/token",
  clientId: "mcp-client",
  clientSecret: Deno.env.get("MCP_CLIENT_SECRET")!,
});

const transport = new StreamableHTTPClientTransport(
  new URL("http://localhost:3000/mcp"),
  {
    authProvider: provider,
    requestInit: {
      headers: { "X-MCP-Session-Id": "my-session" },
    },
  },
);

const client = new Client({ name: "my-agent", version: "1.0.0" });
await client.connect(transport);
```

The `ClientCredentialsProvider` fetches and caches tokens, injecting them as `Authorization: Bearer` on each request.

## Add a session ID alongside the token

The JWT authenticates the connection; it is separate from the session identifier. Send `X-MCP-Session-Id` as an additional header on the same `initialize` request. Both headers are read independently:

```bash
curl -s -X POST http://localhost:3000/mcp \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer ${TOKEN}" \
  -H "X-MCP-Session-Id: my-agent-session" \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
      "protocolVersion": "2024-11-05",
      "capabilities": {},
      "clientInfo": {"name": "my-agent", "version": "1.0"}
    }
  }'
```

## See also

- [Concepts: Authentication](../concepts/authentication.md)
- [Stateful sessions & heap snapshots](../how-to/sessions-and-heaps.md)
- [Network access with fetch](../how-to/fetch.md)
- [Reference: CLI flags](../reference/cli-flags.md)
