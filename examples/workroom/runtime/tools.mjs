// One request per process from the Rust harness. Only protocol data goes to stdout.
import { workspaceTools } from './catalog.mjs';
import { callMcpTool, callViaMcpJs, listMcpTools, McpToolError } from './mcp.mjs';

async function readRequest() {
  const chunks = [];
  let bytes = 0;
  for await (const chunk of process.stdin) {
    bytes += chunk.length;
    if (bytes > 512 * 1024) throw new Error('Tool request exceeds 512 KiB.');
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString('utf8'));
}

async function dispatch(request) {
  if (request.op === 'list') return [...workspaceTools, ...listMcpTools()];
  if (request.op !== 'call') throw new Error('Unknown tool operation.');
  if (request.name === 'run_js') return await callMcpTool(request.name, request.arguments);
  return JSON.parse(await callViaMcpJs(request.name, request.arguments));
}

try {
  const result = await dispatch(await readRequest());
  process.stdout.write(JSON.stringify(result) + '\n');
} catch (error) {
  if (error instanceof McpToolError) {
    process.stdout.write(JSON.stringify({ isError: true, error: error.message }) + '\n');
  } else {
    process.stderr.write(error.message + '\n');
    process.exitCode = 1;
  }
}
