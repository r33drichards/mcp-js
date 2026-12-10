import { HostToolRun, ToolCallRequestBuilder, hostToolStubInstructions, hostToolStubs, type EngineLike } from "./index.js";

export interface HostTool {
  description: string;
  inputSchema: Record<string, unknown>;
  run(args: Record<string, unknown>, signal: AbortSignal): unknown;
}

export interface ToolRuntimeConfig {
  readonly server: string;
  readonly tools: Readonly<Record<string, HostTool>>;
  readonly stubs?: boolean;
  readonly stubPrefix?: string;
  /** Max UTF-8 bytes per serialized host-tool request or response. Default: 256 KiB. */
  readonly maxPayloadBytes?: number;
}

export interface ToolRuntimeResult {
  status?: string;
  output?: string;
  output_truncated?: boolean;
  error?: string;
  wait_timed_out?: boolean;
  execution_id?: string;
}

/** Configure host tools for an engine. Each setter returns a new builder. */
export class ToolRuntimeBuilder {
  readonly #engine: EngineLike;
  #config: ToolRuntimeConfig = { server: "", tools: {} };

  constructor(engine: EngineLike) {
    this.#engine = engine;
  }

  #with(changes: Partial<ToolRuntimeConfig>): ToolRuntimeBuilder {
    const builder = new ToolRuntimeBuilder(this.#engine);
    builder.#config = { ...this.#config, ...changes };
    return builder;
  }

  server(name: string): ToolRuntimeBuilder {
    return this.#with({ server: name });
  }

  /** Replace the current tool registry. */
  tools(tools: ToolRuntimeConfig["tools"]): ToolRuntimeBuilder {
    return this.#with({ tools: { ...tools } });
  }

  registerTool(name: string, tool: HostTool): ToolRuntimeBuilder {
    if (!name || Object.hasOwn(this.#config.tools, name)) {
      throw new Error(`Host tool name must be nonempty and unique: ${name}`);
    }
    return this.#with({ tools: { ...this.#config.tools, [name]: tool } });
  }

  stubs(enabled: boolean): ToolRuntimeBuilder {
    return this.#with({ stubs: enabled });
  }

  stubPrefix(prefix: string): ToolRuntimeBuilder {
    return this.#with({ stubPrefix: prefix });
  }

  /** Set the per-message UTF-8 limit for host tools. Default: 256 KiB. */
  maxPayloadBytes(bytes: number): ToolRuntimeBuilder {
    return this.#with({ maxPayloadBytes: bytes });
  }

  /** Validate and bind the registry. Each execution gets a separate channel. */
  build() {
    return bindToolRuntime(this.#engine, this.#config);
  }
}

function formatToolError(error: unknown): string {
  try {
    const message = error instanceof Error ? error.message : error;
    return String(message);
  } catch {
    return "Host tool failed";
  }
}

/** @deprecated Use {@link ToolRuntimeBuilder} and call `build()` instead. */
export function createToolRuntime(engine: EngineLike, config: ToolRuntimeConfig) {
  return bindToolRuntime(engine, config);
}

function bindToolRuntime(engine: EngineLike, config: ToolRuntimeConfig) {
  const { server, maxPayloadBytes } = config;
  if (maxPayloadBytes !== undefined &&
      (!Number.isInteger(maxPayloadBytes) || maxPayloadBytes < 1 || maxPayloadBytes > 0xffffffff)) {
    throw new RangeError("maxPayloadBytes must be an integer from 1 to 4294967295");
  }
  const handlers = new Map<string, HostTool["run"]>();
  const definitions = Object.entries(config.tools).map(([name, { description, inputSchema, run }]) => {
    handlers.set(name, run);
    return { name, description, inputSchemaJson: JSON.stringify(inputSchema) };
  });

  const stubs = hostToolStubs(server, definitions, config.stubPrefix);
  const exposedStubs = config.stubs === false ? [] : stubs;
  const stubTargets = new Map(exposedStubs.map((stub, index) => [stub.name, definitions[index].name]));

  return {
    listTools() {
      return exposedStubs.map(stub => ({
        name: stub.name,
        description: stub.description ?? "",
        inputSchema: JSON.parse(stub.inputSchemaJson) as Record<string, unknown>,
      }));
    },
    stubInstructions(name: string, args: Record<string, unknown>): string | undefined {
      const tool = stubTargets.get(name);
      if (tool === undefined) return undefined;
      return hostToolStubInstructions(server, tool, JSON.stringify(args));
    },
    async runJs(code: string, signal?: AbortSignal): Promise<ToolRuntimeResult> {
      signal?.throwIfAborted();
      const channel = (maxPayloadBytes === undefined
        ? HostToolRun.create(server, definitions)
        : HostToolRun.createWithMaxPayloadBytes(server, definitions, maxPayloadBytes)) as HostToolRun;
      const controller = new AbortController();
      const abort = () => {
        controller.abort();
        channel.close();
      };
      signal?.addEventListener("abort", abort, { once: true });
      async function serve() {
        for (let request = await channel.nextCall(); request; request = await channel.nextCall()) {
          if (controller.signal.aborted) break;
          const { id, name, argumentsJson } = request;
          // Independent calls can be outstanding concurrently, as with Promise.all in guest JS.
          void (async () => {
            let payload: string;
            let failed = false;
            try {
              const handler = handlers.get(name);
              if (!handler) throw new Error(`Unknown host tool: ${name}`);
              const result = await handler(JSON.parse(argumentsJson), controller.signal);
              payload = JSON.stringify(result) ?? "null";
            } catch (error) {
              payload = formatToolError(error);
              failed = true;
            }
            if (!controller.signal.aborted) channel.respond(id, payload, failed);
          })();
        }
      }

      const serving = serve();
      try {
        const request = new ToolCallRequestBuilder()
          .name("run_js")
          .argumentsJson(JSON.stringify({ code, wait: true }))
          .hostTools(channel)
          .build();
        const run = engine.invokeTool(request);
        const result = await Promise.race([run, serving.then(() => run)]);
        signal?.throwIfAborted();
        return JSON.parse(result) as ToolRuntimeResult;
      } catch (error) {
        signal?.throwIfAborted();
        throw error;
      } finally {
        signal?.removeEventListener("abort", abort);
        abort();
        try {
          await serving;
        } finally {
          channel.uniffiDestroy();
        }
      }
    },
  };
}
