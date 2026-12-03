const { createKernel, decodeSnapshot } = await import("http://127.0.0.1:8000/unkernel.mjs");
const bytes = await fs.readFile("/work/guest.snap");
const vm = await createKernel({ kernel: __wasm_linux, restore: decodeSnapshot(bytes) });

try {
  const bootId = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id"]);
  if (bootId.exitCode !== 0) throw new Error(bootId.stderr || "Reading the boot ID failed");
  const note = await vm.exec("cat", ["/tmp/note"]);
  if (note.exitCode !== 0) throw new Error(note.stderr || "Reading the guest note failed");
  console.log("Restored boot", bootId.stdout.trim());
  console.log(note.stdout.trimEnd());
} finally {
  vm.stop();
  await vm.exited;
}
