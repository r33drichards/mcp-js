const { createKernel } = globalThis.unkernel;
const vm = await createKernel({ kernel: __wasm_linux, memoryMiB: 64 });

try {
  const result = await vm.exec("uname", ["-sm"]);
  if (result.exitCode !== 0) throw new Error(result.stderr || "uname failed");
  console.log(result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
