# Use mcp-js in a Node.js app

Install `@wholelottahoopla/mcp-js-node` to embed the mcp-js JavaScript engine in
your Node.js process. In this tutorial, you'll run a snippet and then bind a
`wiki_search` function that JavaScript running inside the engine can call. The
example searches an in-memory wiki and runs without a separate server.

## 1. Install the native package

Use Node.js 22 or newer and npm on Linux x64. Create a project directory.

```sh
mkdir mcp-js-node-demo
cd mcp-js-node-demo
npm init -y
```

Choose a [release](https://github.com/r33drichards/mcp-js/releases) with
sandboxed embedded kits and matching Node.js packages. Replace `VERSION` with
the published version without the leading `v`. Keep optional dependencies
enabled so npm installs the matching native package.

```sh
npm install --save-exact '@wholelottahoopla/mcp-js-node@VERSION'
```

Use glibc 2.39+ or Alpine with `libstdc++`. If installing from a tarball,
select the [asset for your libc](../install/github-release-packages.md#native-javascript-engine-sdk).
The old v0.23.2 tutorial used `createToolRuntime`. The following examples
use the current `ToolRuntimeBuilder`, explicit policies and sandbox query.

## 2. Run JavaScript from Node.js

Save this as `run-js.mjs` in the project directory. The `.mjs` extension lets
Node.js load the example as an ES module.

```js
import {
  Engine, EngineConfigBuilder, ExecutionLimitsBuilder,
} from '@wholelottahoopla/mcp-js-node';

const limits = new ExecutionLimitsBuilder()
  .heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build();
const engine = Engine.create(new EngineConfigBuilder()
  .limits(limits)
  .policiesJson(JSON.stringify({
    console: { pre: [{ url: 'inline:js:function pre(i) { return {allow:i.level===0} }' }] },
  }))
  .build());

try {
  if (!engine.v8SandboxEnabled()) throw new Error('Sandbox unavailable');
  const result = JSON.parse(await engine.callToolAsync(
    'run_js',
    JSON.stringify({ code: 'console.log(6 * 7)' }),
    undefined,
    undefined,
  ));

  if (result.error !== undefined) {
    throw new Error(result.error);
  }

  console.log(result.output.trimEnd());
} finally {
  engine.dispose();
}
```

Run `node run-js.mjs`. It prints `42`.

The limits are BigInts for the heap in MiB and the deadline in seconds.
The console policy grants level-zero writes so the guest can use `console.log`. `callToolAsync` returns a promise
for a JSON string. For this snippet, the decoded result contains `output` and
includes an `error` string if the guest code fails.
`dispose()` shuts down the engine and releases its native handle.

## 3. Call a Node.js function from inside the engine

Save this as `wiki-search.mjs`. The `noisy` registry binds the schema and
Node.js handler for `wiki_search`. The handler validates `query` when it runs.

```js
import {
  Engine, EngineConfigBuilder, ExecutionLimitsBuilder, ToolRuntimeBuilder,
} from '@wholelottahoopla/mcp-js-node';

const pages = [
  { page: 'Laser Cutter', url: 'https://wiki.example/Laser_Cutter' },
];
const tools = {
  wiki_search: {
    description: 'Search the wiki by page title',
    inputSchema: {
      type: 'object',
      properties: { query: { type: 'string', minLength: 1 } },
      required: ['query'],
    },
    run({ query }, signal) {
      signal.throwIfAborted();
      if (typeof query !== 'string' || query.trim() === '') {
        throw new Error('Expected a nonempty query');
      }
      const term = query.trim().toLowerCase();
      return pages.find(({ page }) => page.toLowerCase().includes(term)) ?? null;
    },
  },
};
const limits = new ExecutionLimitsBuilder()
  .heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build();
const engine = Engine.create(new EngineConfigBuilder()
  .limits(limits)
  .policiesJson(JSON.stringify({
    console: { pre: [{ url: 'inline:js:function pre(i) { return {allow:i.level===0} }' }] },
    mcp_tools: { pre: [{
      url: 'inline:js:function pre(i) { return {allow:i.server==="noisy" && i.tool==="wiki_search"} }',
    }] },
  }))
  .build());

try {
  const runtime = new ToolRuntimeBuilder(engine)
    .server('noisy')
    .tools(tools)
    .build();

  const [stub] = runtime.listTools();
  console.log(stub.name);

  const result = await runtime.runJs(`
    const reply = await mcp.callTool('noisy', 'wiki_search', { query: 'laser' });
    const match = JSON.parse(reply.content[0].text);
    console.log(match?.page ?? 'No match');
  `);

  if (result.status !== 'completed') {
    throw new Error(result.error ?? `run_js ended with status ${result.status}`);
  }

  console.log(result.output.trimEnd());
} finally {
  engine.dispose();
}
```

Run `node wiki-search.mjs`. It prints the discovery stub name and the page
title returned by the handler.

```text
runjs__noisy__wiki_search
Laser Cutter
```

`runtime.runJs` returns a parsed execution result. Inside the guest code,
`mcp.callTool` returns an MCP result whose first text block contains the
handler's JSON response. Try changing `laser` to `missing` to see `No match`.

The registry makes the function available and the `mcp_tools` policy
permits the specific server and tool. Change the tool name in the policy
only, then rerun the script to see the guest call denied. Restore the name
before continuing.

## 4. Connect the runtime to an agent

Advertise the stub names, descriptions, and schemas from `runtime.listTools()`
alongside an application `run_js` tool that accepts a `code` string. When a
model calls a discovery stub such as `runjs__noisy__wiki_search`, return
`runtime.stubInstructions(name, args)` as the tool response. It shows the model
how to call the original tool from JavaScript. When the model calls `run_js`,
pass its code to `runtime.runJs(code)` and return the execution output or error.

For a long-running app, reuse the engine and dispose of it at shutdown. Bind a
registry per request if the available tools depend on request permissions.
Pass the request's abort signal as the second argument to `runtime.runJs` for
cancellation. The host handler receives a signal it can pass to work it starts.
See [host tools and cancellation](../how-to/native-javascript-sdk.md),
[host and guest execution](../concepts/node-sdk.md), the
[Node.js API](../reference/node-sdk.md) and
[runtime limits and overhead](../reference/embedded-runtime.md).
