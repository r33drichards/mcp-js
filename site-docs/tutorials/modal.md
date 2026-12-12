# Call Modal (serverless GPUs and sandboxes)

In this tutorial you'll drive [Modal](https://modal.com) — serverless
containers, GPUs, and sandboxes — from JavaScript running inside an `mcp-v8`
isolate. By the end, code in the sandbox will call a deployed Modal Function
and get a result back, using the **stock `modal` npm package, unmodified**.

The interesting part is *how* it works. Modal's SDK talks to `api.modal.com`
over gRPC, which rides HTTP/2 — a protocol the sandbox has no raw sockets for.
It works anyway because `mcp-v8` ships a policy-gated
[`node:http2`](../how-to/http2.md) transport, and the SDK's credentials are
injected server-side so they never enter the isolate. You'll assemble those
pieces one at a time and see why each is needed.

## Prerequisites

- `mcp-v8` installed (see [Install](../install/overview.md)).
- `curl` and `jq`.
- A Modal account and an API token pair (a token id `ak-…` and secret `as-…`),
  created in your Modal workspace settings. Modal is a cloud platform — there is
  no offline mode; the calls really hit `api.modal.com`.
- **A deployed Modal Function to call.** The JS SDK invokes Functions that are
  *defined in Python* and already deployed — it does not define them.

If you don't have a deployed Function, deploy this minimal example first (with
the Python `modal` CLI, `pip install modal && modal setup`):

```python
# echo.py
import modal

app = modal.App("my-app")

@app.function()
def my_fn(name: str) -> str:
    return f"hello {name}"
```

```bash
modal deploy echo.py
```

That publishes Function `my-fn` in app `my-app` — the names Step 3 looks up.

## Why this needs four things turned on

Everything the SDK touches is a capability that `mcp-v8` keeps **off by
default**. Turning them on one at a time makes the failure modes legible:

1. **External module imports** — to `import` the `modal` package from esm.sh.
   Without it, the import throws immediately.
2. **An `http2` policy allowing `*.modal.com`** — every gRPC connection goes
   through the gated HTTP/2 transport. With no policy, the connect is refused.
3. **Header injection of your Modal token** — gRPC metadata is just HTTP/2
   headers, so `mcp-v8` can attach the token at the transport layer. Injection
   overwrites the same-named header the SDK sets, so the sandbox authenticates
   without ever holding the real secret (it passes a placeholder).
4. **WebAssembly** — the SDK's dependency tree needs a live `WebAssembly`
   global. WebAssembly is present in the normal runtime, but a V8
   `SnapshotCreator` isolate disables it — so **heap persistence must be off**
   (`--heap-store none`, the default). If you need per-session state, use
   [filesystem persistence](../how-to/fs-snapshots.md) instead, which doesn't
   disable WebAssembly.

## Step 1 — Write the policy

The HTTP/2 transport asks a policy before dialing anywhere. Scope it to Modal so
the sandbox can reach Modal and nothing else. Match any `*.modal.com` host, not
just `api.modal.com`: the SDK's control plane can hand back a separate
input-plane host (also under `modal.com`) for some function calls, and a policy
pinned to `api.modal.com` would deny that second connection. Save this as
`http2.rego`:

```rego
package mcp.http2

default allow = false

# Which authorities may be dialed (api.modal.com plus any input-plane host).
allow if {
    input.operation == "connect"
    input.url_parsed.scheme == "https"
    endswith(input.url_parsed.host, ".modal.com")
}
allow if {
    input.operation == "connect"
    input.url_parsed.scheme == "https"
    input.url_parsed.host == "modal.com"
}

# Which streams (per-RPC) may open on an allowed session.
allow if {
    input.operation in {"request", "attach_credentials"}
    endswith(input.authority, ".modal.com")
}
allow if {
    input.operation in {"request", "attach_credentials"}
    input.authority == "modal.com"
}
allow if {
    input.operation in {"send_data", "response", "read", "cancel_stream", "drop_stream", "ping", "close_session"}
}
```

## Step 2 — Start the server

