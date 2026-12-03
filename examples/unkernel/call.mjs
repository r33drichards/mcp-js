import { text } from "node:stream/consumers";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { build } from "esbuild";

const [fsId, ...extra] = process.argv.slice(2);
if (extra.length || (fsId !== undefined && !/^[a-f0-9]{64}$/.test(fsId))) {
  throw new Error("Usage: node call.mjs [filesystem-id] < script.js");
}

const source = await text(process.stdin);
if (!source.trim()) throw new Error("Expected JavaScript on stdin");
const bundle = await build({
  stdin: { contents: source, resolveDir: process.cwd(), sourcefile: "script.js" },
  bundle: true,
  platform: "browser",
  format: "esm",
  define: { "import.meta.url": JSON.stringify("file:///unkernel/web.mjs") },
  minify: true,
  write: false,
});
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
      code: bundle.outputFiles[0].text,
      wait: true,
      ...(fsId ? { fs: fsId } : {}),
    },
  }, undefined, { timeout: 315_000 });
  if (reply.isError) throw new Error(JSON.stringify(reply.content));
  const result = JSON.parse(reply.content[0].text);
  if (result.status !== "completed" || !result.fs) {
    throw new Error(JSON.stringify(result));
  }
  if (result.output) console.log(result.output.replace(/\n$/, ""));
  console.log("Filesystem ID:", result.fs);
} finally {
  await client.close();
}
