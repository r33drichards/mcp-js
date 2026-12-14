# Authentication (JWT/JWKS)

mcp-v8 can verify incoming JWTs against a JWKS endpoint. This page explains why the design is structured this way, what the verification actually checks, and how it relates to sessions, fetch token injection, and the overall trust model.

## Why JWKS

A JSON Web Key Set endpoint publishes public keys. The server never holds a shared secret; it verifies token signatures using the corresponding public key identified by the `kid` (key ID) field in the JWT header. This means:

- Tokens can be issued by any standard OAuth 2.0 / OpenID Connect provider (Keycloak, Auth0, Azure AD, etc.).
- Key rotation is handled automatically: if a token arrives with a `kid` not in the cache, mcp-v8 re-fetches the JWKS endpoint before failing.
- The mcp-v8 process itself never issues tokens.

## Key retrieval authority

The server calls the local `service` chain for `identity.jwks` before
the initial fetch and every refresh. Its metadata contains the endpoint
`origin`. The hook receives neither the incoming token nor the key data.
An initial denial stops startup. A denied refresh leaves the existing
keys intact and the unknown key unverified. Rust hosts supply the same
authority to `JwksKeyStore::with_service`. The convenience constructors
supply no permission. See the [JWKS setup guide](../how-to/authentication.md).

## Where verification happens

When `--jwks-url` is set, a bearer-auth middleware wraps the HTTP transports
(Streamable HTTP via `--http-port` and legacy SSE via `--sse-port`) and verifies
every request to `/mcp` and the HTTP API (`/api/*`) before it reaches a handler.
The OpenAPI spec route and CORS preflight (`OPTIONS`) are exempt. When mcp-v8
runs in stdio mode, there is no HTTP request context and no verification is
attempted even if `--jwks-url` is set.

The same enforcement applies to both stateful and stateless service modes.

## Sequence diagram

```mermaid
sequenceDiagram
    participant C as MCP Client
    participant S as mcp-v8
    participant K as JWKS Endpoint

    note over S: startup requires identity.jwks approval
    S->>K: GET /realms/mcp/protocol/openid-connect/certs
    K-->>S: JWK Set (keys by kid)

    C->>S: POST /mcp or /api/* <br/>(Authorization: Bearer <jwt>)
    S->>S: decode JWT header → alg, kid
    S->>S: require configured alg
    alt kid in cache
        S->>S: verify signature with cached key
    else kid not in cache
        S->>S: require identity.jwks approval
        S->>K: GET /certs (refresh)
        K-->>S: updated JWK Set
        S->>S: verify signature with new key
    end
    S->>S: validate iss, aud, sub, exp, iat, and optional nbf
    alt token valid
        S-->>C: request proceeds to handler
    else missing or invalid
        S-->>C: 401 Unauthorized
    end
```

## What the verification checks

`SessionVerifier::verify()` performs these steps in order:

1. **Decode the JWT header** — the token must be parseable as a JWT structure.
2. **Require a `kid`** — tokens without a `kid` field in the header are rejected immediately.
3. **Pin the algorithm** — `alg` must equal the operator-selected `--jwks-algorithm`; the token cannot choose another algorithm.
4. **Look up the key by `kid`** — if not cached, re-fetch the JWKS endpoint.
5. **Verify the signature** — uses the configured algorithm and corresponding public key.
6. **Bind the trust domain** — `iss` must exactly match `--jwks-issuer`, and `aud` must contain `--jwks-audience`.
7. **Bind ownership** — `sub` must exactly match `--jwks-subject`.
8. **Validate token time** — `exp` and `iat` are required, future `iat` values are rejected, and `nbf` is validated when present. Time checks allow 60 seconds of clock skew.

Other claims remain application metadata:

| Claim / field | Status |
|---|---|
| `azp`, custom claims | Not used for authorization |

Each authenticated deployment serves one owner. On first startup, the server
records the configured JWT issuer and subject as a fingerprint in its storage.
On restart, it checks the binding before accepting application requests.
Renewing the token or rotating signing keys preserves access for the same
issuer and subject. Changing either value, or turning off JWT authentication,
fails startup against a bound store. Give a second owner fresh directories,
a separate SQLite database, DynamoDB namespace or Raft cluster as applicable,
and a separate S3 bucket when object storage is configured. Grant S3
`GetObject` and `PutObject` on the bucket's `.mcp-js-owner-v1` marker and
the deployment's `owners/v1/` data prefix.
If startup is interrupted while binding multiple stores, restore access and
retry with the same issuer and subject. Each store keeps the ownership claim
it has already accepted.

Legacy data without a recorded owner remains in its original keyspace.
Identify its owner before migrating it. Back up and restore the ownership
marker together with the data. Scheduled workers also bind their replay
ledger so restarting cannot reset a previously accepted job.

## Enforcement behavior

When `--jwks-url` (env `JWKS_URL`) is configured, verification is **enforced** on
the HTTP transports. A middleware in front of the routes checks every request
and rejects it with `401 Unauthorized` (and a `WWW-Authenticate: Bearer` header)
unless it carries a token that verifies against the JWKS:

- A request with **no token** is rejected.
- A token with an **invalid signature, issuer, audience, subject, time claim, or algorithm** is rejected.
- A **valid token intended for this service** is admitted and the request proceeds.

This covers both `/mcp` (the MCP transport) and the plain HTTP API (`/api/*`),
since both run arbitrary JavaScript. Two things are intentionally exempt: the
OpenAPI spec route (`/api-doc/openapi.json`), which is public, and CORS
preflight (`OPTIONS`) requests, so a browser handshake is not blocked before the
real, authenticated request.

If `--jwks-url` is **not** set, no verifier is installed and the server does not
require a token — do not expose such a deployment publicly. For defense in depth
you may still place a reverse proxy or API gateway in front of mcp-v8, but it is
no longer required to get hard enforcement.

## Relationship to sessions

The JWT and the session identifier are independent:

- The JWT identifies **who** is connecting (authenticates the bearer).
- The session ID (`X-MCP-Session-Id` header, also captured at `initialize`) identifies **which heap chain** to attach to.

A single JWT can be reused across multiple session connections owned by the
configured subject. The session ID is never read from the JWT payload, and a
token for any other subject is rejected before it can select a session.

## Relationship to fetch token injection

The `--fetch-header` / `--fetch-header-config` mechanism is entirely separate. It injects credentials into **outbound** HTTP requests made by user code running inside the V8 isolate. The JWKS authentication described on this page applies to **inbound** MCP connections from agents to mcp-v8 itself. The two mechanisms operate on different network edges and have no dependency on each other.

## Trust model

When `--jwks-url` is configured:

- `--jwks-issuer`, `--jwks-audience`, `--jwks-subject`, and `--jwks-algorithm` are mandatory; authenticated mode fails startup without them.
- mcp-v8 trusts only current, correctly signed tokens whose issuer, audience, and subject match that configuration.
- The JWKS endpoint must use HTTPS. Plain HTTP is rejected unless `--allow-insecure-loopback-jwks` is set and the URL uses a literal loopback IP, which is intended only for local development.
- JWKS redirects are not followed, non-success responses are rejected, and response bodies are limited to 1 MiB before parsing.
- Verification is an access-control gate: a request without a valid token is rejected with `401` (see [Enforcement behavior](#enforcement-behavior)).

## See also

- [How-to: Authentication](../how-to/authentication.md)
- [Stateful sessions & heap snapshots](../concepts/sessions-and-heaps.md)
- [Network access with fetch](../concepts/fetch.md)
- [Transports: stdio, HTTP, SSE](../concepts/transports.md)
