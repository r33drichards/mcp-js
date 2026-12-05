import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { McpToolError, listMcpTools, callMcpTool, callViaMcpJs } from '../runtime/mcp.mjs';

test('run_js accepts inline code and rejects execution and file overrides', async () => {
  assert.deepEqual(listMcpTools().map(t => t.name), ['run_js']);
  for (const args of [{ file: '/tmp/code' }, { code: '0', execution_timeout_secs: 60 }, { code: ' '.repeat(100) }]) {
    await assert.rejects(callMcpTool('run_js', args), /nonempty code string/);
  }
  await assert.rejects(callMcpTool('run_js', { code: 'x'.repeat(32769) }), /exceeds/);
  await assert.rejects(callViaMcpJs('run_js', { code: '0' }), /Unknown workspace tool/);
});

const binaryInstalled = !!process.env.COWORK_MCP_BIN || existsSync(new URL('../bin/mcp-v8', import.meta.url));
test('MCP-JS v0.23.2 returns console output and propagates JS exceptions', { skip: !binaryInstalled }, async () => {
  assert.equal(await callMcpTool('run_js', { code: 'console.log(6 * 7)' }), '42');
  await assert.rejects(callMcpTool('run_js', { code: 'throw new Error("tool failure")' }), { constructor: McpToolError, message: /tool failure/ });
});

test('MCP-JS calls the Workroom server and runs a real Linux guest', { skip: !binaryInstalled }, async () => {
  const result = JSON.parse(await callViaMcpJs('guest_shell', { command: 'uname -s' }));
  assert.equal(result.stdout, 'Linux\n');
  assert.equal(result.exitCode, 0);
});

test('Workroom MCP rejections remain distinguishable from transport failures', { skip: !binaryInstalled }, async () => {
  await assert.rejects(callViaMcpJs('guest_shell', { unknown: '' }), {
    constructor: McpToolError, message: /Invalid arguments for guest_shell/,
  });
});

test('missing workspace file is a model-visible rejection', {
  skip: !binaryInstalled || !process.env.COWORK_ENGINE,
}, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'workroom-test-'));
  const previous = process.env.COWORK_WORKSPACE;
  process.env.COWORK_WORKSPACE = dir;
  try {
    await assert.rejects(callViaMcpJs('read_file', { path: 'missing.txt' }), {
      constructor: McpToolError, message: /No such file/,
    });
  } finally {
    if (previous === undefined) delete process.env.COWORK_WORKSPACE;
    else process.env.COWORK_WORKSPACE = previous;
    await rm(dir, { recursive: true, force: true });
  }
});
