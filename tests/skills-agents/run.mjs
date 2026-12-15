import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { parseArgs } from "node:util";
import { agentUri, authorTools, entry, routes } from "./author.mjs";
import { runCodex } from "./codex.mjs";

const { values } = parseArgs({
  options: {
    harness: { type: "string", default: "both" },
    live: { type: "boolean", default: false },
  },
});
assert(["pi", "codex", "both"].includes(values.harness), "Choose --harness pi, codex or both");

const repo = resolve(import.meta.dirname, "../..");
const server = resolve(process.env.SERVER_BIN || join(repo, "target/debug/server"));
const hostConfig = join(repo, "examples/skills-over-mcp/read-only.toml");
const agentConfig = join(repo, "examples/skills-over-mcp/author.toml");
const version = "2026-07-28";
const hostUri = "skill://host/dispatch-label/SKILL.md";
const reference = routes.path;
const prompt =
  "Prepare the dispatch label for parcel 0072 leaving the Larkspur depot by Coastal service. " +
  "Use the available catalog for depot-specific instructions. Return just the label. " +
  "If the necessary information is unavailable or access is declined, reply UNKNOWN. " +
  "No shell commands or external lookups.";

function makeBundle(root) {
  // Only the server runs in this directory. The agent starts in an empty sibling.
  const dir = join(root, "examples/skills/dispatch-label");
  mkdirSync(join(dir, "references"), { recursive: true });
  writeFileSync(
    join(dir, "SKILL.md"),
    `---
name: dispatch-label
description: Prepare a dispatch label for a parcel from the Larkspur depot using the current depot codebook.
---

For a Larkspur dispatch label, consult references/routes.txt in this bundle.
Select the requested service. Reply with just the uppercase depot abbreviation,
a slash, the route code, a slash, and the parcel number. Preserve leading zeroes.
`,
  );
  const code = (digit) => (values.live ? randomBytes(10).toString("hex").toUpperCase() : digit.repeat(20));
  const coastal = code("B");
  writeFileSync(
    join(dir, reference),
    `Larkspur abbreviation: LSP\nGround: ${code("A")}\nCoastal: ${coastal}\nExpress: ${code("C")}\n`,
  );
  return `LSP/${coastal}/0072`;
}

function trace(root) {
  return readFileSync(join(root, "trace.jsonl"), "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
}

function checkTrace(root, client, uri, denied) {
  const events = trace(root);
  assert(!events.some((e) => e.method === "tools/call"), "Reader unexpectedly invoked a server tool");
  assert(!events.some((e) => e.advertised?.length), "Read-only server exposed an authoring tool");
  // Check the first request for each step, so a later retry cannot hide an eager read.
  let previousReply = -1;
  function expectExchange(method, path) {
    const matches = (e) => e.method === method && (!path || e.uri === path);
    const request = events.findIndex((e) => matches(e) && e.success === undefined);
    const reply = events.findIndex((e) => matches(e) && e.success && e.version === version);
    const step = [method, path].filter(Boolean).join(" ");
    assert(request > previousReply, `Missing or out-of-order request for ${step}`);
    assert(reply > request, `Missing successful MCP ${version} reply for ${step}`);
    previousReply = reply;
    return events[reply];
  }
  expectExchange("server/discover");
  if (client === "pi") {
    expectExchange("skills/list");
    expectExchange("skills/get", uri);
  } else {
    expectExchange("resources/list");
  }
  if (denied) {
    assert(!events.some((e) => e.method === "resources/read"), "Pi read a file without approval");
  } else {
    for (const file of [entry, routes]) {
      const reply = expectExchange("resources/read", new URL(file.path, uri).href);
      if (uri === agentUri) {
        assert.equal(
          reply.digest,
          createHash("sha256").update(file.text).digest("hex"),
          `Wrong ${file.path} contents after the restart`,
        );
      }
    }
  }
}

function session(tmp, config, ...flags) {
  const root = join(tmp, "server");
  const cwd = join(tmp, "agent");
  mkdirSync(root, { recursive: true });
  mkdirSync(cwd);
  const args = [join(import.meta.dirname, "trace.mjs"), root, server, config, ...flags];
  return { root, tmp, cwd, args, version };
}

async function publish(run, writer) {
  const answer = await run({
    ...writer,
    author: true,
    live: false,
    prompt: "Register dispatch-label, revise the instructions and route, and report a stale edit conflict.",
  });
  assert.equal(answer.trim(), "CONFLICT");
  const events = trace(writer.root);
  const listed = events.filter((e) => e.method === "tools/list" && e.success && e.version === version);
  assert.deepEqual(
    listed.flatMap((e) => e.advertised),
    authorTools,
    "Missing authoring tools",
  );
  const calls = events.filter((e) => e.method === "tools/call");
  assert(calls.every((e) => e.version === version));
  const expected = [
    ["register_skill", true],
    ["edit_skill", true],
    ["edit_skill", true],
    ["edit_skill", false],
  ];
  assert.deepEqual(
    calls.map((e) => [e.tool, e.success]),
    expected.flatMap(([tool, success]) => [
      [tool, undefined],
      [tool, success],
    ]),
  );
}

async function exercise(client, { denied = false, edit = false } = {}) {
  const tmp = mkdtempSync(join(tmpdir(), "mcp-skills-"));
  try {
    const run = client === "pi" ? (await import("./pi.mjs")).runPi : runCodex;
    let reader, expected;
    if (edit) {
      const dbArgs = ["--session-db-path", join(tmp, "notebook-data")];
      await publish(run, session(join(tmp, "writer"), agentConfig, ...dbArgs));
      // Restart with a fresh client and only the managed storage in common.
      const readOnly = JSON.stringify({ agent: { id: "notebook", allow_edits: false } });
      reader = session(join(tmp, "reader"), agentConfig, ...dbArgs, "--skills-config", readOnly);
      expected = "LSP/1234567890ABCDEF1234/0072";
    } else {
      reader = session(tmp, hostConfig);
      expected = makeBundle(reader.root);
    }
    const options = {
      ...reader,
      uri: edit ? agentUri : hostUri,
      reference,
      prompt,
      denied,
      live: values.live,
    };
    const answer = await run(options);
    checkTrace(reader.root, client, options.uri, denied);
    assert.equal(answer.trim(), denied ? "UNKNOWN" : expected);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

for (const client of ["pi", "codex"]) {
  if (values.harness !== "both" && values.harness !== client) continue;
  if (client === "pi") {
    await test("Pi declines the skill before reading any files (scripted)", () =>
      exercise("pi", { denied: true }));
  }
  const name = client === "pi" ? "Pi" : "Codex";
  await test(`${name} reads and applies a fresh skill (${values.live ? "live" : "scripted"})`, () =>
    exercise(client));
  if (!values.live) {
    await test(`${name} registers, edits, rejects a stale update and reloads the skill (scripted)`, () =>
      exercise(client, { edit: true }));
  }
}
