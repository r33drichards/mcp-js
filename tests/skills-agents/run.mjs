import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { parseArgs } from "node:util";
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
const config = join(repo, "examples/skills-over-mcp/read-only.toml");
const version = "2026-07-28";
const uri = "skill://host/dispatch-label/SKILL.md";
const reference = "references/routes.txt";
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
  const code = () => randomBytes(10).toString("hex").toUpperCase();
  const coastal = code();
  writeFileSync(
    join(dir, reference),
    `Larkspur abbreviation: LSP\nGround: ${code()}\nCoastal: ${coastal}\nExpress: ${code()}\n`,
  );
  return `LSP/${coastal}/0072`;
}

function checkTrace(root, client, denied) {
  const events = readFileSync(join(root, "trace.jsonl"), "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
  // Check the first request for each step, so a later retry cannot hide an eager read.
  let previousReply = -1;
  function expectExchange(method, path) {
    const matches = (e) => e.method === method && (!path || e.uri === path);
    const request = events.findIndex((e) => matches(e) && !e.success);
    const reply = events.findIndex((e) => matches(e) && e.success && e.version === version);
    const step = [method, path].filter(Boolean).join(" ");
    assert(request > previousReply, `Missing or out-of-order request for ${step}`);
    assert(reply > request, `Missing successful MCP ${version} reply for ${step}`);
    previousReply = reply;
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
    expectExchange("resources/read", uri);
    expectExchange("resources/read", new URL(reference, uri).href);
  }
}

async function exercise(client, denied = false) {
  const tmp = mkdtempSync(join(tmpdir(), "mcp-skills-"));
  try {
    const root = join(tmp, "server");
    const cwd = join(tmp, "agent");
    mkdirSync(cwd);
    const expected = makeBundle(root);
    const args = [join(import.meta.dirname, "trace.mjs"), root, server, config];
    const options = { tmp, cwd, args, uri, reference, prompt, version, denied, live: values.live };
    const answer = client === "pi" ? await (await import("./pi.mjs")).runPi(options) : await runCodex(options);
    checkTrace(root, client, denied);
    assert.equal(answer.trim(), denied ? "UNKNOWN" : expected);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

for (const client of ["pi", "codex"]) {
  if (values.harness !== "both" && values.harness !== client) continue;
  if (client === "pi") {
    await test("Pi declines the skill before reading any files (scripted)", () => exercise("pi", true));
  }
  const name = client === "pi" ? "Pi" : "Codex";
  await test(`${name} reads and applies a fresh skill (${values.live ? "live" : "scripted"})`, () =>
    exercise(client));
}
