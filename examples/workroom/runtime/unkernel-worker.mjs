import { parentPort, workerData } from 'node:worker_threads';
import { createKernel } from 'unkernel/node';

if (typeof WebAssembly.Suspending !== 'function') {
  throw new Error('The Linux guest requires Node 24 or later with WebAssembly JSPI.');
}

// The package bundles the kernel and BusyBox. Omitting mounts, disks, net
// and host commands leaves the guest with its own ephemeral memory only.
const vm = await createKernel({ memoryMiB: 96 });
try {
  const result = await vm.exec('/bin/sh', ['-c', workerData.command], {
    user: 'root',
    input: workerData.stdin,
    maxBuffer: 32 * 1024,
  });
  parentPort.postMessage({ result });
} catch (error) {
  parentPort.postMessage({ error: error.code === 'ENOBUFS'
    ? 'Linux guest exceeded its 32 KiB output limit per stream.'
    : String(error.message || error) });
} finally {
  vm.stop();
}
