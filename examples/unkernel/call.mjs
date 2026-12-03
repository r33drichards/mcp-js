import { readFile } from "node:fs/promises";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";

const [action, fsId] = process.argv.slice(2);
if (!["save", "restore"].includes(action) ||
    (fsId && (action !== "restore" || !/^[a-f0-9]{64}$/.test(fsId)))) {
  throw new Error("Usage: node call.mjs save|restore [filesystem-id]");
}

const bundle = await readFile("guest.bundle.js", "utf8");
const client = new Client({ name: "unkernel-tutorial", version: "1.0" });
const transport = new StdioClientTransport({
  command: "mcp-v8",
  args: [
    "--wasm-module", "linux=node_modules/unkernel/dist/unkernel.wasm",
    "--heap-memory-max", "192",
    "--heap-store", "none",
    "--fs-store", "dir",
    "--session-db-path", "./state",
    ...(fsId ? [] : ["--session-id", "unkernel-tutorial"]),
  ],
});

try {
  await client.connect(transport);
  const reply = await client.callTool({
    name: "run_js",
    arguments: {
      code: `${bundle}\nGuest.${action}()`,
      wait: true,
      ...(fsId ? { fs: fsId } : {}),
    },
  });
  if (reply.isError) throw new Error(JSON.stringify(reply.content));
  const result = JSON.parse(reply.content[0].text);
  if (result.status !== "completed" || !result.fs) {
    throw new Error(JSON.stringify(result));
  }
  console.log(result.output);
  console.log("Filesystem ID:", result.fs);
} finally {
  await client.close();
}
