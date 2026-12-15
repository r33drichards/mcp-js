// Pass the stdio stream through unchanged. Record requests before forwarding
// and match replies by ID. Keep outcomes and digests without message bodies or credentials.
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { authorTools } from "./author.mjs";

const [root, binary, config, ...args] = process.argv.slice(2);
const server = spawn(binary, ["--config", config, ...args], {
  cwd: root,
  env: { PATH: process.env.PATH },
  stdio: ["pipe", "pipe", "inherit"],
});
const pending = new Map();
function record(event) {
  appendFileSync(join(root, "trace.jsonl"), JSON.stringify(event) + "\n");
}

createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  if (method && id !== undefined) {
    const request = {
      method,
      tool: method === "tools/call" ? params.name : undefined,
      uri: params?.uri,
      version: params?._meta?.["io.modelcontextprotocol/protocolVersion"],
    };
    pending.set(id, request);
    record(request);
  }
});
createInterface({ input: server.stdout }).on("line", (line) => {
  const { id, result } = JSON.parse(line);
  const request = pending.get(id);
  if (request && result !== undefined) {
    const text = request.method === "resources/read" && result.contents?.[0]?.text;
    const digest = typeof text === "string" ? createHash("sha256").update(text).digest("hex") : undefined;
    const advertised =
      request.method === "tools/list"
        ? authorTools.filter((name) => result.tools.some((tool) => tool.name === name))
        : undefined;
    record({ ...request, success: !result.isError, digest, advertised });
  }
  pending.delete(id);
});
process.stdin.pipe(server.stdin);
server.stdout.pipe(process.stdout);
server.on("close", (code) => process.exit(code ?? 1));
