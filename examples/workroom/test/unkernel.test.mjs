import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runGuest } from '../runtime/unkernel.mjs';

test('Linux executes in the guest with separate output streams and exit status', async () => {
  const result = await runGuest({
    command: 'uname -sm; cat; echo diagnostic >&2; exit 7',
    stdin: 'from stdin',
  });
  assert.deepEqual(result, {
    stdout: 'Linux aarch64\nfrom stdin', stderr: 'diagnostic\n', exitCode: 7, signal: null,
  });
});

test('guest filesystem changes disappear between calls', async () => {
  assert.equal((await runGuest({ command: 'echo 1 >/tmp/cowork-marker' })).exitCode, 0);
  assert.equal((await runGuest({ command: 'test ! -e /tmp/cowork-marker' })).exitCode, 0);
});

test('unbounded output and cancellation terminate the guest', async () => {
  await assert.rejects(runGuest({ command: 'yes' }), /output limit/);
  const controller = new AbortController();
  const longRun = runGuest({ command: 'while :; do :; done' }, { signal: controller.signal });
  const timer = setTimeout(() => controller.abort(new Error('Cancelled by user')), 800);
  try {
    await assert.rejects(longRun, /Cancelled by user/);
  } finally {
    clearTimeout(timer);
  }
});
