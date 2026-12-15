// Pass the stdio stream through unchanged. Record requests before forwarding
// and successful replies by ID, never message bodies, headers or credentials.
import { spawn } from "node:child_process";
import { appendFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

const [root, binary, config] = process.argv.slice(2);
const server = spawn(binary, ["--config", config], {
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
      uri: params?.uri,
      version: params?._meta?.["io.modelcontextprotocol/protocolVersion"],
    };
    pending.set(id, request);
    record(request);
  }
});
createInterface({ input: server.stdout }).on("line", (line) => {
  const { id, result } = JSON.parse(line);
  if (pending.has(id) && result !== undefined) record({ ...pending.get(id), success: true });
  pending.delete(id);
});
process.stdin.pipe(server.stdin);
server.stdout.pipe(process.stdout);
server.on("close", (code) => process.exit(code ?? 1));
