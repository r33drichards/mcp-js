import { readFile } from "node:fs/promises";
import { createServer } from "node:http";

const bundle = await readFile("unkernel.mjs");
createServer((request, response) => {
  if (request.url !== "/unkernel.mjs" || !["GET", "HEAD"].includes(request.method)) {
    response.writeHead(404).end();
    return;
  }
  response.writeHead(200, {
    "Content-Type": "text/javascript",
    "Content-Length": bundle.length,
  });
  response.end(request.method === "HEAD" ? undefined : bundle);
}).listen(8000, "0.0.0.0");
