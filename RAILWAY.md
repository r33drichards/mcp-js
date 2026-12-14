# Deploying mcp-v8 on Railway

This repo ships a [`railway.json`](./railway.json) config-as-code file, so a
Railway service pointed at this repository builds from the [`Dockerfile`](./Dockerfile)
and health-checks the public `GET /api-doc/openapi.json` route. The image requires JWT verification on Railway from the first startup, including
while the service is private. This page covers the one-off deploy,
plus the recipe for packaging it as a reusable [Railway
template](https://docs.railway.com/templates/create).

<!-- Once the template is created and published, put the real template code in
     this button link (https://railway.com/new/template/<CODE>) and mirror it in
     the README. -->
[![Deploy on Railway](https://railway.com/button.svg)](https://railway.com/new/template)

## What you get

A single service running the mcp-v8 server over Streamable HTTP:

- **MCP endpoint** — `POST https://<your-domain>/mcp`
- **REST sidecar** — `POST https://<your-domain>/api/exec`, plus the
  `/api/executions`, `/api/fs/...` and `/docs` routes
- **Authenticated public access** — the Railway entrypoint requires
  `JWKS_URL` before starting the server
- **Durable state** — a Railway volume mounted at `/data` holds heap
  snapshots, the persistent `/work` filesystem, and the session/execution
  database, so agent state survives redeploys
- **Sandboxed by default** — scripts already run in a V8 isolate with no
  network, filesystem, or subprocess ops; the variables below additionally
  confine the whole server process with the kernel-enforced
  [OS sandbox](https://r33drichards.github.io/mcp-js/how-to/os-sandbox/)
  (Landlock), locking filesystem access down to the server's own storage
  and config paths while leaving networking open

Railway injects `PORT`; the Docker image folds it into `--http-port`
automatically, so no start command is needed. Its entrypoint recognizes Railway through the platform-provided
`RAILWAY_PROJECT_ID` or `RAILWAY_PUBLIC_DOMAIN`. The image also sets
`MCP_V8_ALLOWED_HOSTS=*`, which the variables below narrow back down to the
service's own Railway domains.

## Configure service permissions

The Dockerfile installs a published server binary and bakes a packaged
default policy map at `/etc/mcp-v8/policies.json` (the loopback/stdio
development profile plus a wildcard-listener grant), which the entrypoint
passes unless you supply your own. For a public Railway service, replace it
with a map scoped to your deployment: mount it over
`/etc/mcp-v8/policies.json` or put the complete JSON in
`MCP_V8_POLICIES_JSON` with local `inline:rego:` policies. Keep the map and
its referenced files outside guest-writable directories.

Start with the [development policy](./policies/service.rego) and save an
adapted copy at `/etc/mcp-v8/service.rego`. Replace the loopback checks in
`transport.resolve` and `transport.bind` with the configured host and exact
listener address, such as `0.0.0.0` and `0.0.0.0:8080`. Use the actual
numeric Railway port. Retain the local storage, ownership and worker checks.
Add this rule for the exact origin of the issuer's key endpoint.

```rego
allow if {
    input.caller == "service"
    input.operation == "identity.jwks"
    input.metadata.origin == "https://issuer.example.org"
}
```

For the console example and local heap and session operations, use this map.

```json
{
  "service": {"policies":[{"url":"file:///etc/mcp-v8/service.rego"}]},
  "runtime": {"pre":[{"url":"inline:js:function pre(i) { return {allow: ['loadHeap','saveHeap','readSession','appendSession'].includes(i.operation)} }"}]},
  "console": {"pre":[{"url":"inline:js:function pre(i) { return {allow: i.level === 0} }"}]}
}
```

The OpenAPI health check verifies startup. Run the authenticated execution
example below to verify the guest permissions.

## One-off deploy (no template)

1. **New Project → Deploy from GitHub repo** and pick this repository
   (or your fork). `railway.json` supplies the builder, healthcheck, and
   restart policy.
2. **Attach a volume**: right-click the service → **Attach Volume**, mount
   path `/data`.
3. **Set variables** (Variables tab → Raw Editor):

   ```env
   RAILWAY_RUN_UID=0
   MCP_V8_POLICIES_JSON=/etc/mcp-v8/policies.json
   MCP_V8_HEAP_STORE=dir
   MCP_V8_HEAP_DIR=/data/heaps
   MCP_V8_FS_STORE=none
   MCP_V8_SESSION_DB_PATH=/data/sessions
   MCP_V8_ALLOWED_HOSTS=${{RAILWAY_PUBLIC_DOMAIN}},${{RAILWAY_PRIVATE_DOMAIN}}
   MCP_V8_SANDBOX_MANIFEST={"version":"0.1.0","network":{"mode":"unrestricted"}}
   JWKS_URL=https://<issuer-domain>/.well-known/jwks.json
   JWKS_ISSUER=https://<issuer-domain>
   JWKS_AUDIENCE=<service-audience>
   JWKS_SUBJECT=<owner-subject>
   JWKS_ALGORITHM=RS256
   ```

   Provision the identity provider first and use its actual JWKS endpoint. The
   server fetches this URL before it listens and exits if the key set is not
   reachable or usable. Configure a nonempty filesystem policy before enabling
   persistent guest files with `MCP_V8_FS_STORE=dir` and `MCP_V8_FS_DIR=/data/fs`.
4. Deploy while the service is private. The healthcheck confirms the server and
   JWKS verifier initialized successfully without exposing an execution route.
5. **Enable public networking only after auth is configured**: Settings tab →
   Networking → Generate Domain (target port 8080, or leave it to detect
   `PORT`). The running server already requires signed tokens.
6. Mint a JWT from the configured issuer, then connect a client:

   ```bash
   TOKEN=<jwt-from-your-issuer>
   claude mcp add --transport http js https://<your-domain>/mcp \
     --header "Authorization: Bearer ${TOKEN}"
   ```

   or exercise the REST sidecar directly:

   ```bash
   curl -X POST https://<your-domain>/api/exec \
     -H "Authorization: Bearer ${TOKEN}" \
     -H 'Content-Type: application/javascript' \
     --data-binary 'console.log([1,2,3].map(x => x * 2))'
   ```

## Creating the template

Railway templates are composed in the dashboard, not from a file in the repo —
see [Create a Template](https://docs.railway.com/templates/create). From your
workspace's **Templates** page, click **New Template**, then:

1. **Add a service** with source repo `https://github.com/r33drichards/mcp-js`
   (append `/tree/<branch>` to pin a branch; default is `main`).
2. **Variables tab** — add the variables from the table below, with
   descriptions so deployers know what each one does.
3. **Settings tab** — leave **Public Networking** disabled. The healthcheck path
   and restart policy come from `railway.json`, so they don't need to be set
   here.
4. **Right-click the service → Attach Volume**, mount path `/data`.
5. **Create Template**, then optionally
   [publish it](https://docs.railway.com/templates/publish-and-share) to the
   marketplace and drop the resulting template code into the deploy button at
   the top of this file and in the README.

The deployed service is private by default. A deployer who needs a public
endpoint must set `JWKS_URL` and then generate a domain; the image independently
enforces that ordering at startup.

### Template variables

| Variable | Value | Why |
| --- | --- | --- |
| `MCP_V8_POLICIES_JSON` | `/etc/mcp-v8/policies.json` | Provision the complete [policy map](#configure-service-permissions) inside the container. |
| `RAILWAY_RUN_UID` | `0` | Railway mounts volumes owned by `root`; the image runs as a non-root user, so without this the server cannot write to `/data`. |
| `MCP_V8_HEAP_STORE` | `dir` | Persist V8 heap snapshots (stateful mode) instead of the default no-persistence mode. |
| `MCP_V8_HEAP_DIR` | `/data/heaps` | Keep heap snapshots on the volume. |
| `MCP_V8_FS_STORE` | `none` | To persist guest files, configure a nonempty filesystem policy and select `dir`. |
| `MCP_V8_FS_DIR` | `/data/fs` | Keep `/work` snapshots on the volume. |
| `MCP_V8_SESSION_DB_PATH` | `/data/sessions` | Session log + async-execution registry on the volume (default is `/tmp`, which is wiped on redeploy). |
| `MCP_V8_ALLOWED_HOSTS` | `${{RAILWAY_PUBLIC_DOMAIN}},${{RAILWAY_PRIVATE_DOMAIN}}` | Narrows the image's `*` Host allowlist to the domains Railway actually serves, restoring DNS-rebinding protection on `/mcp`. |
| `MCP_V8_SANDBOX_MANIFEST` | `{"version":"0.1.0","network":{"mode":"unrestricted"}}` | Confines the whole server process with the kernel-enforced [OS sandbox](https://r33drichards.github.io/mcp-js/how-to/os-sandbox/) (Landlock): filesystem access is limited to the server's own storage/config paths — the `/data` directories are granted automatically — while networking stays open so features that dial out (`JWKS_URL`, `fetch()` policies, S3 stores) keep working. |
| `JWKS_URL` | *(no default)* | Required for Railway service startup. Set it to an HTTPS OIDC JWKS endpoint (for example, a Keycloak certs URL) so `/mcp` and `/api/*` require a valid bearer token. |
| `MCP_V8_RAILWAY_ALLOW_UNAUTHENTICATED` | *(no default)* | Emergency acknowledgement for a disposable public experiment. The only accepted value is `I_ACKNOWLEDGE_THIS_PUBLIC_SERVICE_RUNS_UNTRUSTED_CODE`; never set it on a reusable template. |
| `JWKS_ISSUER` | *(required with `JWKS_URL`)* | Exact `iss` claim expected from the identity provider. |
| `JWKS_AUDIENCE` | *(required with `JWKS_URL`)* | Service audience required in each token's `aud` claim. |
| `JWKS_SUBJECT` | *(required with `JWKS_URL`)* | Exact owner required in each token's `sub` claim. |
| `JWKS_ALGORITHM` | *(required with `JWKS_URL`)* | Allowed JWT signature algorithm, such as `RS256`. |

Notes:

- Heap persistence uses a V8 `SnapshotCreator` isolate, which disables
  WebAssembly — drop the three heap/fs variables (and the volume) for a
  stateless, WASM-capable deployment.
- **Network restrictions apply alongside policies.** The default above leaves
  the OS network `unrestricted`. JWKS, S3, fetch, remote OPA, external modules
  and upstream MCP connections still need their own explicit grants.
  To lock egress down, switch to
  `{"version":"0.1.0","network":{"mode":"blocked"}}` (nothing dials out) or
  allow HTTPS only with
  `{"version":"0.1.0","network":{"mode":"blocked","ports":{"connect":[443]}}}`.
  A blocked manifest silently wins over a feature that dials out: the server
  warns at startup and the feature fails at runtime.
- **The OS sandbox fails closed.** The filesystem-only default needs Linux
  5.13+ with Landlock enabled in the runtime's kernel; the port-scoped
  variants above need 6.7+. If Railway's runtime cannot enforce the composed
  set, the deploy aborts with `Landlock not available ...` instead of running
  unconfined — check the deploy logs on a first-boot crash, and only then
  decide whether to remove `MCP_V8_SANDBOX_MANIFEST` and fall back to
  isolate-level sandboxing. For further in-process lockdown, the optional
  `MCP_V8_HARDEN_*` [hardening flags](https://r33drichards.github.io/mcp-js/reference/cli-flags/)
  are also available.
- **Authenticated startup.** Railway deployments require `JWKS_URL`, `JWKS_ISSUER`, `JWKS_AUDIENCE` and `JWKS_ALGORITHM` before
  listening, including private services that may gain a public route later. A disposable public experiment can use
  the exact acknowledgement value in the table, but this deliberately cannot
  be enabled by an empty or truthy default. Prefer [private
  networking](https://docs.railway.com/networking/private-networking) whenever
  Internet access is unnecessary.

### Marketplace overview copy

Ready-to-paste overview for the publish form, following Railway's
[template best practices](https://docs.railway.com/templates/best-practices):

> # Deploy and Host mcp-v8 with Railway
>
> mcp-v8 is a Model Context Protocol server, written in Rust, that gives AI
> agents a sandboxed JavaScript/TypeScript runtime. Instead of dozens of
> narrow tools, the agent gets one `run_js` tool and writes code — looping,
> branching, and transforming data — with durable V8 heap snapshots between
> calls.
>
> ## About Hosting mcp-v8
>
> Hosting mcp-v8 means running a single Rust binary that serves the MCP
> Streamable HTTP endpoint at `/mcp` and a REST sidecar at `/api/exec`. This
> template installs the latest server release binary with Docker, attaches a volume at
> `/data` for heap snapshots, the persistent `/work` filesystem, and the
> session database, and health-checks the public OpenAPI route. Railway injects
> `PORT` automatically; host-header protection is scoped to the service's
> Railway domains. Railway deployments require an HTTPS JWKS endpoint, exact issuer, audience and algorithm from
> the first startup. The template deploys
> sandboxed by default: a kernel-enforced (Landlock) OS sandbox restricts the
> process's filesystem access to its own storage paths. JWT auth protects every
> public execution route.
>
> ## Common Use Cases
>
> - Give Claude, Cursor, or any MCP client a remote code-execution tool
> - Token-efficient data transformation instead of long tool-call chains
> - Durable agent state via heap snapshots that survive redeploys
> - A REST endpoint for running untrusted JavaScript from your own backend
>
> ## Dependencies for mcp-v8 Hosting
>
> - A volume for persistent heaps, filesystem snapshots, and sessions
> - An MCP client (Claude Code, Claude Desktop, Cursor, ...) or any HTTP client
>
> ### Deployment Dependencies
>
> - [Documentation](https://r33drichards.github.io/mcp-js/)
> - [Source repository](https://github.com/r33drichards/mcp-js)
> - [Model Context Protocol](https://modelcontextprotocol.io)
>
> ### Why Deploy mcp-v8 on Railway?
>
> Railway is a singular platform to deploy your infrastructure stack. Railway
> will host your infrastructure so you don't have to deal with configuration,
> while allowing you to vertically and horizontally scale it.
>
> By deploying mcp-v8 on Railway, you are one step closer to supporting a
> complete full-stack application with minimal burden. Host your servers,
> databases, AI agents, and more on Railway.
