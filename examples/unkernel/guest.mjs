import { createKernel, decodeSnapshot, encodeSnapshot } from "unkernel/web";

const boot = { kernel: __wasm_linux, memoryMiB: 64, worker: false };
const checkpoint = "/work/guest.snap";

async function exec(vm, program, args) {
  const result = await vm.exec(program, args);
  if (result.exitCode !== 0) {
    throw new Error(result.stderr || `${program} failed`);
  }
  return result.stdout.trim();
}

export async function save() {
  const vm = await createKernel(boot);
  try {
    await exec(vm, "sh", ["-c", "echo 'hello from the first call' > /tmp/message"]);
    const bootId = await exec(vm, "cat", ["/proc/sys/kernel/random/boot_id"]);
    await fs.mkdir("/work", { recursive: true });
    await vm.snapshot({
      commit: async (snapshot) => {
        await fs.writeFile(checkpoint, encodeSnapshot(snapshot));
      },
    });
    console.log(`Saved boot ${bootId}`);
  } finally {
    vm.stop();
    await vm.exited;
  }
}

export async function restore() {
  const bytes = await fs.readFile(checkpoint);
  const vm = await createKernel({ ...boot, restore: decodeSnapshot(bytes) });
  try {
    const bootId = await exec(vm, "cat", ["/proc/sys/kernel/random/boot_id"]);
    console.log(`Restored boot ${bootId}`);
    console.log(await exec(vm, "cat", ["/tmp/message"]));
  } finally {
    vm.stop();
    await vm.exited;
  }
}
