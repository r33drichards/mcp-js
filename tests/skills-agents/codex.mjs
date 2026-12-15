import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { promisify } from "node:util";
import { authorSteps, authorTools } from "./author.mjs";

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

function readSteps({ uri, reference }) {
  return [
    () => ["list_mcp_resources", { server: "depot" }],
    (output) => {
      assert(
        JSON.parse(output).resources.some((r) => r.uri === uri),
        "Missing skill in resource list",
      );
      return ["read_mcp_resource", { server: "depot", uri }];
    },
    (output) => {
      assert(JSON.parse(output).contents[0].text.includes(reference), "Missing reference in instructions");
      return ["read_mcp_resource", { server: "depot", uri: new URL(reference, uri).href }];
    },
    (output) => {
      const route = /Coastal: ([A-F0-9]{20})/.exec(JSON.parse(output).contents[0].text);
      assert(route, "Missing route in the resource read");
      return `LSP/${route[1]}/0072`;
    },
  ];
}

// A local Responses endpoint drives the real Codex CLI without a model account.
// Only the last call's output may supply the revision or route for the next turn.
function scriptedResponses(options) {
  const steps = options.author ? authorSteps() : readSteps(options);
  let index = 0;
  const fixture = createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const i = index++;
    let next;
    try {
      const last = JSON.parse(Buffer.concat(chunks)).input.at(-1);
      if (i) {
        assert.equal(last.type, "function_call_output");
        assert.equal(last.call_id, `c${i - 1}`);
      }
      // Codex wraps namespaced MCP results in text blocks after timing metadata.
      const output = Array.isArray(last.output) ? last.output.at(-1).text : last.output;
      next = steps[i](output);
    } catch (error) {
      fixture.failure ??= error;
      res.writeHead(400).end("Unexpected MCP result");
      return;
    }
    const item =
      typeof next !== "string"
        ? {
            type: "function_call",
            id: `i${i}`,
            call_id: `c${i}`,
            namespace: options.author ? "mcp__depot" : undefined,
            name: next[0],
            arguments: JSON.stringify(next[1]),
          }
        : {
            type: "message",
            id: "final",
            role: "assistant",
            content: [{ type: "output_text", text: next }],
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
  return fixture;
}

export async function runCodex(options) {
  const { args, version, prompt, live, author } = options;
  // Preapprove only the two fixture tools for the scripted writing session.
  assert(!(author && live));
  const writes = author
    ? `,enabled_tools=${JSON.stringify(authorTools)},tools={register_skill={approval_mode="approve"},edit_skill={approval_mode="approve"}}`
    : "";
  const server = `{command=${JSON.stringify(process.execPath)},args=${JSON.stringify(args)},required=true,env={CODEX_MCP_PROTOCOL_VERSION="${version}"}${writes}}`;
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
    return await invoke(
      options,
      prompt,
      flags,
      author ? authorTools : ["list_mcp_resources", "list_mcp_resource_templates", "read_mcp_resource"],
    );
  } catch (error) {
    throw fixture?.failure ?? error;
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
