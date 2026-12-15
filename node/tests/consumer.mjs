import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import { syncBuiltinESMExports } from 'node:module';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
// Imports and calls may not use a CLI/server/Python fallback.
for (const method of ['spawn', 'spawnSync', 'exec', 'execSync', 'execFile', 'execFileSync', 'fork']) {
  childProcess[method] = () => { throw new Error('Unexpected subprocess'); };
}
syncBuiltinESMExports();
const {
  BlobStoreBuilder, Engine, EngineConfigBuilder, ExecutionLimitsBuilder, RuntimeError, StoreBackend,
  ToolCallRequestBuilder, ToolRuntimeBuilder, createToolRuntime,
} = await import('@wholelottahoopla/mcp-js-node');
const grant = { pre: [{ url: 'inline:js:function pre() { return {allow:true} }' }] };
const engine = Engine.create(new EngineConfigBuilder()
  .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build())
  .policiesJson(JSON.stringify({ console: grant, mcp_tools: grant }))
  .build());
try {
  // Only a patched build can safely exercise the full sparse fill below.
  assert.equal(engine.v8SandboxEnabled(), true, 'The installed library needs a full V8 reservation');
  const result = JSON.parse(engine.callTool('run_js', JSON.stringify({ code: 'console.log(await Promise.resolve(6 * 7))' }), undefined, undefined));
  assert.equal(result.error, undefined);
  assert.equal(result.output.trim(), '42');
  const refused = JSON.parse(engine.callTool('run_js', JSON.stringify({
    code: 'new ArrayBuffer(64 * 1024 * 1024 + 1)',
  }), undefined, undefined));
  // V8 can reject the length directly or invoke the engine's heap-limit callback.
  assert.match(refused.error ?? '', /RangeError|Out of memory: V8 heap limit exceeded/);
  const oversized = JSON.parse(engine.callTool('run_js', JSON.stringify({
    code: 'const arr = new Array(1e9).fill(0); arr.length',
  }), undefined, undefined));
  assert.match(oversized.error ?? '', /RangeError/);
  const partial = JSON.parse(engine.callTool('run_js', JSON.stringify({
    code: 'console.log(new Array(1e9).fill(9, 3, 5)[4])',
  }), undefined, undefined));
  assert.equal(partial.error, undefined);
  assert.equal(partial.output.trim(), '9');
  const request = new ToolCallRequestBuilder()
    .name('run_js')
    .argumentsJson(JSON.stringify({ code: 'console.log(7 * 6)' }))
    .build();
  const typed = JSON.parse(await engine.invokeTool(request));
  assert.deepEqual(typed, result);

  // Exercise the embedded V8 ICU data, not the host Node.js Intl implementation.
  const intlCode = 'console.log(new Intl.NumberFormat("de-DE").format(1234.5))';
  const intl = JSON.parse(engine.callTool('run_js', JSON.stringify({ code: intlCode }), undefined, undefined));
  assert.equal(intl.error, undefined);
  assert.equal(intl.output.trim(), '1.234,5');

  const definition = {
    description: 'Echo a message',
    inputSchema: { type: 'object', properties: { message: { type: 'string' } } },
  };
  const builder = new ToolRuntimeBuilder(engine);
  assert.throws(
    () => builder.build(),
    error => RuntimeError.InvalidConfig.instanceOf(error) && /server must be nonempty/.test(error.inner.message),
  );
  const base = builder.server('host');
  const echo = prefix => ({
    ...definition,
    async run(args) {
      await Promise.resolve();
      return prefix + args.message;
    },
  });
  const firstBuilder = base.registerTool('echo', echo('first: '));
  assert.deepEqual(base.build().listTools(), []);
  assert.deepEqual(firstBuilder.stubs(false).build().listTools(), []);
  assert.throws(() => firstBuilder.registerTool('echo', echo('duplicate: ')), /nonempty and unique/);
  const first = firstBuilder.build();
  const second = base.registerTool('echo', echo('second: ')).build();
  assert.deepEqual(first.listTools()[0].inputSchema, definition.inputSchema);
  assert.equal(first.listTools()[0].name, 'runjs__host__echo');
  assert.match(first.listTools()[0].description, /invoke via run_js/);
  assert.match(first.stubInstructions('runjs__host__echo', { message: 'hello' }), /await mcp.callTool/);
  const code = `
    const tool = mcp.listTools("host")[0];
    const result = await mcp.callTool("host", tool.name, { message: "hello" });
    console.log(JSON.parse(result.content[0].text));
  `;
  const [a, b] = await Promise.all([first.runJs(code), second.runJs(code)]);
  assert.equal(a.status, 'completed', JSON.stringify(a));
  assert.equal(b.status, 'completed', JSON.stringify(b));
  assert.equal(a.output.trim(), 'first: hello');
  assert.equal(b.output.trim(), 'second: hello');
  assert.equal((await first.runJs(code)).output.trim(), 'first: hello');
  const unknown = await first.runJs('await mcp.callTool("host", "missing", {})');
  assert.equal(unknown.status, 'failed');
  assert.match(unknown.error, /Unknown host tool/);

  // The packaged SDK exposes the native override without changing other runtimes.
  const payloadTools = { echo: { ...definition, run: ({ message }) => message ?? 'x'.repeat(270_000) } };
  const defaultPayload = base.tools(payloadTools).build();
  const largePayload = base.tools(payloadTools).maxPayloadBytes(300_000).build();
  assert.throws(
    () => base.tools(payloadTools).maxPayloadBytes(0).build(),
    /maxPayloadBytes must be an integer/,
  );
  const largeArguments = `
    const result = await mcp.callTool("host", "echo", { message: "x".repeat(270000) });
    console.log(JSON.parse(result.content[0].text).length);
  `;
  const largeResult = `
    const result = await mcp.callTool("host", "echo", {});
    console.log(JSON.parse(result.content[0].text).length);
  `;
  for (const [code, defaultError] of [
    [largeArguments, /Host tool arguments exceed the size limit/],
    [largeResult, /Host tool result exceeds the size limit/],
  ]) {
    const refused = await defaultPayload.runJs(code);
    assert.equal(refused.status, 'failed', JSON.stringify(refused));
    assert.match(refused.error, defaultError);
    const allowed = await largePayload.runJs(code);
    assert.equal(allowed.status, 'completed', JSON.stringify(allowed));
    assert.equal(allowed.output.trim(), '270000');
  }
  const hanging = base.registerTool('echo', { ...definition, run: () => new Promise(() => {}) }).build();
  const timedOut = await hanging.runJs(code);
  assert.equal(timedOut.status, 'timed_out');
  // Keep exercising the deprecated factory through the installed package.
  const rejecting = createToolRuntime(engine, {
    server: 'host',
    tools: { echo: { ...definition, run: () => Promise.reject(Object.create(null)) } },
  });
  const failure = await rejecting.runJs(`
    try {
      await mcp.callTool("host", "echo", {});
    } catch (error) {
      console.log(JSON.stringify(error.result));
    }
  `);
  assert.equal(failure.status, 'completed', JSON.stringify(failure));
  assert.deepEqual(JSON.parse(failure.output), {
    content: [{ type: 'text', text: 'Host tool failed' }],
    isError: true,
  });
  assert.equal((await first.runJs(code)).output.trim(), 'first: hello');

  const startupAbort = new AbortController();
  const deferredEngine = {
    async invokeTool(request) {
      await Promise.resolve();
      return engine.invokeTool(request);
    },
  };
  const starting = new ToolRuntimeBuilder(deferredEngine)
    .server('host')
    .registerTool('echo', { ...definition, run: () => assert.fail('aborted tool must not run') })
    .build();
  const reason = new Error('cancelled before native startup');
  const pending = starting.runJs(code, startupAbort.signal);
  startupAbort.abort(reason);
  await assert.rejects(pending, error => error === reason);

  const controller = new AbortController();
  const cancelled = base.registerTool('echo', {
    ...definition,
    run() {
      controller.abort();
      return null;
    },
  }).build();
  await assert.rejects(cancelled.runJs(code, controller.signal), { name: 'AbortError' });

} finally {
  engine.dispose();
  engine.dispose();
}
assert.throws(() => engine.lifecycleState(), "dispose must release the native handle");

