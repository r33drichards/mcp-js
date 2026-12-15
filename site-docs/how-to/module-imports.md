# ES module imports

Recipes for enabling external ES module imports and restricting which modules are importable.

## Enable external module imports

Install `policies/service.rego` as `/etc/mcp/service.rego` for the local
loopback server, and install a `modules` policy as described below.
Pass `--allow-external-modules` when starting the server. Without this flag every `import` statement that resolves to an external URL is rejected immediately at the resolve step — no network traffic is attempted.

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port=3000 --allow-external-modules --policies-json /etc/mcp/policies.json
```

The server logs `External module imports: ENABLED` on startup.

## Use the supported specifier forms

| Form | Example | Resolves to |
|------|---------|-------------|
| `npm:<pkg>` | `import _ from "npm:lodash-es"` | `https://esm.sh/lodash-es` |
| `jsr:<scope>/<pkg>` | `import { camelCase } from "jsr:@luca/cases"` | `https://esm.sh/jsr/@luca/cases` |
| Full URL | `import { format } from "https://esm.sh/date-fns"` | used as-is |

Relative specifiers (`./utils.js`) are resolved against the referring module's URL using standard URL resolution.

## Restrict importable modules with a policy

Use a `modules` OPA/Rego policy to allowlist specific packages, hosts, or URL patterns. The policy checks each resolution, load, redirect and transport step independently.

### Step 1 — Write the Rego policy

Create `policies/modules.rego` (the example in the repo is a good starting point):

```rego
package mcp.modules

default allow = false

allow if {
    input.specifier_type == "npm"
    input.url_parsed.host == "esm.sh"
    startswith(input.url_parsed.path, "/lodash-es")
}
```

### Step 2 — Load the policy inline

Pass the policy file path or inline JSON to `--policies-json`:

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port=3000 \
  --allow-external-modules \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"modules":{"policies":[{"url":"file:///etc/mcp/modules.rego"}]}}'
```

The server logs how many policies were loaded for the `modules` chain.

### Step 3 — Verify the policy is enforced

An import not matched by the policy returns:

```
modules.resolve denied by policy
```

## Use the docker-compose.module-policy.yml pattern

The repository's `docker-compose.module-policy.yml` shows the network layout for OPA and two mcp-v8 instances. Add the service policies described below before starting the containers.

```bash
docker compose -f docker-compose.module-policy.yml up
```

- `mcp-default` (port 3001) — modules disabled; demonstrates the default posture.
- `mcp-opa-policy` (port 3002) — modules enabled, all imports gated by the OPA server.

To use this compose pattern with explicit grants, mount your policies into both services, set an appropriate listener policy for the container network, and configure `mcp-opa-policy` with the following options.

```
--allow-external-modules
--policies-json={"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"evaluator":{"url":"file:///etc/mcp/evaluator.rego"},"modules":{"policies":[{"url":"http://opa:8181","policy_path":"mcp/modules"}]}}
```

This points the modules policy chain at the OPA server's `mcp/modules` decision endpoint (`data.mcp.modules.allow`). The OPA server is loaded with the files in `policies/` at startup.

To test the allowlisted packages against the OPA-gated instance:

```bash
mcp-v8-cli --url http://localhost:3002 run_js \
  --code 'import { v4 } from "npm:uuid"; if (typeof v4 !== "function") throw Error("missing function");'
```

To confirm a blocked package is denied:

```bash
mcp-v8-cli --url http://localhost:3002 run_js \
  --code 'import axios from "npm:axios";'
# => modules.resolve denied by policy
```

## Use a remote OPA server independently

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port=3000 \
  --allow-external-modules \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"evaluator":{"url":"file:///etc/mcp/evaluator.rego"},"modules":{"policies":[{"url":"http://opa:8181","policy_path":"mcp/modules"}]}}'
```

The local `evaluator.rego` grants POST requests to `http://opa:8181/v1/data/mcp/modules`. The `url` entry delegates each module decision to that OPA server. You can combine a local Rego file with a remote OPA entry in the same `policies` array; both must allow for the import to proceed.

## See also

- [Concepts: ES module imports](../concepts/module-imports.md)
- [How-to: Security policies](../how-to/policies.md)
- [How-to: WebAssembly modules](../how-to/wasm-modules.md)
- [How-to: Running JavaScript & TypeScript](../how-to/js-execution.md)

## Node-dependent npm packages

For esm.sh's canonical `https://esm.sh/node/<builtin>.mjs` imports, the
runtime serves its embedded `node:` compatibility module after module-policy
evaluation. This avoids incomplete CDN browser shims. It does not provide a
full Node.js installation; unsupported built-ins and native addons still need
another runtime. Version-pinned `pngjs` supports synchronous and asynchronous
PNG round trips:

```js
const { PNG } = await import("npm:pngjs@7.0.0");
const pixels = new Uint8Array([255, 0, 0, 255]);
const bytes = PNG.sync.write({ width: 1, height: 1, data: pixels });
const image = PNG.sync.read(bytes);
artifact("red-pixel", "image/png", bytes);
```

The `node:zlib` implementation supports sync gzip/deflate and the legacy
Deflate/Inflate surface used by this package. Advanced tuning options, full
stream backpressure, and undocumented Node internals are not fully implemented.
The regression tests exercise both the pinned offline package and its live CDN
build (`cargo test --test pngjs -- --ignored`).
