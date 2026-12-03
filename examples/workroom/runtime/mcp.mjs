import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { workspaceTools } from './catalog.mjs';

const installedBinary = fileURLToPath(new URL('../bin/mcp-v8', import.meta.url));
const upstream = fileURLToPath(new URL('./workspace-server.mjs', import.meta.url));
const workspaceNames = new Set(workspaceTools.map(tool => tool.name));
const protocolVersion = '2025-11-25';
const maxFrameBytes = 2 * 1024 * 1024;

export class McpToolError extends Error {}

export function listMcpTools() {
  return [{
    name: 'run_js',
    description: 'Run a short JavaScript calculation in a fresh MCP-JS V8 isolate. Print results with console.log().',
    inputSchema: {
      type: 'object',
      properties: { code: { type: 'string', description: 'JavaScript to execute.' } },
      required: ['code'],
      additionalProperties: false,
    },
  }];
}

// Stdio uses one JSON-RPC envelope per line. Cap a partial line too, since a
// peer can produce a single oversized value before sending the newline.
async function* messages(stdout) {
  let pending = Buffer.alloc(0);
  for await (const chunk of stdout) {
    pending = Buffer.concat([pending, chunk]);
    let newline;
    while ((newline = pending.indexOf(10)) !== -1) {
      if (newline > maxFrameBytes) throw new Error('MCP-JS response exceeds 2 MiB');
      const line = pending.subarray(0, newline).toString('utf8');
      pending = pending.subarray(newline + 1);
      if (line.trim()) yield JSON.parse(line);
    }
    if (pending.length > maxFrameBytes) throw new Error('MCP-JS response exceeds 2 MiB');
  }
}

function textContent(result) {
  if (!Array.isArray(result?.content) || result.content.some(item => item.type !== 'text')) {
    throw new Error('Expected a text result from MCP-JS');
  }
  const output = result.content.map(item => item.text).join('\n');
  if (result.isError) throw new McpToolError(output || 'MCP tool failed');
  return output;
}