From the repository root, save the Step 1 policy as `http2.rego`. Combine
the loopback [service policy](../install/overview.md#start-a-local-server)
with grants for HTTP/2, esm.sh imports, SDK timers and randomness, and
`console.log` for the result.

```bash
jq -nc --arg base "file://$PWD" '{
  service:{policies:[{url:($base + "/policies/service.rego")}]},
  http2:{policies:[{url:($base + "/http2.rego")}]},
  modules:{pre:[{url:"inline:js:function pre(i){return {allow:i.resolved_url.startsWith(\"https://esm.sh/\")}}"}]},
  timers:{pre:[{url:"inline:js:function pre(i){return {allow:i.operation===\"sleep\"}}"}]},
  entropy:{pre:[{url:"inline:js:function pre(i){return {allow:[\"get_random_values\",\"random_uuid\"].includes(i.operation)}}"}]},
  console:{pre:[{url:"inline:js:function pre(i){return {allow:i.level===0}}"}]}
}' > modal-policies.json
mcp-v8 --bind-host 127.0.0.1 \
  --http-port 8080 \
  --allow-external-modules \
  --heap-store none \
  --policies-json modal-policies.json \
  --fetch-header "host=*.modal.com,header=x-modal-token-id,value=ak-..." \
  --fetch-header "host=*.modal.com,header=x-modal-token-secret,value=as-..."
```

`--http-port 8080` is required: with no port flag mcp-v8 serves the stdio
transport, and Step 3's `curl http://localhost:8080/...` would get connection
refused. The two `--fetch-header` rules are the trick that keeps the secret out
of the isolate: they're **host-scoped** to `*.modal.com` (matching the policy
above), so the token only ever travels to Modal, and there is no request-header
read-back API — sandboxed code can authenticate but can never read the injected
values. Injection **overwrites** the same-named header the SDK sets, so the
placeholder the script passes (Step 3) is replaced by the real token before the
request leaves the host.

For a container or Kubernetes deployment, mount `modal-policies.json`
and its Rego files under `/etc/mcp`. Update the file URLs in the JSON and
review the service rules for your listener and storage before starting.

```
MCP_V8_HTTP_PORT=8080
MCP_V8_ALLOW_EXTERNAL_MODULES=true
MCP_V8_HEAP_STORE=none
MCP_V8_POLICIES_JSON=/etc/mcp/modal-policies.json
MCP_V8_FETCH_HEADER_CONFIG=[{"host":"*.modal.com","headers":{"x-modal-token-id":"ak-...","x-modal-token-secret":"as-..."}}]
```

## Step 3 — Call Modal from the sandbox

Here's the script. Note it constructs the client with a **placeholder secret** —
the real one is injected server-side, and header injection replaces the
same-named header the SDK sets, so the placeholder never reaches Modal.

```js
import { ModalClient } from 'npm:modal?target=node';
import { Buffer } from 'node:buffer';
import process from 'node:process';

// Packages built for Node expect these as globals.
globalThis.Buffer = Buffer;
globalThis.process = process;

const modal = new ModalClient({
  tokenId: 'ak-...',            // your public token id
  tokenSecret: 'placeholder',   // overridden server-side by header injection
});

// Call the deployed Function and print its result:
const fn = await modal.functions.fromName('my-app', 'my-fn');
console.log(JSON.stringify(await fn.remote(['world'])));
```

The `?target=node` suffix matters: it selects the SDK's Node build, which
imports the `node:*` builtins `mcp-v8` serves, rather than the browser build.

Run it through the sandbox. `/api/exec` is **asynchronous**: it returns `202`
with an `execution_id`, and you read the result from the execution's output
endpoint — there is no synchronous `.output` field.

```bash
# Save the script above as modal-call.js, then submit it.
EXEC_ID=$(curl -sX POST http://localhost:8080/api/exec \
  -H 'Content-Type: application/javascript' \
  --data-binary @modal-call.js | jq -r '.execution_id')

# Poll until the execution reaches a terminal state.
while :; do
  STATUS=$(curl -s "http://localhost:8080/api/executions/$EXEC_ID" | jq -r '.status')
  case "$STATUS" in
    Completed) break ;;
    Failed|TimedOut|Cancelled) echo "execution $STATUS"; break ;;
    *) sleep 1 ;;
  esac
done

# Read the console output (your Function's return value is here).
curl -s "http://localhost:8080/api/executions/$EXEC_ID/output" | jq -r '.data'
```

