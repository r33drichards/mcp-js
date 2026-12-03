import { createKernel, decodeSnapshot, encodeSnapshot } from "unkernel/web";

const options = { kernel: __wasm_linux, memoryMiB: 64, worker: false };
const checkpointPath = "/work/guest.snap";

export function bootGuest() {
  return createKernel(options);
}

export async function saveGuest(vm) {
  await fs.mkdir("/work", { recursive: true });
  await vm.snapshot({
    commit: (snapshot) => fs.writeFile(checkpointPath, encodeSnapshot(snapshot)),
  });
}

export async function restoreGuest() {
  const bytes = await fs.readFile(checkpointPath);
  return createKernel({ ...options, restore: decodeSnapshot(bytes) });
}
