import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { constants } from "node:os";

const bundle = await readFile(new URL("./unkernel.mjs", import.meta.url));
const server = createServer((request, response) => {
  if (request.url !== "/unkernel.mjs" || !["GET", "HEAD"].includes(request.method)) {
    response.writeHead(404).end();
    return;
  }
  response.writeHead(200, {
    "Content-Type": "text/javascript",
    "Content-Length": bundle.length,
  });
  response.end(request.method === "HEAD" ? undefined : bundle);
});

server.listen(8000, "127.0.0.1");
await once(server, "listening");

const mcp = spawn("mcp-v8", process.argv.slice(2), { stdio: "inherit" });
for (const signal of ["SIGTERM", "SIGINT"]) {
  process.on(signal, () => mcp.kill(signal));
}
try {
  const [code, signal] = await once(mcp, "exit");
  process.exitCode = code ?? 128 + constants.signals[signal];
} finally {
  server.close();
  server.closeAllConnections();
}
