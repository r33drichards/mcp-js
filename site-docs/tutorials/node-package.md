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

This tutorial uses the `v0.23.2` release. Choose the tarball for the environment
where Node.js runs. Both install under the same package name.
[v0.23.2 release assets](https://github.com/r33drichards/mcp-js/releases/tag/v0.23.2)

### Alpine Linux x64 (musl)

Install `libstdc++` with `apk add --no-cache libstdc++` if your Alpine
environment lacks it.

```sh
npm install '@wholelottahoopla/mcp-js-node@https://github.com/r33drichards/mcp-js/releases/download/v0.23.2/wholelottahoopla-mcp-js-node-0.23.2-linux-x64-musl.tar.gz'
```

### Linux x64 with glibc 2.39 or newer

Run `getconf GNU_LIBC_VERSION` to check the glibc version in your Linux
environment.

```sh
npm install '@wholelottahoopla/mcp-js-node@https://github.com/r33drichards/mcp-js/releases/download/v0.23.2/wholelottahoopla-mcp-js-node-0.23.2.tar.gz'
```

For a different version, choose a release that lists the SDK asset for your
platform. [GitHub Releases](https://github.com/r33drichards/mcp-js/releases)

## 2. Run JavaScript from Node.js

Save this as `run-js.mjs` in the project directory. The `.mjs` extension lets
Node.js load the example as an ES module.

```js
import { Engine } from '@wholelottahoopla/mcp-js-node';

const engine = Engine.createStateless(64n, 5n);

try {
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

`Engine.createStateless(64n, 5n)` takes two BigInts for the guest heap limit in
MiB and the execution timeout in seconds. `callToolAsync` returns a promise
for a JSON string. For this snippet, the decoded result contains `output` and
includes an `error` string if the guest code fails.
`dispose()` shuts down the engine and releases its native handle.

## 3. Call a Node.js function from inside the engine

Save this as `wiki-search.mjs`. The `noisy` registry binds the schema and
Node.js handler for `wiki_search`. The handler validates `query` when it runs.

```js
import { Engine, createToolRuntime } from '@wholelottahoopla/mcp-js-node';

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
const engine = Engine.createStateless(64n, 5n);

try {
  const runtime = createToolRuntime(engine, { server: 'noisy', tools });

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

The pinned v0.23.2 package uses the deprecated `createToolRuntime` factory.
With a package that exports `ToolRuntimeBuilder`, import it in place of
`createToolRuntime` and use this builder chain for the same registry.

```js
const runtime = new ToolRuntimeBuilder(engine)
  .server('noisy')
  .tools(tools)
  .build();
```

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
For configuration and runtime limits, see the [native JavaScript SDK guide](../how-to/native-javascript-sdk.md).