async function runMcp(code, { signal, upstreamTool } = {}) {
  signal?.throwIfAborted();
  const dir = await mkdtemp(join(tmpdir(), 'workroom-mcp-'));
  try {
    return await execute(dir, code, signal, upstreamTool);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

async function execute(dir, code, signal, upstreamTool) {
  const seconds = upstreamTool ? 30 : 5;
  const flags = [
    '--heap-store', 'none', '--fs-store', 'none',
    '--session-db-path', join(dir, 'sessions'),
    '--execution-timeout', String(seconds), '--heap-memory-max', '32',
  ];
  const env = { PATH: process.env.PATH, HOME: dir, TMPDIR: dir, RUST_LOG: 'warn' };

  if (upstreamTool) {
    // Arguments are data. Only this fixed operation receives an upstream grant.
    const upstreamEnv = {};
    for (const key of ['COWORK_WORKSPACE', 'COWORK_ENGINE']) {
      if (process.env[key]) upstreamEnv[key] = resolve(process.env[key]);
    }
    const config = [{ name: 'workroom', transport: 'stdio', command: process.execPath, args: [upstream], env: upstreamEnv }];
    const rule = [
      'package mcp.tools', 'default allow := false',
      'allow if {', '  input.server == "workroom"',
      '  input.tool == ' + JSON.stringify(upstreamTool), '}',
    ].join('\n');
    const policyPath = join(dir, 'tool.rego');
    await writeFile(policyPath, rule, { mode: 0o600 });
    const policy = { mcp_tools: { policies: [{ url: pathToFileURL(policyPath).href }] } };
    flags.push('--mcp-config', JSON.stringify(config), '--policies-json', JSON.stringify(policy));
  }

  // Spawn with a private working directory and an explicit environment so the
  // server cannot pick up the desktop's credentials or MCP configuration.
  const requested = process.env.COWORK_MCP_BIN;
  const defaultBinary = existsSync(installedBinary) ? installedBinary : 'mcp-v8';
  const executable = requested?.includes('/') ? resolve(requested) : requested || defaultBinary;
  const child = spawn(executable, flags, { cwd: dir, env, stdio: ['pipe', 'pipe', 'pipe'] });
  let processError;
  let diagnostic = '';
  child.on('error', error => { processError = error; });
  child.stdin.on('error', error => { processError ??= error; });
  child.stderr.on('data', chunk => { diagnostic = (diagnostic + chunk.toString()).slice(-1500); });
  const closed = new Promise(resolve => child.once('close', resolve));
  const deadline = AbortSignal.timeout((seconds + 10) * 1000);
  const stop = signal ? AbortSignal.any([signal, deadline]) : deadline;
  const kill = () => { child.kill('SIGKILL'); };
  stop.addEventListener('abort', kill, { once: true });
  const stream = messages(child.stdout);
  let sequence = 0;
  function send(packet) {
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', ...packet }) + '\n');
  }
  async function request(method, params) {
    stop.throwIfAborted();
    const id = ++sequence;
    send({ id, method, params });
    for (;;) {
      const { value, done } = await stream.next();
      stop.throwIfAborted();
      if (done) {
        throw new Error('MCP-JS closed during ' + method + ': ' + (processError?.message || diagnostic || executable));
      }
      if (value.id !== id) continue;
      if (value.error) throw new Error(value.error.message);
      return value.result;
    }
  }

  try {
    const hello = await request('initialize', { protocolVersion, capabilities: {}, clientInfo: { name: 'workroom', version: '0.1.0' } });
    if (hello?.protocolVersion !== protocolVersion || !hello.capabilities?.tools) throw new Error('Unsupported MCP-JS protocol or tool capability');
    send({ method: 'notifications/initialized' });
    const { tools } = await request('tools/list', {});
    if (!tools.some(item => item.name === 'run_js')) throw new Error('MCP-JS does not advertise run_js');
    const response = await request('tools/call', { name: 'run_js', arguments: { code } });
    const payload = JSON.parse(textContent(response));
    if (payload.error) {
      // An upstream transport error can happen after a write took effect. Preserve
      // uncertainty there; a V8 exception in a local calculation is a tool error.
      if (upstreamTool) throw new Error(String(payload.error));
      throw new McpToolError(String(payload.error));
    }
    if (typeof payload.output !== 'string') throw new Error('Expected stateless run_js console output');
    return payload.output;
  } finally {
    stop.removeEventListener('abort', kill);
    child.stdin.end();
    // Give MCP-JS a chance to tear down its upstream child and flush storage.
    const reap = setTimeout(kill, 500);
    try { await closed; } finally {
      clearTimeout(reap);
    }
  }
}

export async function callMcpTool(name, args, { signal } = {}) {
  if (name !== 'run_js') throw new McpToolError('Unknown MCP-JS tool: ' + name);
  if (typeof args?.code !== 'string' || !args.code.trim() || Object.keys(args).some(key => key !== 'code')) {
    throw new McpToolError('run_js expects a nonempty code string');
  }
  if (Buffer.byteLength(args.code) > 32 * 1024) throw new McpToolError('run_js code exceeds 32 KiB');
  return runMcp(args.code, { signal });
}

export async function callViaMcpJs(name, args, { signal } = {}) {
  if (!workspaceNames.has(name)) throw new McpToolError('Unknown workspace tool: ' + name);
  if (!args || typeof args !== 'object' || Array.isArray(args)) throw new McpToolError('Expected object arguments');
  // Parse JSON as a string literal so even "__proto__" stays a data property.
  const argLiteral = JSON.stringify(JSON.stringify(args));
  const code = [
    'try {',
    '  const result = await mcp.callTool("workroom",' + JSON.stringify(name) + ',JSON.parse(' + argLiteral + '));',
    '  console.log(JSON.stringify(result));',
    '} catch (error) {',
    '  if (!(error instanceof McpToolError)) throw error;',
    '  console.log(JSON.stringify(error.result));',
    '}',
  ].join('\n');
  const raw = await runMcp(code, { signal, upstreamTool: name });
  return textContent(JSON.parse(raw));
}
