const vm = await unkernel.createKernel(vmOptions);
try {
  const install = await vm.exec("apk", ["add", "--no-cache", "tree"], { user: "root" });
  if (install.exitCode !== 0) throw new Error(install.stderr || "Installing tree failed");
  const version = await vm.exec("tree", ["--version"]);
  if (version.exitCode !== 0) throw new Error(version.stderr || "Reading the tree version failed");
  console.log(version.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