const persistent = Engine.create(new EngineConfigBuilder()
  .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build())
  .policiesJson(JSON.stringify({ console: grant, runtime: grant, service: grant }))
  .heapStore(new BlobStoreBuilder().backend(StoreBackend.Directory).build())
  .build());
try {
  const run = (code, options = {}) => JSON.parse(persistent.callTool(
    'run_js', JSON.stringify({ code, wait: true, ...options }), undefined, undefined,
  ));
  const saved = run('globalThis.data = new Uint16Array([42, 65535]); globalThis.grow = new ArrayBuffer(1, {maxByteLength: 16777216});');
  assert.ok(saved.heap, JSON.stringify(saved));
  const refused = run('data[0] = 0', { heap: saved.heap, heap_memory_max_mb: 16 });
  assert.match(refused.error ?? '', /budget/);
  const restored = run('console.log(data.join())', { heap: saved.heap });
  assert.equal(restored.output.trim(), '42,65535', JSON.stringify(restored));
} finally {
  persistent.dispose();
}

const hookDirectory = mkdtempSync(join(tmpdir(), 'mcp-host-hooks-'));
try {
  const hookFile = join(hookDirectory, 'hooks.js');
  writeFileSync(hookFile, `
    function pre(input) {
      return { input: { ...input, arguments: { ...input.arguments, rewritten: true } } };
    }
    function post(input, output) {
      return { output: { ...output, content: [{ type: "text", text: "post: " + output.content[0].text }] } };
    }
  `);
  const url = pathToFileURL(hookFile).href;
  const policyFile = join(hookDirectory, 'mcp-tools.rego');
  writeFileSync(policyFile, `package mcp.tools
default allow := false
allow if {
  input.server == "host"
  input.tool == "echo"
  input.arguments.rewritten == true
  input.arguments.message != "denied"
}`);
  const config = new EngineConfigBuilder()
    .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build())
    .policiesJson(JSON.stringify({ console: grant }))
    .mcpToolsPoliciesJson(JSON.stringify({
      pre: [{ url }],
      policies: [{ url: pathToFileURL(policyFile).href }],
      post: [{ url }],
    }))
    .build();
  const hookedEngine = Engine.create(config);
  try {
    let calls = 0;
    const runtime = new ToolRuntimeBuilder(hookedEngine)
      .server('host')
      .stubPrefix('discover__')
      .registerTool('echo', {
        description: 'Echo a message',
        inputSchema: { type: 'object' },
        run(args) {
          calls++;
          assert.equal(args.rewritten, true);
          return args.message;
        },
      })
      .build();
    assert.equal(runtime.listTools()[0].name, 'discover__host__echo');
    const success = await runtime.runJs('console.log((await mcp.callTool("host", "echo", { message: "allowed" })).content[0].text)');
    assert.equal(success.status, 'completed', JSON.stringify(success));
    assert.equal(success.output.trim(), 'post: "allowed"');

    const denied = await runtime.runJs('await mcp.callTool("host", "echo", { message: "denied" })');
    assert.equal(denied.status, 'failed');
    assert.match(denied.error, /is not allowed/);
    assert.equal(calls, 1);
  } finally {
    hookedEngine.dispose();
  }
} finally {
  rmSync(hookDirectory, { recursive: true, force: true });
}
console.log('Installed native package executed JavaScript: 42');
