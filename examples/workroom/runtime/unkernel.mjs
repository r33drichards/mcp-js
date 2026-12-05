import { Worker } from 'node:worker_threads';

const MAX_GUESTS = 2;
const DEADLINE_MS = 15_000;
let activeGuests = 0;

function checkText(value, name, maxBytes) {
  if (typeof value !== 'string' || Buffer.byteLength(value) > maxBytes) {
    throw new Error(`${name} must be text of at most ${maxBytes} UTF-8 bytes.`);
  }
}

// Each call gets a fresh guest. Keeping its VM in a worker lets the host
// enforce the deadline even when a guest consumes all its execution time.
export async function runGuest({ command, stdin = '' }, { signal } = {}) {
  checkText(command, 'command', 8 * 1024);
  checkText(stdin, 'stdin', 64 * 1024);
  if (!command.trim() || command.includes('\0')) throw new Error('Invalid guest command.');
  signal?.throwIfAborted();
  if (activeGuests >= MAX_GUESTS) throw new Error('Both Linux guests are busy. Retry after a call finishes.');

  const worker = new Worker(new URL('./unkernel-worker.mjs', import.meta.url), {
    workerData: { command, stdin },
    execArgv: [],
    stdout: true,
    stderr: true,
    resourceLimits: { maxOldGenerationSizeMb: 128 },
  });
  activeGuests++;
  // SDK diagnostics must never become messages on the parent's transport.
  worker.stdout.resume();
  worker.stderr.resume();
  let timer;
  let abort;
  try {
    return await new Promise((resolve, reject) => {
      abort = () => reject(signal.reason);
      signal?.addEventListener('abort', abort, { once: true });
      timer = setTimeout(() => reject(new Error('Linux guest exceeded its 15-second time limit.')), DEADLINE_MS);
      worker.once('error', reject);
      worker.once('exit', code => reject(new Error(`Linux guest stopped without a result (worker exit ${code}).`)));
      worker.once('message', message => {
        if (message.error) reject(new Error(message.error));
        else resolve(message.result);
      });
    });
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener('abort', abort);
    try {
      await worker.terminate();
    } finally {
      activeGuests--;
    }
  }
}
