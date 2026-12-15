import assert from "node:assert/strict";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { authorSteps, authorTools } from "./author.mjs";
import { choosePiAction } from "./codex.mjs";

// Load the same Pi workspace and AgentSession harness as pi#13's native tests.
const packages = resolve(process.env.PI_CHECKOUT || "pi-checkout", "packages");
const agent = join(packages, "coding-agent");
await import(join(agent, "src/experimental/source-resolver.ts"));
const { createHarness, createTestUiContext, getAssistantTexts, getToolResult, getMessageText } = await import(
  join(agent, "test/suite/harness.ts")
);
const { emitSessionShutdownEvent } = await import(join(agent, "src/core/extensions/runner.ts"));
const { createMcpExtension } = await import(join(agent, "src/extensions/mcp/index.ts"));
const { fauxAssistantMessage, fauxToolCall, getCurrentTools } = await import("@earendil-works/pi-ai");

const allowed = ["list_mcp_skills", "load_mcp_skill", "read_mcp_skill_file"];
const call = (name, args) => fauxAssistantMessage(fauxToolCall(name, args), { stopReason: "toolUse" });
const piTool = (name) => `mcp__depot__${name}`;

function authorResponses() {
  return authorSteps().map((step, index) => ({ messages }) => {
    const last = messages.at(-1);
    if (index) assert.equal(last.role, "toolResult");
    const next = step(getMessageText(last));
    if (typeof next === "string") return fauxAssistantMessage(next);
    return call(piTool(next[0]), next[1]);
  });
}

// Pi's test provider accepts an async model callback. In live mode the CLI
// decides every action. The faux helpers only encode that decision for Pi.
function modelStep(options) {
  return async ({ messages }) => {
    const catalog = messages.findLast((m) => m.sections?.mcp_skills)?.sections.mcp_skills;
    assert(catalog?.includes(options.uri), "Pi did not publish the skill in the model prompt");
    const tools = getCurrentTools(messages).map(({ name, description, parameters }) => ({
      name,
      description,
      parameters,
    }));
    assert.deepEqual(tools.map((t) => t.name).sort(), allowed);
    const history = messages
      .filter((m) => m.role !== "system")
      .map(({ role, content, toolName, isError }) => ({ role, content, toolName, isError }));
    const choice = await choosePiAction(options, catalog, tools, history);
    if (choice.action === "finish") return fauxAssistantMessage(choice.reply);
    assert(allowed.includes(choice.action));
    return call(choice.action, JSON.parse(choice.argumentsJson));
  };
}

export async function runPi(options) {
  const { args, uri, reference, prompt, version, denied, live, author } = options;
  const tools = author ? authorTools.map(piTool).sort() : allowed;
  const entry = {
    name: "depot",
    source: "fixture",
    config: { command: process.execPath, args, protocolVersion: version, exposure: "direct" },
  };
  const harness = await createHarness({
    initialActiveToolNames: [],
    extensionFactories: [
      createMcpExtension({
        loadConfig: () => ({ servers: [entry], errors: [] }),
        logPath: join(options.tmp, "pi.log"),
      }),
    ],
  });
  const { session } = harness;
  let confirmations = 0;
  try {
    await session.bindExtensions({
      uiContext: createTestUiContext({
        confirm: async (title, details) => {
          assert.equal(title, "Load MCP skill");
          assert(details.includes(`dispatch-label from depot\n${uri}\n`));
          confirmations++;
          return !denied && confirmations === 1;
        },
      }),
    });
    for (let i = 0; i < 150 && !tools.every((name) => session.getActiveToolNames().includes(name)); i++) {
      await sleep(100);
    }
    session.setActiveToolsByName(tools);
    assert.deepEqual(session.getActiveToolNames().sort(), tools);
    if (author) {
      harness.setResponses(authorResponses());
      await session.prompt(prompt);
      assert.equal(getToolResult(harness, piTool("edit_skill")).isError, true);
      return getAssistantTexts(harness).at(-1);
    }

    const identity = { server: entry.name, uri };
    if (denied) {
      harness.setResponses([call("load_mcp_skill", identity), fauxAssistantMessage("UNKNOWN")]);
    } else if (live) {
      harness.setResponses(Array(6).fill(modelStep(options)));
    } else {
      harness.setResponses([
        call("load_mcp_skill", identity),
        call("read_mcp_skill_file", { ...identity, path: reference }),
        () => {
          const text = getMessageText(getToolResult(harness, "read_mcp_skill_file"));
          const route = text.match(/Coastal: ([A-F0-9]{20})/);
          assert(route, "Pi did not return the Coastal route code");
          return fauxAssistantMessage(`LSP/${route[1]}/0072`);
        },
      ]);
    }
    await session.prompt(prompt);
    const catalog = session.messages.find((m) => m.sections?.mcp_skills)?.sections.mcp_skills;
    assert(catalog?.includes(uri) && !catalog.includes(reference), "Expected metadata-only discovery");
    assert.equal(confirmations, 1, "Pi must ask for consent once");
    const loaded = getToolResult(harness, "load_mcp_skill");
    assert.equal(loaded.isError, denied);
    if (!denied) {
      assert(getMessageText(loaded).includes(reference));
      assert.equal(getToolResult(harness, "read_mcp_skill_file").isError, false);
    }
    return getAssistantTexts(harness).at(-1);
  } finally {
    await emitSessionShutdownEvent(session.extensionRunner, { type: "session_shutdown", reason: "quit" });
    harness.cleanup();
  }
}
