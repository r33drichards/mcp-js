const { createKernel } = await import("http://127.0.0.1:8000/unkernel.mjs");
const vm = await createKernel({ kernel: __wasm_linux, memoryMiB: 64 });

try {
  const result = await vm.exec("uname", ["-sm"]);
  if (result.exitCode !== 0) throw new Error(result.stderr || "uname failed");
  console.log(result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
