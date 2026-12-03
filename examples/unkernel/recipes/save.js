const { bootGuest, saveGuest } = await import("http://127.0.0.1:8000/unkernel.mjs");
const vm = await bootGuest();

try {
  const result = await vm.exec("sh", [
    "-c",
    "echo 'hello from unkernel' > /tmp/note && cat /proc/sys/kernel/random/boot_id",
  ]);
  if (result.exitCode !== 0) throw new Error(result.stderr || "Saving the guest note failed");
  await saveGuest(vm);
  console.log("Saved boot", result.stdout.trim());
} finally {
  await vm.stop();
}