You should see your Function's return value (`"hello world"`). That round trip — JS in the
isolate → `node:http2` → gRPC → `api.modal.com` → back — is the whole point:
an unmodified cloud SDK, talking to its backend over a protocol the sandbox
implements through host-side ops, authenticated by a credential the isolate
never saw.

## Going further: Sandboxes

The same setup drives Modal Sandboxes — spin up a container, stream to its
stdin, read its stdout:

```js
const app = await modal.apps.fromName('sandbox-app', { createIfMissing: true });
const image = modal.images.fromRegistry('alpine:3.21');
const sb = await modal.sandboxes.create(app, image, { command: ['cat'] });
await sb.stdin.writeText('hi there'); await sb.stdin.close();
console.log(await sb.stdout.readText());
await sb.terminate();
```

Sandbox creation takes many more options (`secrets`, `timeoutMs`, `cpu`,
`memoryMiB`, GPUs, volumes, tunnels). The JS SDK's scope is creating and
driving Sandboxes and calling deployed Functions/Classes — Functions themselves
are defined in Python. The
[Modal JS examples](https://github.com/modal-labs/modal-client/tree/main/js/examples)
cover each of these.

## Deploy it to Railway

Running this on [Railway](https://railway.com) gives you a hosted, always-on
sandbox that an agent elsewhere can call. The fastest start is the one-click
[**Deploy on Railway** template](https://railway.com/deploy/mcp-js), which
provisions the server with a volume and the standard variables; the
[`RAILWAY.md` guide](https://github.com/r33drichards/mcp-js/blob/main/RAILWAY.md)
in the repo documents every variable. The image requires the `JWKS_URL` configured later in this tutorial
before the first Railway startup. Then apply two
Modal-specific changes.

First, provision the Step 2 policy bundle in the container at `/etc/mcp`.
Update the [service rules](../concepts/policies.md#service-operations) for
the Railway listener, storage volume and `identity.jwks` at your issuer.
The local profile only permits loopback.

Second, set the Modal variables alongside the standard ones. Keep heap
persistence off for WebAssembly and disable filesystem snapshots for this
example.

```env
MCP_V8_HEAP_STORE=none
MCP_V8_FS_STORE=none
MCP_V8_ALLOW_EXTERNAL_MODULES=true
MCP_V8_POLICIES_JSON=/etc/mcp/modal-policies.json
MCP_V8_FETCH_HEADER_CONFIG=[{"host":"*.modal.com","headers":{"x-modal-token-id":"ak-...","x-modal-token-secret":"as-..."}}]
MCP_V8_ALLOWED_HOSTS=${{RAILWAY_PUBLIC_DOMAIN}},${{RAILWAY_PRIVATE_DOMAIN}}
```

Keep both domains in `MCP_V8_ALLOWED_HOSTS`: the public one for external agents,
the private one so other Railway services can reach it over the internal
network. Generate the public domain (Settings → Networking → target port
`8080`) so `${{RAILWAY_PUBLIC_DOMAIN}}` resolves, but expect the mcp-js service
to stop with an authentication error for now. Its `mcp-v8-entrypoint` guard
requires `JWKS_URL` before starting the server.
Continue through the identity-provider steps below, set `JWKS_URL`, and redeploy;
only then is `https://<your-domain>/mcp` reachable. Your Modal token lives only
in a Railway variable — never in the JavaScript an agent submits.

## Provision an identity provider (Keycloak on Railway)

A public `/mcp` endpoint that runs arbitrary JavaScript **must** be
authenticated. mcp-v8 verifies JWT bearer tokens against a JWKS endpoint, so you
need something that issues signed tokens. This repo ships a ready-made Keycloak
realm — `keycloak/mcp-realm.json`, realm `mcp` with a confidential client
`mcp-client` — so you can stand up an issuer in one more service instead of
wiring an IdP by hand.

Before issuing production tokens, add an `oidc-audience-mapper` for
`mcp-client` so the access token contains `aud: mcp-client`.

Add a second Railway service for Keycloak. The realm is **declarative**:
importing it on every boot recreates the client with the secret supplied by the
`MCP_CLIENT_SECRET` environment variable. Keycloak's dev mode (ephemeral H2
storage) is enough here — a redeploy re-imports the same realm, and while its
**signing keys rotate on each redeploy** (so tokens must be re-minted after one),
the client id and Railway-managed secret stay stable.

The official Keycloak image has `curl` and package managers **removed**, so you
can't fetch the realm from a start command. Instead deploy from a tiny
Dockerfile that bakes the realm in at build time (Docker's `ADD` fetches the URL
during the build, where the network is available):

```dockerfile
FROM quay.io/keycloak/keycloak:26.4
ADD --chmod=444 \
  https://raw.githubusercontent.com/r33drichards/mcp-js/main/keycloak/mcp-realm.json \
  /opt/keycloak/data/import/mcp-realm.json
ENTRYPOINT ["/bin/sh", "-ec"]
CMD ["test -n \"${MCP_CLIENT_SECRET:-}\" || { echo 'MCP_CLIENT_SECRET must be set' >&2; exit 1; }; exec /opt/keycloak/bin/kc.sh start-dev --import-realm --http-port=8080"]
```

Put that Dockerfile in a repo (or a subdirectory) and point the Railway service
at it. Before the first deployment, generate a client secret locally with
`openssl rand -hex 32`, then set these variables so Keycloak trusts Railway's
TLS-terminating proxy, can bootstrap an admin user, and imports the realm with
your unique credential:

```env
KC_PROXY_HEADERS=xforwarded
KC_HTTP_ENABLED=true
KC_HOSTNAME_STRICT=false
KC_BOOTSTRAP_ADMIN_USERNAME=admin
KC_BOOTSTRAP_ADMIN_PASSWORD=<pick-a-strong-password>
MCP_CLIENT_SECRET=<paste-the-openssl-output>
```

Keep the same generated value in a password manager for minting tokens; do not
put it in the Dockerfile or commit it to the deployment repository.

The container refuses to start if `MCP_CLIENT_SECRET` is absent. Only after the
service starts successfully, generate a public domain (target port `8080`).
Keycloak is now serving the realm's JWKS at
`https://<keycloak-domain>/realms/mcp/protocol/openid-connect/certs`.

> **Not production-hardened as written.** Dev mode stores nothing durably. For
> real use, run Keycloak in production mode against a Postgres database (Railway
> provisions one in a click), establish a credential-rotation process, and
> lengthen or shorten the access-token lifespan to taste. The declarative realm
> is the starting point, not the final config.

## Require auth on the sandbox and connect Claude Code

Point mcp-v8 at Keycloak's key set and token trust domain by adding these variables to the **mcp-js**
service (from the [Deploy it to Railway](#deploy-it-to-railway) step):

```env
JWKS_URL=https://<keycloak-domain>/realms/mcp/protocol/openid-connect/certs
JWKS_ISSUER=https://<keycloak-domain>/realms/mcp
JWKS_AUDIENCE=mcp-client
JWKS_SUBJECT=b58a0271-1732-43b4-a640-1227a1b205a1
JWKS_ALGORITHM=RS256
```

The subject above is the user ID in the bundled realm. For another realm, use the subject of its service account.

> **Bring Keycloak up first.** mcp-v8 fetches the JWKS at startup and **exits if
> the endpoint is unreachable**, so confirm Keycloak is serving before you set
> this. A quick check: `curl -sf https://<keycloak-domain>/realms/mcp/protocol/openid-connect/certs`
> should return a JSON key set. Set all four `JWKS_*` values (and redeploy
> mcp-js) only after that succeeds.

With that set, mcp-v8 **enforces** auth: every request to `/mcp` *and* the HTTP
API (`/api/exec`, `/api/fs/*`) must carry a valid `Authorization: Bearer <jwt>`,
or it is rejected with `401`. With the verifier configured, the Railway
entrypoint starts the service. Read your generated client secret into a shell
variable to mint a token for this realm.

Export the provisioned secret as `MCP_CLIENT_SECRET`; keep it out of the
repository and deployment documentation.

```bash
read -rsp 'MCP client secret: ' MCP_CLIENT_SECRET && echo
TOKEN=$(curl -s \
  -X POST https://<keycloak-domain>/realms/mcp/protocol/openid-connect/token \
  -d grant_type=client_credentials \
  -d client_id=mcp-client \
  --data-urlencode "client_secret=${MCP_CLIENT_SECRET}" \
  | jq -r .access_token)
unset MCP_CLIENT_SECRET
```

Register the deployment with Claude Code, passing that token as a header (see
[Authentication](../how-to/authentication.md) for other ways to present it):

```bash
claude mcp add --transport http modal-sandbox \
  https://<your-domain>/mcp \
  --header "Authorization: Bearer ${TOKEN}"
```

Claude Code now sees `run_js` (and any [upstream MCP tools](../how-to/mcp-client.md)
you've bridged) as callable tools, and can drive Modal through the sandbox on
your behalf — GPUs, Sandboxes, and deployed Functions — with the credential
boundary intact end to end: the agent holds a short-lived JWT to reach the
sandbox, and the sandbox holds nothing; the Modal token is injected host-side
and never crosses into the isolate or back to the agent.

Access tokens are short-lived (five minutes by default), so a header captured
once will expire — re-run `claude mcp add` with a fresh `${TOKEN}` when it
lapses. Raising the lifespan in the Keycloak admin console **won't stick** in the
dev-mode setup above: the next redeploy re-imports the declarative realm and
resets it. To change it durably, set `accessTokenLifespan` in the realm JSON, or
run Keycloak in production mode against a database.

## When something goes wrong

| Symptom | Cause |
|---|---|
| `Unknown node builtin module: 'crypto'` | Old build without `node:crypto`; update mcp-v8. |
| `WebAssembly is not an object` | Heap persistence is on. Set `--heap-store none`. |
| gRPC `connect` rejected / capability disabled | No `http2` policy, or it doesn't allow the host. Scope it to `*.modal.com`, not just `api.modal.com` — some calls dial a separate input-plane host. |
| A call to `api.modal.com` works but another gRPC connect is denied | The policy (and the `--fetch-header` host) is pinned to `api.modal.com`; widen both to `*.modal.com` for the input-plane host. |
| `UNAUTHENTICATED` from Modal | Header-injection rule missing/misspelled, or token invalid. The header names must be exactly `x-modal-token-id` / `x-modal-token-secret`, and the rule host must match the request (`*.modal.com`). |
| Import fails | `--allow-external-modules` not set, or egress to esm.sh blocked by the OS sandbox or network policy. |
| `401`/`403` from `/mcp` or `/api/*` | Missing or expired bearer token, mismatched `JWKS_ISSUER`/`JWKS_AUDIENCE`/`JWKS_SUBJECT`/`JWKS_ALGORITHM`, or `JWKS_URL` doesn't point at the realm's `.../protocol/openid-connect/certs`. Mint a fresh token and compare its claims and header with the configured values. |
| Native-module load error importing `modal` | The SDK's transitive deps include a native (N-API) addon; smoke-test the import (`console.log(typeof ModalClient)`) before a real call, and confirm esm.sh egress is allowed. |
| Keycloak token request returns `invalid_client` | Wrong `client_id`/`client_secret`, or the realm didn't import — check the service logs for the `Imported realm mcp` line. |

## See also

- [HTTP/2 sessions (node:http2)](../how-to/http2.md) — the transport, per-stream
  policy, and header injection in depth.
- [Running stock @grpc/grpc-js](../how-to/http2.md#run-a-stock-grpc-client) —
  the same mechanism for any gRPC SDK.
- [ES module imports](../how-to/module-imports.md) and
  [Security policies](../how-to/policies.md).
