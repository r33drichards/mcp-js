# @wholelottahoopla/mcp-js-node

Native embedded mcp-js engine for Node.js 22+, using the pinned `@ubjs/node`
Node-API runtime. This is an ESM package with JavaScript and TypeScript
declarations, not an HTTP client, Python bridge, or runtime CLI wrapper.

## Supported target and release status

Release packages target **Linux x64**. The glibc build requires glibc 2.39
or newer. The musl build supports Alpine. The npm SDK declares optional
dependencies on the glibc and musl packages at its own version. npm and Bun
install the native package for the target, and the SDK loads it at runtime.
The GitHub release assets each include their native library. Tagged builds
use the tag version.

Colocated loading makes the package movable; it does **not** make the shared
library self-contained. The engine still needs compatible libc and any
other ELF dependencies on the consumer host. The glibc build targets
Ubuntu 24.04. The musl release is tested in the Bun Alpine image. A source
build using Nix can carry Nix-store RPATHs and dependencies. `prepack` rejects
all RPATH/RUNPATH entries, path-based DT_NEEDED entries, Nix-store resolutions,
and unresolved dependencies. Such a build is not release-ready. Rebuild for
the intended distribution baseline or deliberately stage compatible dependencies
with appropriate licensing, then rerun all gates. Do not bypass the checks with
`--ignore-scripts`; removing RPATH alone does not establish portability.

## Install

Replace `VERSION` with the published version. The SDK with platform packages
uses the same dependency on glibc Linux and Alpine.

```sh
npm install '@wholelottahoopla/mcp-js-node@VERSION'
```

### GitHub Releases

On a release that includes SDK assets, replace `VERSION` with the version
listed on the release, including any prerelease suffix:

```sh
npm install '@wholelottahoopla/mcp-js-node@https://github.com/r33drichards/mcp-js/releases/download/vVERSION/wholelottahoopla-mcp-js-node-VERSION.tar.gz'
```

For Alpine on x64, select the musl asset explicitly:

```sh
bun add '@wholelottahoopla/mcp-js-node@https://github.com/r33drichards/mcp-js/releases/download/vVERSION/wholelottahoopla-mcp-js-node-VERSION-linux-x64-musl.tar.gz'
```

The package embeds the engine in-process through UniFFI. For remote execution, use the
[HTTP client](../clients/typescript/README.md) together with a server.

