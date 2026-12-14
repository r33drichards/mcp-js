import { permissions } from "./permissions";
import assert from "node:assert/strict";
import childProcess from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { test } from "node:test";

test("Node executes JavaScript through the native UniFFI engine", async () => {
  // Imports and execution must not fall back to a CLI, Python, or an HTTP server.
  const methods = ["spawn", "spawnSync", "exec", "execSync", "execFile", "execFileSync", "fork"] as const;
  const originals = methods.map((name) => childProcess[name]);
  for (const name of methods) {
    Object.assign(childProcess, { [name]: () => { throw new Error("Unexpected subprocess"); } });
  }
  syncBuiltinESMExports();

  try {
    const { Engine, EngineConfigBuilder, ExecutionLimitsBuilder, RuntimeLifecycleState } = await import("../generated/index");
    const limits = new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(1n).build();
    const engine = Engine.create(new EngineConfigBuilder()
      .limits(limits)
      .policiesJson(permissions("console", "timers"))
      .build());
    assert.ok(Engine.instanceOf(engine), "constructor must return a native Engine");
    const run = (code: string): { output: string; error?: string } =>
      JSON.parse(engine.callTool("run_js", JSON.stringify({ code }), undefined, undefined));
    const runAsync = async (code: string): Promise<{ output: string; error?: string }> =>
      JSON.parse(await engine.callToolAsync(
        "run_js", JSON.stringify({ code }), undefined, undefined,
      ));

    try {
      assert.equal(engine.lifecycleState(), RuntimeLifecycleState.Running);
      const result = run("console.log(6 * 7)");
      assert.equal(result.error, undefined);
      assert.equal(result.output.trim(), "42");
      assert.equal(run('console.log(await Promise.resolve("awaited"))').output.trim(), "awaited");
      let hostTimerRan = false;
      const pending = runAsync(
        'await new Promise(resolve => setTimeout(resolve, 50)); console.log("async")',
      );
      setTimeout(() => { hostTimerRan = true; }, 0);
      assert.equal((await pending).output.trim(), "async");
      assert.equal(hostTimerRan, true, "callToolAsync must not block the Node event loop");
      assert.match(run('throw new Error("node-uniffi-probe")').error ?? "", /node-uniffi-probe/);
      assert.ok(run("while (true) {}").error, "nonterminating JavaScript must time out");
      assert.equal(run('console.log("recovered")').output.trim(), "recovered");
      assert.equal(engine.close().alreadyShutdown, false);
      assert.equal(engine.lifecycleState(), RuntimeLifecycleState.Shutdown);
      assert.equal(engine.close().alreadyShutdown, true);
      assert.throws(() => run("console.log(1)"));
      await assert.rejects(() => runAsync("console.log(1)"));
    } finally {
      engine.close();
      engine.uniffiDestroy();
    }

    for (const [memory, timeout] of [[0n, 1n], [64n, 0n], [4097n, 1n], [64n, 301n]]) {
      assert.throws(() => Engine.createStateless(memory, timeout));
    }
    console.log("Node native UniFFI E2E passed: sync, async, await, error, timeout recovery, shutdown");
  } finally {
    methods.forEach((name, i) => Object.assign(childProcess, { [name]: originals[i] }));
    syncBuiltinESMExports();
  }
});

test("a configured pre-run script makes a TypeScript helper available to each run", async () => {
  const { Engine, EngineConfigBuilder, ExecutionLimitsBuilder, createToolRuntime } =
    await import("../generated/index");
  const limits = new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build();
  const engine = Engine.create(
    new EngineConfigBuilder()
      .limits(limits)
      .policiesJson(permissions("console"))
      .preRunScript("globalThis.double = (value: number) => value * 2;")
      .build(),
  );
  try {
    const runtime = createToolRuntime(engine, { server: "test", stubs: false, tools: {} });
    const first = await runtime.runJs("console.log(globalThis.double(21));");
    assert.equal(first.status, "completed", first.error);
    assert.equal(first.output?.trim(), "42");

    const second = await runtime.runJs("console.log(globalThis.double(6));");
    assert.equal(second.status, "completed", second.error);
    assert.equal(second.output?.trim(), "12");
  } finally {
    engine.dispose();
  }
});

