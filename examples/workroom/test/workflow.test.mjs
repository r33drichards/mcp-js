import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { execFile } from 'node:child_process';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const tools = fileURLToPath(new URL('../runtime/tools.mjs', import.meta.url));

function call(name, args, workspace) {
  return new Promise((resolve, reject) => {
    const child = execFile(process.execPath, [tools], {
      env: { ...process.env, COWORK_WORKSPACE: workspace }, timeout: 45_000,
    }, (error, stdout, stderr) => {
      if (error) return reject(new Error(stderr.trim() || error.message));
      try { resolve(JSON.parse(stdout)); } catch (cause) { reject(cause); }
    });
    child.stdin.on('error', reject);
    child.stdin.end(JSON.stringify({ op: 'call', name, arguments: args }));
  });
}

test('use the selected folder and Linux guest to create a report through MCP-JS', {
  skip: !process.env.COWORK_ENGINE && 'Set COWORK_ENGINE to the compiled cowork-engine.',
}, async () => {
  const workspace = await mkdtemp(join(tmpdir(), 'workroom-report-'));
  try {
    await writeFile(join(workspace, 'topics.txt'), 'apples\npears\napples\n');
    const listing = await call('list_files', {}, workspace);
    assert.deepEqual(listing.entries, [{ name: 'topics.txt', kind: 'file' }]);
    const notes = await call('read_file', { path: 'topics.txt' }, workspace);
    const totals = await call('guest_shell', { command: 'sort | uniq -c', stdin: notes.content }, workspace);
    assert.equal(totals.exitCode, 0);
    assert.match(totals.stdout, /2 apples/);
    const created = await call('write_file', { path: 'summary.txt', content: totals.stdout }, workspace);
    assert.equal(created.path, 'summary.txt');
    assert.equal(await readFile(join(workspace, created.path), 'utf8'), totals.stdout);
    const duplicate = await call('write_file', { path: 'summary.txt', content: 'overwrite' }, workspace);
    assert.equal(duplicate.isError, true);
    assert.equal(await readFile(join(workspace, created.path), 'utf8'), totals.stdout);
    const missing = await call('read_file', { path: 'missing.txt' }, workspace);
    assert.equal(missing.isError, true);
    const escape = await call('read_file', { path: '../outside' }, workspace);
    assert.equal(escape.isError, true);
  } finally {
    await rm(workspace, { recursive: true, force: true });
  }
});