The default Linux x64 packages require a full V8 Sandbox reservation.
Use `engine.v8SandboxEnabled()` to check the linked engine. Before upgrading
persistent stores, follow the [legacy heap migration guide](https://github.com/r33drichards/mcp-js/blob/main/docs/embedded-v8-sandbox/README.md#upgrade-existing-heaps).
Use a process boundary if fatal V8 errors must never terminate the host.

## Build and validate

To build the musl asset on a Linux x64 host with Nix, Node.js, and Docker:

```sh
npm ci --include=dev --prefix node
bash node/scripts/package-musl.sh release-artifacts
```

This builds the patched musl V8 archive and matching Rust bindings, then packs and
installs the SDK inside Alpine. Both Node.js and Bun must execute JavaScript
and call a host tool successfully before the script copies out the tarball.

### glibc

From the repository root on Linux x64, run the commands below. Set
`MCP_JS_V8_BUNDLE` to a matching extracted release kit to skip the V8
source build on either target.

```sh
nix develop --command bash scripts/build-embedded.sh
nix develop --command bash node/scripts/build-bindgen.sh
npm ci --include=dev --prefix node
npm run test:unit --prefix node
nix develop --command bash node/scripts/generate.sh \
  target/embedded/release/libmcp_v8_uniffi.so
npm run typecheck --prefix node
timeout 90s npm test --prefix node
nix develop --command npm run build --prefix node
# Run outside nix develop, with readelf/ldd available on the target host:
npm run test:package --prefix node
# Keep a tarball only after the checks above pass:
(cd node && npm pack)
```

Generation clears stale generated/dist outputs and copies the real shared
library next to generated sources. The build compiles ESM and declarations,
fixes generator-emitted extensionless imports for Node ESM, and copies the
library into `dist/`. Neither generated source nor build output is committed.
`prepack` refuses missing/non-x64/non-ELF binaries and additionally invokes the
real engine API, so a file with a plausible header is not enough. The package
allowlist includes only `dist/`, README, package metadata and the root AGPL
license (copied verbatim to `node/LICENSE`). Build and pack require the source
checkout; consumers do not run a native compilation or install hook.

The tarball test accepts both legacy array and npm 12 package-keyed `pack
--json` output, checks payload contents, installs in an unrelated temporary
directory without install scripts, typechecks a NodeNext consumer, hides the
checkout's generated/dist directories, and executes JavaScript via the installed
package without tsx. A hard deadline catches crashes/hangs; there is no mock
native success path. CI retains the original full native lifecycle E2E test
and adds these packaging checks. Unit tests alone are not native validation.

## API

```js
import { Engine } from '@wholelottahoopla/mcp-js-node';

const engine = Engine.createStateless(64n, 1n);
try {
  const result = JSON.parse(await engine.callToolAsync(
    "run_js", JSON.stringify({ code: "if (6 * 7 !== 42) throw Error('unexpected product')" }),
    undefined, undefined,
  ));
  console.log(result.error ?? "Calculation passed");
} finally {
  engine.dispose();
}
```

The engine permits pure computation with an empty policy map. Use
`EngineConfigBuilder.policiesJson(JSON.stringify(policies))` to configure
[per-operation hooks](https://r33drichards.github.io/mcp-js/concepts/hooks/).
Keep the policy map under host control. A pre hook must return
`{ allow: true }` to grant permission. Returning `true` only observes.

`engine.dispose()` shuts down the runtime and releases the native handle.
Call it when your application is finished with the engine. Repeated calls are safe.

`callToolAsync` returns a Promise and does not block the Node event loop. The
same positional arguments are accepted by synchronous `callTool`, which is
useful in scripts but blocks the host thread. The native engine awaits Promises
in the executed JavaScript. Execution errors and deadlines are returned in
JSON; native API failures reject the Promise (or throw from `callTool`).

## Bind host tools to guest JavaScript

Pass the engine to `ToolRuntimeBuilder`, set the guest server name with
`.server(name)`, and register each host tool with `.registerTool(name, tool)`.
Use `.tools(registry)` to set a complete registry of schemas and handlers.
Set any discovery or payload options before calling `.build()` to validate and
bind the runtime. Each setter returns a new builder, so you can derive different
runtimes from a shared configuration.

`createToolRuntime(engine, config)` is deprecated. To migrate an existing
registry, start with `new ToolRuntimeBuilder(engine).server(config.server).tools(config.tools)`,
apply any optional settings with the matching setters, and call `.build()`.

Reuse the wrapper for calls that share the same permissions. For an app with
request-specific tools, create one wrapper per request. Each run has its own
request channel and can make up to 32 host tool calls. Internally,
`runJs` uses `ToolCallRequestBuilder` to attach that channel to the regular
`run_js` request and submits it through `engine.invokeTool(request)`.
Each tool handler receives
an AbortSignal that is aborted when the run ends. Pass an AbortSignal as the
second argument to `runJs` to cancel the execution. Validate arguments and
enforce permissions in the handler.

```js
import {
  Engine, EngineConfigBuilder, ExecutionLimitsBuilder, ToolRuntimeBuilder,
} from '@wholelottahoopla/mcp-js-node';

const config = new EngineConfigBuilder()
  .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build())
  .policiesJson(JSON.stringify({
    console: { pre: [{ url: 'inline:js:function pre(i){return {allow:i.operation==="write"}}' }] },
    mcp_tools: { pre: [{ url: 'inline:js:function pre(i){return {allow:i.server==="host" && i.tool==="echo"}}' }] },
  }))
  .build();
const engine = Engine.create(config);
try {
  const runtime = new ToolRuntimeBuilder(engine)
    .server("host")
    .registerTool("echo", {
      description: "Echo a message",
      inputSchema: {
        type: "object",
        properties: { message: { type: "string" } },
        required: ["message"],
      },
      run({ message }) {
        if (typeof message !== "string") {
          throw new Error("Expected a message string");
        }
        return { message };
      },
    })
    .build();

  // Advertise these discovery stubs alongside your model's run_js tool.
  console.log(runtime.listTools());

  const result = await runtime.runJs(`
    const reply = await mcp.callTool("host", "echo", { message: "hello" });
    console.log(JSON.parse(reply.content[0].text).message);
  `);
  console.log(result.output);
} finally {
  engine.dispose();
}
```

Guest discovery with `mcp.listTools("host")` needs a separate grant for
`list_tools` with `server_name` set to `host`. The stub
definitions use the server's stub format and default `runjs__` prefix. Call
`.stubs(false)` to hide them, or call `.stubPrefix(prefix)` to change the prefix.
`runtime.stubInstructions(name, args)` returns the server-style redirect for a
direct call to a known stub. The wrapper requires an engine without heap
snapshots. For a run with host tools, the host supplies the entire guest
MCP catalog. A missing tool never falls through to a connected server,
and connected resource, skill and prompt methods are unavailable.
Serialized host-tool arguments and responses are limited to 256 KiB each by
default. Use `.maxPayloadBytes(8 * 1024 * 1024)` to set an 8 MiB limit in UTF-8 bytes.
Keep the limit as low as the application's data allows. The override does not
change the 32-call budget, artifact limits, or engine memory limits.

To use the same MCP authorization and hooks as the standalone server, set
`EngineConfigBuilder.mcpToolsPoliciesJson(JSON.stringify(config))`. Pass the
contents of the server's `mcp_tools` config entry. The shared chain runs the
pre-hooks and policy before dispatch, and post-hooks can redact or change the
MCP result. The same setting also accepts the server's layered `stack` form.
The standalone server uses [`mcp_proxy` hooks](https://github.com/r33drichards/mcp-js/blob/main/site-docs/how-to/mcp-client.md#control-proxy-access-with-hooks)
for connected content and native proxy requests. A host-tool run always
uses its own catalog.

```js
const config = new EngineConfigBuilder()
  .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build())
  .mcpToolsPoliciesJson(JSON.stringify({
    policies: [{ url: "file:///etc/mcp/mcp_tools.rego" }],
  }))
  .build();
const engine = Engine.create(config);
```

## Binary artifacts

The embedded engine can store images or other binary data without passing them
through JSON. Host tools can return just a key; the host reads the original bytes
with `readArtifact`. Guest code can also write to the same store with
`artifact(key, mime, bytes)`.

Configure the backend on the normal engine builder. If `artifactStore` is unset,
the engine uses its existing runtime blob backend.

```ts
import {
  ArtifactStoreBackend, Engine, EngineConfigBuilder, ExecutionLimitsBuilder, ToolRuntimeBuilder,
} from "@wholelottahoopla/mcp-js-node";

async function imageForModel(png: ArrayBuffer) {
  const config = new EngineConfigBuilder()
    .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(30n).build())
    .policiesJson(JSON.stringify({
      console: { pre: [{ url: 'inline:js:function pre(i){return {allow:i.operation==="write"}}' }] },
      mcp_tools: { pre: [{ url: 'inline:js:function pre(i){return {allow:i.server==="images" && i.tool==="chart"}}' }] },
      artifacts: { pre: [{ url: 'inline:js:function pre(i){return {allow:["read","write","meta"].includes(i.operation)}}' }] },
    }))
    .artifactStore(ArtifactStoreBackend.Memory)
    .build();
  const engine = Engine.create(config);
  try {
    const runtime = new ToolRuntimeBuilder(engine)
      .server("images")
      .stubs(false)
      .registerTool("chart", {
        description: "Return the artifact key for the chart",
        inputSchema: { type: "object" },
        async run() {
          const { key } = await engine.writeArtifact("chart", "image/png", png);
          return { key };
        },
      })
      .build();
    const result = await runtime.runJs(`
      const reply = await mcp.callTool("images", "chart", {});
      console.log(JSON.parse(reply.content[0].text).key);
    `);
    if (result.status !== "completed") throw new Error(result.error ?? result.status);
    const { metadata, bytes } = await engine.readArtifact(result.output.trim());
    return {
      type: "image_url",
      image_url: { url: `data:${metadata.mimeType};base64,${Buffer.from(bytes).toString("base64")}` },
    };
  } finally {
    engine.dispose();
  }
}
```

The memory backend holds artifact bytes in memory and uses temporary artifact
metadata. It does not change the backing store for console output, heap
snapshots, or filesystem snapshots. Keys live as long as the engine. Reuse an
engine across calls when you want to share keys; create separate engines when
you need independent key spaces. No separate scope API is needed. Bytes already
read remain yours after disposal. The 16 MiB limit is per artifact, not a total
memory budget. This API does not automatically attach artifacts to `run_js`
results.

To opt into LRU retention, set `artifactMaxTotalBytes(16n * 1024n * 1024n)`
on the engine builder. This works with either the inherited artifact backend
or `ArtifactStoreBackend.Memory`. Reads and successful writes refresh recency;
listing does not. Evicted keys are no longer readable. An artifact larger than
the whole budget is rejected before evicting anything; a zero-byte artifact
counts as one byte. The existing per-artifact maximum is unchanged.

Poll `engine.takeArtifactEvictions()` for `{ events, droppedEvents }`. Each
event reports `key`, `sizeBytes`, and `reason: "capacity"`, without payloads.
The poll drains the newest 128 events and reports how many older events were
dropped. A guest write that evicts an artifact also adds a metadata-only warning
to that `run_js` execution’s captured stderr (or its merged execution output
with a `[WARN]` prefix). An embedded host write without a guest execution logs
to the host instead. Reading stdout/stderr does not drain the event queue.
The in-memory override reclaims private unreferenced bytes immediately.
Persistent backends retain read/write recency across engine restarts and remove
the evicted key, but leave shared content-addressed blobs to their existing
reclamation policy. The budget is for a single owning embedded engine, not a
quota coordinated across independent servers.

## Configuring an engine

`Engine.create(config)` takes an `EngineConfig` assembled with builders. Every
configuration record has a `<Record>Builder` with chainable setters and a
`build()` that throws `RuntimeError.MissingRequiredField` naming the first
unset required field, the same shape in every generated language:

```ts
const config = new EngineConfigBuilder()
  .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build())
  .policiesJson(JSON.stringify({
    service: { policies: [{ url: "file:///etc/mcp/service.rego" }] },
    runtime: { policies: [{ url: "file:///etc/mcp/runtime.rego" }] },
    fs_snapshot: { policies: [{ url: "file:///etc/mcp/fs_snapshot.rego" }] },
  }))
  .dataDir("/var/lib/pi/mcp-js")                         // omit for a temporary directory
  .filesystem(new FilesystemAccessBuilder().policiesJson(policies).build())
  .heapStore(new BlobStoreBuilder().backend(StoreBackend.Directory).build())
  .fsSnapshotStore(new BlobStoreBuilder().backend(StoreBackend.Directory).build())
  .build();
const engine = Engine.create(config);
```

The persistent example needs separate approvals for backend access
(`service`), session and heap operations (`runtime`), and snapshot operations
(`fs_snapshot`). Configure each category once. For example, omit
`filesystem` from the JSON map when using `FilesystemAccessBuilder`.

The axes are independent, as they are for the server: limits are required;
`filesystem` enables hook-gated `fs.*` and the native `fs*` methods; `heapStore`
enables V8 heap persistence (`run_js` accepts and reports content-addressed
`heap` hashes); `fsSnapshotStore` enables content-addressed filesystem
snapshots with labels; `wasmModules` pre-loads WebAssembly modules as globals. Directory stores default to paths under `dataDir`; S3
stores take a `bucket` and an optional cache `path`, and both axes must share
them. WASM modules cannot be combined with heap persistence: heap snapshots
bake compiled modules in, so `create` rejects `wasmModules` together with
`heapStore`.
`createStateless(...)` and `createWithFilesystem(...)` remain as conveniences
over `create`.

## Host filesystem access

`Engine.createWithFilesystem(heapMb, timeoutSecs, filesystemJson)` enables
hook/policy-gated host filesystem access and nothing else (no subprocess,
network, or module imports). `filesystemJson` is the `filesystem` entry of
`--policies-json`, so `policies`, `pre` hooks, and `stack` layers behave
exactly as they do for the server; a configuration without any of them is
rejected. Guest code then has `fs.*`, and the same engine exposes typed
native methods that run through the same hook chain, with no JavaScript
evaluation, no JSON or base64 encoding of file bytes, and structured errors:

```ts
const engine = Engine.createWithFilesystem(64n, 5n, JSON.stringify({
  policies: [{ url: "file:///etc/policies/filesystem.rego" }],
}));
await engine.fsWriteFile("/work/data.bin", new Uint8Array([1, 2, 3]));
const bytes = new Uint8Array(await engine.fsReadFile("/work/data.bin"));
const text = await engine.fsReadTextFile("/work/notes.txt");
const stat = await engine.fsStat("/work/notes.txt"); // { kind, size, readonly, mode, modifiedMs }
const names = await engine.fsReadDir("/work");
await engine.fsAppendFile("/work/notes.txt", new TextEncoder().encode("\n"));
await engine.fsMakeDir("/work/out", true);
await engine.fsRename("/work/notes.txt", "/work/out/notes.txt");
await engine.fsRemove("/work/out", true);
await engine.fsExists("/work/out"); // false
```

`fsLstat`, `fsReadLink`, `fsReadFileRange(path, offset, maxBytes)` for paging
through large files, and `fsCanonicalPath` (gated as a `stat`) complete the set. A pre hook that rewrites `path`
or `destination` applies to native calls exactly as to guest `fs.*` calls.
Failures reject with `RuntimeError.FileSystem`, carrying a `kind`
(`NotFound`, `PermissionDenied`, `AlreadyExists`, `NotDirectory`,
`IsDirectory`, `NotEmpty`, `InvalidData`, `NotSupported`, `Other`) and the
same message the guest wrapper would report, including its Node-style code
token. Engines created with `createStateless` reject native filesystem calls;
`hostFilesystemEnabled()` reports which kind you have. Overlay-backed
(session snapshot) engines are not supported by the native methods.

`tests/filesystem.test.ts` covers policy denial, hook-only configuration with a
path rewrite, guest/native parity on the same bytes, and each typed failure.

### Session file views

`engine.fsView(session)` returns an `FsView` with the same methods (`readFile`,
`readFileRange`, `readTextFile`, `writeFile`, `appendFile`, `stat`, `lstat`,
`readDir`, `readLink`, `canonicalPath`, `makeDir`, `remove`, `rename`,
`exists`). `fsView(undefined)` is the host filesystem; the engine's `fs*`
methods are shortcuts for it. `fsView("my-session")` is that session's
filesystem snapshot on an engine with `fsSnapshotStore`: the same snapshot
`run_js` mounts when called with that session id (the third `callToolAsync`
argument), so a native write is visible to the next run and a guest write to
the next native read. Each mutating call folds the change into a new snapshot
recorded in the session log with the session's current heap, exactly as a run
does; `listSessionSnapshots(session)` shows the chain. Binding a client session
to engine state therefore needs only the session name: `run_js` resumes the
latest heap and snapshot from the session log, and `awaitExecution(id)` returns
the heap and fs ids an execution produced when a caller submits through the
execution API instead.

## Generator compatibility and licensing

The generator is pinned at `0f7fc67e8dd98ad43af3787d45c3c570d469a145`
(upstream release `0.31.0-5`), with matching `@ubjs/core` and `@ubjs/node`.
Verified in that commit: `crates/ubrn_cli/src/napi/generate.rs` defines
`--lib-colocated`; `wrapper-ffi-player.ts` emits `resolveLibPath` with
`callerUrl: import.meta.url` and no absolute override; the runtime's
`runtimes/napi/typescript/src/resolve-lib.ts` resolves the platform library
beside that caller. No unsupported generator flags are assumed.

`patches/ubrn-uniffi-0.32.patch` adapts the generator and lockfile to the engine's
UniFFI 0.32 metadata APIs while preserving ABI contract/checksum validation.
Box/Set types remain explicitly unsupported. This patch modifies MPL-2.0
upstream source and retains its notices. The engine/package uses the root
AGPL-3.0 license; dependencies retain their own licenses.
