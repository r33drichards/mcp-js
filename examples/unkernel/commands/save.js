const { createKernel, encodeSnapshot } = await import("http://127.0.0.1:8000/unkernel.mjs");
const vm = await createKernel({ kernel: __wasm_linux, memoryMiB: 64 });

try {
  const result = await vm.exec("sh", [
    "-c",
    "echo 'hello from unkernel' > /tmp/note && cat /proc/sys/kernel/random/boot_id",
  ]);
  if (result.exitCode !== 0) throw new Error(result.stderr || "Saving the guest note failed");
  await fs.mkdir("/work", { recursive: true });
  await vm.snapshot({
    commit: (snapshot) => fs.writeFile("/work/guest.snap", encodeSnapshot(snapshot)),
  });
  console.log("Saved boot", result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