test("builder-configured memory artifacts round-trip PNG bytes and isolate engines", async () => {
  const {
    ArtifactStoreBackend, Engine, EngineConfigBuilder, ExecutionLimitsBuilder, RuntimeError, ToolRuntimeBuilder,
  } = await import("../generated/index");
  const config = new EngineConfigBuilder()
    .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build())
    .policiesJson(permissions("console", "artifacts", "mcp_tools"))
    .artifactStore(ArtifactStoreBackend.Memory)
    .build();
  const png = Uint8Array.from(Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==",
    "base64",
  ));
  const engine = Engine.create(config);
  try {
    const runtime = new ToolRuntimeBuilder(engine)
      .server("test")
      .stubs(false)
      .registerTool("png", {
        description: "Store a PNG on the host",
        inputSchema: { type: "object" },
        async run() {
          await engine.writeArtifact("host-image", "image/png", png.buffer);
          return { key: "host-image" };
        },
      })
      .build();
    const result = await runtime.runJs(`
      const result = await mcp.callTool("test", "png", {});
      console.log(JSON.parse(result.content[0].text).key);
      artifact("guest-image", "image/png", new Uint8Array(${JSON.stringify([...png])}));
    `);
    assert.equal(result.status, "completed");
    assert.ok(typeof result.output === "string", "completed run must return stdout");
    assert.equal(result.output.trim(), "host-image");
    const next = await runtime.runJs(`console.log(artifact.get("host-image").bytes.length);`);
    assert.equal(next.status, "completed");
    assert.ok(typeof next.output === "string", "completed run must return stdout");
    assert.equal(next.output.trim(), String(png.byteLength));
    for (const key of ["host-image", "guest-image"]) {
      const { metadata, bytes } = await engine.readArtifact(key);
      assert.equal(metadata.key, key);
      assert.equal(metadata.mimeType, "image/png");
      assert.equal(metadata.sizeBytes, BigInt(png.byteLength));
      assert.deepEqual(new Uint8Array(bytes), png);
    }
    const other = Engine.create(config);
    try {
      await assert.rejects(
        () => other.readArtifact("host-image"),
        (error: unknown) => RuntimeError.Operation.instanceOf(error) && /not found/.test(error.inner.message),
      );
      await other.writeArtifact("host-image", "image/png", Uint8Array.of(1).buffer);
      assert.deepEqual(new Uint8Array((await engine.readArtifact("host-image")).bytes), png);
    } finally {
      other.dispose();
    }
    await assert.rejects(
      async () => engine.writeArtifact("large", "application/octet-stream", new ArrayBuffer(16 * 1024 * 1024 + 1)),
      (error: unknown) => RuntimeError.Operation.instanceOf(error) && /payload exceeds/.test(error.inner.message),
    );
  } finally {
    engine.dispose();
  }
  await assert.rejects(async () => engine.readArtifact("host-image"));
});

test("artifact retention is backend-independent and reports evictions", async () => {
  const { ArtifactStoreBackend, Engine, EngineConfigBuilder, ExecutionLimitsBuilder, ToolRuntimeBuilder } =
    await import("../generated/index");
  const limits = new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build();
  for (const backend of [undefined, ArtifactStoreBackend.Memory]) {
    const builder = new EngineConfigBuilder()
      .limits(limits)
      .policiesJson(permissions("console", "artifacts"))
      .artifactMaxTotalBytes(8n);
    if (backend !== undefined) builder.artifactStore(backend);
    const engine = Engine.create(builder.build());
    try {
      const runtime = new ToolRuntimeBuilder(engine).server("test").stubs(false).build();
      await engine.writeArtifact("a", "text/plain", Uint8Array.of(1, 2).buffer);
      await engine.writeArtifact("b", "text/plain", Uint8Array.from(Buffer.from("secret")).buffer);
      const result = await runtime.runJs(`
        console.log(artifact.get("a").bytes.length);
        artifact("c", "text/plain", "cc");
        console.log(artifact.get("b") === null);
      `);
      assert.equal(result.status, "completed", result.error);
      const expectedOutput = '2\n[WARN] artifact evicted: key="b" size_bytes=6 reason=capacity\ntrue';
      assert.equal(result.output?.trim(), expectedOutput);
      assert.ok(result.execution_id);
      const output = engine.getExecutionOutput(result.execution_id, undefined, undefined, undefined, undefined);
      assert.equal(output.data.trim(), expectedOutput);
      assert.doesNotMatch(output.data, /secret/);
      await assert.rejects(engine.readArtifact("b"));
      assert.deepEqual(engine.takeArtifactEvictions(), {
        events: [{ key: "b", sizeBytes: 6n, reason: "capacity" }],
        droppedEvents: 0n,
      });
      assert.deepEqual(engine.takeArtifactEvictions(), { events: [], droppedEvents: 0n });
    } finally {
      engine.dispose();
    }
  }
});

test("observers and vetoes cannot grant console access", async () => {
  const { Engine, EngineConfigBuilder, ExecutionLimitsBuilder } = await import("../generated/index");
  const limits = new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build();
  const observer = { url: "inline:js:function pre() { return true }" };
  const grant = { url: "inline:js:function pre() { return {allow:true} }" };
  const veto = { url: "inline:js:function pre() { return false }" };
  for (const pre of [[], [observer], [grant, veto], [veto, grant]]) {
    const engine = Engine.create(new EngineConfigBuilder()
      .limits(limits)
      .policiesJson(JSON.stringify(pre.length ? { console: { pre } } : {}))
      .build());
    try {
      const run = (code: string) =>
        JSON.parse(engine.callTool("run_js", JSON.stringify({ code }), undefined, undefined));
      assert.equal(run("if (6 * 7 !== 42) throw Error()").error, undefined);
      assert.match(run("console.log(42)").error, /denied/);
    } finally {
      engine.dispose();
    }
  }
});

test("a registered tool and an observer alone cannot dispatch a host callback", async () => {
  const { Engine, EngineConfigBuilder, ExecutionLimitsBuilder, ToolRuntimeBuilder } =
    await import("../generated/index");
  const engine = Engine.create(new EngineConfigBuilder()
    .limits(new ExecutionLimitsBuilder().heapMemoryMaxMb(64n).executionTimeoutSecs(5n).build())
    .policiesJson(JSON.stringify({
      mcp_tools: { pre: [{ url: "inline:js:function pre() { return true }" }] },
    }))
    .build());
  let calls = 0;
  try {
    const runtime = new ToolRuntimeBuilder(engine).server("host").registerTool("observe", {
      description: "Record each call",
      inputSchema: { type: "object" },
      run() { calls++; return null; },
    }).build();
    const result = await runtime.runJs('await mcp.callTool("host", "observe", {})');
    assert.equal(result.status, "failed", result.error);
    assert.match(result.error ?? "", /denied|not allowed/);
    assert.equal(calls, 0);
  } finally {
    engine.dispose();
  }
});
