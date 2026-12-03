#!/usr/bin/env node
import { readFile } from "node:fs/promises";
import { text } from "node:stream/consumers";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";

const client = new Client({ name: "unkernel-compose", version: "1.0" });
const filesystemId = /^[a-f0-9]{64}$/;
const usage = "Usage: run-js [FILESYSTEM_ID] < script.js\n       run-js --example uname|save|restore [FILESYSTEM_ID]";

try {
  const args = process.argv.slice(2);
  let recipe;
  if (args[0] === "--example") {
    const name = args[1];
    if (!["uname", "save", "restore"].includes(name)) throw new Error(usage);
    recipe = new URL(`./recipes/${name}.js`, import.meta.url);
    args.splice(0, 2);
  }
  const [fsId, ...extra] = args;
  if (extra.length || (fsId !== undefined && !filesystemId.test(fsId))) {
    throw new Error(usage);
  }
  const code = recipe ? await readFile(recipe, "utf8") : await text(process.stdin);
  if (!code.trim()) throw new Error("Expected JavaScript on stdin");

  // An explicit snapshot is a detached run. Leave the default session at its current head.
  const transport = new StreamableHTTPClientTransport(new URL("http://127.0.0.1:8080/mcp"), {
    requestInit: { headers: fsId ? {} : { "X-MCP-Session-Id": "unkernel-compose" } },
  });
  await client.connect(transport);
  // The server can wait up to 305 seconds for execution and filesystem persistence.
  const reply = await client.callTool({
    name: "run_js",
    arguments: { code, wait: true, ...(fsId ? { fs: fsId } : {}) },
  }, undefined, { timeout: 315_000 });

  const message = reply.content.find(block => block.type === "text")?.text;
  if (reply.isError || !message) throw new Error(message || "Missing run_js result");
  const result = JSON.parse(message);
  if (result.output) console.log(result.output.replace(/\n$/, ""));
  if (result.output_truncated) console.error(`Output truncated for execution ${result.execution_id}`);
  if (result.wait_timed_out) throw new Error(`Timed out waiting for execution ${result.execution_id}`);
  if (result.status !== "completed") throw new Error(result.error || `Execution ${result.status}`);
  if (!filesystemId.test(result.fs)) throw new Error("Missing filesystem ID in run_js result");
  console.log("Filesystem ID:", result.fs);
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
} finally {
  await client.close();
}
