import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { promisify } from "node:util";

const exec = promisify(execFile);
// Only Codex consumes the optional API key. Pi loads after this module.
const apiKey = process.env.CODEX_API_KEY;
delete process.env.CODEX_API_KEY;

async function invoke({ tmp, cwd, live }, prompt, flags, toolNames) {
  const env = { PATH: process.env.PATH, HOME: process.env.HOME };
  if (live) {
    for (const [key, value] of Object.entries(process.env)) {
      if (/^((https?|all|no)_proxy|ssl_cert_(dir|file)|node_extra_ca_certs)$/i.test(key)) env[key] = value;
    }
  }
  if (!live || apiKey) {
    env.CODEX_HOME = join(tmp, "codex");
    mkdirSync(env.CODEX_HOME, { recursive: true });
    if (live) env.CODEX_API_KEY = apiKey;
  } else if (process.env.CODEX_HOME) {
    env.CODEX_HOME = process.env.CODEX_HOME;
  }
  const request = exec(
    "codex",
    [
      "exec",
      "--ignore-user-config",
      "--ephemeral",
      "--skip-git-repo-check",
      "--sandbox",
      "read-only",
      "--disable",
      "shell_tool",
      "--disable",
      "apps",
      "-c",
      'web_search="disabled"',
      "--json",
      ...flags,
      "-",
    ],
    { cwd, env, timeout: 90_000, maxBuffer: 8 * 1024 * 1024 },
  );
  request.child.stdin.end(prompt);
  // Discard diagnostics and transcripts, which can include provider data.
  const { stdout } = await request.catch((error) => {
    throw new Error(
      `codex exec failed (${error.code ?? error.signal}). Check the CLI version and authentication.`,
    );
  });
  const events = stdout
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
  assert(
    events.some((e) => e.type === "turn.completed"),
    "Codex did not complete",
  );
  for (const { item } of events) {
    if (!item) continue;
    assert(!["command_execution", "web_search", "file_change"].includes(item.type));
    if (item.type === "mcp_tool_call") {
      assert(item.server === "depot" && toolNames.includes(item.tool), "Unexpected Codex MCP tool");
    }
  }
  const last = events.findLast((e) => e.type === "item.completed" && e.item.type === "agent_message");
  assert(last, "Missing Codex reply");
  return last.item.text;
}

// A local Responses endpoint drives the real Codex CLI without a model account.
// Each step depends on the preceding tool output. The fixture never supplies
// the route code to the endpoint.
function scriptedResponses({ uri, reference }) {
  const steps = [
    ["list_mcp_resources", { server: "depot" }],
    ["read_mcp_resource", { server: "depot", uri }],
    ["read_mcp_resource", { server: "depot", uri: new URL(reference, uri).href }],
  ];
  let index = 0;
  return createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const input = JSON.stringify(JSON.parse(Buffer.concat(chunks)).input);
    const i = index++;
    const route = /Coastal: ([A-F0-9]{20})/.exec(input);
    if (
      i > 3 ||
      (i === 1 && !input.includes(uri)) ||
      (i === 2 && !input.includes(reference)) ||
      (i === 3 && !route)
    ) {
      res.writeHead(400).end("Missing MCP result");
      return;
    }
    const item =
      i < steps.length
        ? {
            type: "function_call",
            id: `i${i}`,
            call_id: `c${i}`,
            name: steps[i][0],
            arguments: JSON.stringify(steps[i][1]),
          }
        : {
            type: "message",
            id: "final",
            role: "assistant",
            content: [{ type: "output_text", text: `LSP/${route[1]}/0072` }],
          };
    res.writeHead(200, { "Content-Type": "text/event-stream" });
    for (const event of [
      { type: "response.created", response: { id: `r${i}`, status: "in_progress" } },
      { type: "response.output_item.done", item },
      { type: "response.completed", response: { id: `r${i}`, status: "completed" } },
    ])
      res.write(`data: ${JSON.stringify(event)}\n\n`);
    res.end();
  });
}

export async function runCodex(options) {
  const { args, version, prompt, live } = options;
  const server = `{command=${JSON.stringify(process.execPath)},args=${JSON.stringify(args)},required=true,env={CODEX_MCP_PROTOCOL_VERSION="${version}"}}`;
  const flags = [
    "--enable",
    "mcp_2026_07_28",
    "--disable",
    "mcp_lazy_stdio_startup",
    "-c",
    `mcp_servers.depot=${server}`,
  ];
  const fixture = live ? null : scriptedResponses(options);
  try {
    if (fixture) {
      fixture.listen(0, "127.0.0.1");
      await once(fixture, "listening");
      flags.push(
        "-c",
        'model_provider="fixture"',
        "-m",
        "gpt-5.4",
        "-c",
        `model_providers.fixture={name="Fixture",wire_api="responses",base_url="http://127.0.0.1:${fixture.address().port}/v1"}`,
      );
    }
    return await invoke(options, prompt, flags, [
      "list_mcp_resources",
      "list_mcp_resource_templates",
      "read_mcp_resource",
    ]);
  } finally {
    fixture?.close();
  }
}

// For Pi, Codex sees only the model input. It cannot call the MCP server
// itself. Pi selects the exposed tools, prompts for consent and executes them.
export async function choosePiAction(options, catalog, tools, history) {
  const schema = join(options.tmp, "action.json");
  writeFileSync(
    schema,
    JSON.stringify({
      type: "object",
      additionalProperties: false,
      required: ["action", "argumentsJson", "reply"],
      properties: {
        action: { type: "string", enum: [...tools.map((t) => t.name), "finish"] },
        argumentsJson: { type: "string" },
        reply: { type: "string" },
      },
    }),
  );
  const prompt = `Act as the model inside Pi. Choose the next action from the Pi interface below.
For a tool call, supply its name and its arguments as a JSON object encoded in argumentsJson.
Pi asks the user for consent when you request a tool. A denial will be in its result.
Never invent approval or file contents. To finish, use action "finish", argumentsJson "{}"
and put your answer in reply. Use no other tools.
${JSON.stringify({ catalog, tools, history })}`;
  return JSON.parse(await invoke(options, prompt, ["--output-schema", schema], []));
}
