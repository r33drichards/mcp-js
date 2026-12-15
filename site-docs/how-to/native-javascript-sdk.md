# Embed the Node.js SDK

Use `@wholelottahoopla/mcp-js-node` to execute guest JavaScript inside your Node.js
application. It loads the native engine through UniFFI; the separate
`@wholelottahoopla/mcp-js-client` package is an HTTP client for a running server.

For a complete npm project and a host-tool walkthrough, follow
[Use mcp-js in a Node.js app](../tutorials/node-package.md). The
[Node.js reference](../reference/node-sdk.md) lists the entry points.
Check the [runtime limits and overhead](../reference/embedded-runtime.md)
when sizing a deployment.

## Install the package for your host

Choose a published GitHub release containing SDK assets and replace `VERSION`
with its version, including a prerelease suffix when applicable:

```bash
npm install '@wholelottahoopla/mcp-js-node@https://github.com/r33drichards/mcp-js/releases/download/vVERSION/wholelottahoopla-mcp-js-node-VERSION.tar.gz'
```

The standard native asset targets Linux x64 with glibc 2.39 or newer. For Alpine
x64, select a release containing the musl asset explicitly:

```bash
bun add '@wholelottahoopla/mcp-js-node@https://github.com/r33drichards/mcp-js/releases/download/vVERSION/wholelottahoopla-mcp-js-node-VERSION-linux-x64-musl.tar.gz'
```

The Node package targets Node.js 22+. The musl packaging check also exercises
Node and Bun in Alpine. These assets do not establish native macOS, Windows,
ARM64, iOS, or Android SDK support. Server-binary platforms are a separate matrix.

## Run code and dispose the engine

```javascript
import { Engine } from '@wholelottahoopla/mcp-js-node';

const engine = Engine.createStateless(64n, 5n);
try {
  if (!engine.v8SandboxEnabled()) throw new Error('Sandbox unavailable');
  const result = JSON.parse(await engine.callToolAsync(
    'run_js', JSON.stringify({ code: "if (6 * 7 !== 42) throw Error('bad total')" }),
    undefined, undefined,
  ));
  if (result.error) throw new Error(result.error);
  console.log('Calculation passed');
} finally {
  engine.dispose();
}
```

`callToolAsync` returns a Promise without blocking the Node event loop.
`callTool` is synchronous and blocks the caller. Both use the engine's normal
limits and error/result contracts. Explicit disposal shuts down the engine and
releases its native handle; repeating it is safe.

## Supply host tools to guest code

Configure the hook and register the handler on a stateless engine.
This policy permits `console.log` and the `echo` tool on the `host` registry.
Keep these grants under application control.

```javascript
import {
  Engine, EngineConfigBuilder, ExecutionLimitsBuilder, ToolRuntimeBuilder,
} from '@wholelottahoopla/mcp-js-node';

const limits = new ExecutionLimitsBuilder()
  .heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build();
const engine = Engine.create(new EngineConfigBuilder()
  .limits(limits)
  .policiesJson(JSON.stringify({
    console: { pre: [{ url: 'inline:js:function pre(i) { return {allow:i.level===0} }' }] },
    mcp_tools: { pre: [{
      url: 'inline:js:function pre(i) { return {allow:i.server==="host" && i.tool==="echo"} }',
    }] },
  }))
  .build());
try {
  const runtime = new ToolRuntimeBuilder(engine)
    .server('host')
    .registerTool('echo', {
      description: 'Echo a message',
      inputSchema: {
        type: 'object',
        properties: { message: { type: 'string' } },
        required: ['message'],
      },
      run({ message }) {
        if (typeof message !== 'string') throw new Error('Expected a string');
        return { message };
      },
    })
    .build();
  const result = await runtime.runJs(`
    const reply = await mcp.callTool('host', 'echo', { message: 'hello' });
    console.log(JSON.parse(reply.content[0].text).message);
  `);
  if (result.error) throw new Error(result.error);
  console.log(result.output.trim());
} finally {
  engine.dispose();
}
```

Set the guest server name and register tools with their schemas and handlers.
You can also supply a complete registry with `.tools(registry)`. Call `.build()`
to validate the configuration and get a runtime bound to the engine. The
setters return new builders so you can reuse a configuration as a starting point.

The wrapper allocates a separate request channel per run, with at most 32 host
calls. The per-message limit on serialized host-tool arguments and responses
defaults to 256 KiB. Use `.maxPayloadBytes(bytes)` to override it in UTF-8 bytes.
Validate inputs and enforce application permissions in the handler. A handler
receives an `AbortSignal`.
`runtime.runJs(code, signal)` supports cancellation. An abort does not undo an
external effect already performed by a handler.

`runtime.listTools()` returns discovery stubs. The wrapper requires an engine
without heap snapshots. A run with host tools sees only its host catalog.
It cannot call a connected server on a miss or access its content.

Configure authorization through `policiesJson` as above or supply the
`mcp_tools` entry separately via `mcpToolsPoliciesJson`. Define a category
once. See [how host calls work](../concepts/node-sdk.md) and the
[complete SDK configuration](https://github.com/r33drichards/mcp-js/blob/main/node/README.md).
The standalone server checks [`mcp_proxy` hooks](mcp-client.md#control-proxy-access-with-hooks)
separately for proxy requests.

## Build and validate a package

Use the current [SDK build recipe](https://github.com/r33drichards/mcp-js/blob/main/node/README.md#build-and-validate).
Both Linux x64 variants use the patched V8 Sandbox. A cold build compiles V8.
Set `MCP_JS_V8_BUNDLE` to the extracted glibc or musl release kit to reuse it.
Before opening existing heaps, follow the
[upgrade guide](embedded-runtime.md#migrate-legacy-heaps).
The musl recipe is `node/scripts/package-musl.sh`. Packaging validates ELF
architecture/dependencies, rejects Nix-store RPATHs, installs outside the source
checkout, and runs real guest code and host tools. Do not bypass those checks.

## Source

- [Host wrapper](https://github.com/r33drichards/mcp-js/blob/main/node/src/tool-runtime.ts)
- [Engine disposal](https://github.com/r33drichards/mcp-js/blob/main/node/src/engine-dispose.ts)
- [Host channel](https://github.com/r33drichards/mcp-js/blob/main/server/src/engine/host_tools.rs)
- [Consumer tests](https://github.com/r33drichards/mcp-js/blob/main/node/tests/consumer.mjs)
