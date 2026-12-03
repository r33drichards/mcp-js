import { bootGuest, restoreGuest, saveGuest } from "./linux.mjs";

async function exec(vm, program, args) {
  const result = await vm.exec(program, args);
  if (result.exitCode !== 0) {
    throw new Error(result.stderr || `${program} failed`);
  }
  return result.stdout.trim();
}

export async function save() {
  const vm = await bootGuest();
  try {
    await exec(vm, "sh", ["-c", "echo 'hello from the first call' > /tmp/message"]);
    const bootId = await exec(vm, "cat", ["/proc/sys/kernel/random/boot_id"]);
    await saveGuest(vm);
    console.log(`Saved boot ${bootId}`);
  } finally {
    vm.stop();
    await vm.exited;
  }
}

export async function restore() {
  const vm = await restoreGuest();
  try {
    const bootId = await exec(vm, "cat", ["/proc/sys/kernel/random/boot_id"]);
    console.log(`Restored boot ${bootId}`);
    console.log(await exec(vm, "cat", ["/tmp/message"]));
  } finally {
    vm.stop();
    await vm.exited;
  }
}
