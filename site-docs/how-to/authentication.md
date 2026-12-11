# Authentication (JWT/JWKS)

These recipes cover enabling JWT/JWKS verification on mcp-v8 and presenting tokens from various clients. See the [CLI flags reference](../reference/cli-flags.md) for the complete flag specification.

## Enable JWKS verification

JWKS verification is optional. It activates only when `--jwks-url` is supplied
(or the `JWKS_URL` environment variable is set). Enabling it also requires the
exact token issuer, service audience, owner subject, and accepted signature
algorithm. The server refuses to start if any of these settings is missing.
Use HTTPS for the JWKS endpoint. The local example below opts into HTTP on a literal loopback address.

**CLI flag:**

```bash
mcp-v8 --http-port=3000 \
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
mcp-v8 --http-port=3000
```

The server fetches keys from the JWKS endpoint at startup. If a token arrives
with an unknown `kid`, the keys are refreshed automatically from the same URL.
Accepted tokens must carry the configured `iss`, `aud`, and exact `sub`, include
`exp` and `iat`, use the configured algorithm, and have a valid signature.
`nbf` is validated when present, with 60 seconds of clock skew. This is a
single-principal model: all admitted sessions, executions, artifacts, and
stored state belong to that configured issuer/subject pair.

For local development, plain HTTP can be enabled with `--allow-insecure-loopback-jwks` (or `MCP_V8_ALLOW_INSECURE_LOOPBACK_JWKS=true`). This exception accepts only literal loopback IPs such as `http://127.0.0.1:8080/...` and `http://[::1]:8080/...`; remote addresses and hostnames remain rejected.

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
