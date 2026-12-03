const { bootGuest } = await import("http://127.0.0.1:8000/unkernel.mjs");
const vm = await bootGuest();

try {
  const result = await vm.exec("uname", ["-sm"]);
  if (result.exitCode !== 0) throw new Error(result.stderr || "uname failed");
  console.log(result.stdout.trim());
} finally {
  await vm.stop();
}
