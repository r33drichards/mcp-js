# Save and restore an unkernel guest over stdio

Write two JavaScript files. The first boots Linux, writes a note in the guest,
and saves a checkpoint. The second reads the checkpoint and resumes the guest
in a new server process. Both files use unkernel's public JavaScript API and
the mcp-js `fs` global directly.

The client and server both run inside the standalone Docker image. They exchange
MCP messages over standard input and output (stdio).

## 1. Prepare the image

Complete steps 1–4 of the Compose tutorial to build `linux-vm:local`,
create the configuration and `compose.yaml`, and start the server. Stay in
the `linux-vm-demo` directory for the commands below.
[Build a Linux VM tool with mcp-js and Docker Compose](unkernel-docker-compose.md)

Each stdio call starts a temporary container from the `mcp` service using
its own server arguments. It shares the `checkpoints` volume mounted at
`/data`. The HTTP server keeps its sessions under `/data/sessions`. This
walkthrough creates its own session and checkpoint under `/data/stdio`.

The image includes a build of `mcp-v8` that supports operator init scripts.
Check the binary inside the image.

```bash
docker compose run --rm -T --no-deps --entrypoint mcp-v8 mcp --help | grep -F -- '--init-script'
```

The included stdio client, `/opt/unkernel/call.mjs`, starts that binary with
`--init-script @/opt/unkernel/init.js` and
`--wasm-module linux=/opt/unkernel/unkernel.wasm`. The init script makes
the official unkernel SDK available as `globalThis.unkernel` before your code
runs. The Wasm flag provides the compiled Linux kernel as `__wasm_linux`.
The stdio server loads the packaged `/etc/unkernel/policies.json`. The
client sends your file unchanged as the `code` argument of `run_js`.

## 2. Write a guest file and save the machine

Create `stdio-save.js` in your editor with this JavaScript.

```js
const { createKernel, encodeSnapshot } = globalThis.unkernel;

const vm = await createKernel({ kernel: __wasm_linux, memoryMiB: 64, worker: false });
try {
  const result = await vm.exec("sh", [
    "-c",
    "echo 'hello from the first call' > /tmp/message && cat /proc/sys/kernel/random/boot_id",
  ]);
  if (result.exitCode !== 0) throw new Error(result.stderr);

  await fs.mkdir("/work", { recursive: true });
  await vm.snapshot({
    commit: (snapshot) => fs.writeFile("/work/guest.snap", encodeSnapshot(snapshot)),
  });
  console.log("Saved boot", result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
```

Send the script to `run_js` with the following command.

```bash
docker compose run --rm -T --no-deps --entrypoint node mcp /opt/unkernel/call.mjs < stdio-save.js
```

`__wasm_linux` is the kernel module preloaded by mcp-js. Inside the guest,
BusyBox writes `/tmp/message`. Outside the guest, `encodeSnapshot` produces
bytes for `fs.writeFile` in the **mcp-js session filesystem**. The machine
pauses while the commit runs and stops when the write succeeds. The
completed tool call returns the filesystem ID containing `/work/guest.snap`.
Keep both IDs printed by the client. Your values will differ.

```text
Saved boot 12d05ace-9975-4ed2-9caf-973afd0937b7
Filesystem ID: 9a447562e1b48c9e984bae269cb9710c1db80c4c39ab1a6b43292fd5a6865e28
```

## 3. Read the checkpoint and resume the guest

Create `stdio-restore.js` next to `stdio-save.js`.

```js
const { createKernel, decodeSnapshot } = globalThis.unkernel;

const bytes = await fs.readFile("/work/guest.snap");
const vm = await createKernel({
  kernel: __wasm_linux,
  memoryMiB: 64,
  worker: false,
  restore: decodeSnapshot(bytes),
});
try {
  const boot = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id"]);
  if (boot.exitCode !== 0) throw new Error(boot.stderr);
  console.log("Restored boot", boot.stdout.trim());

  const note = await vm.exec("cat", ["/tmp/message"]);
  if (note.exitCode !== 0) throw new Error(note.stderr);
  console.log(note.stdout.trimEnd());
} finally {
  vm.stop();
  await vm.exited;
}
```

```bash
docker compose run --rm -T --no-deps --entrypoint node mcp /opt/unkernel/call.mjs < stdio-restore.js
```

A new server process opens the named session's latest filesystem. Check
that Linux reports the same boot ID you saved and that the note is there.

```text
Restored boot 12d05ace-9975-4ed2-9caf-973afd0937b7
hello from the first call
```

To revisit an older save, replace the example ID below with its printed
64-character filesystem ID. Supplying the ID opens that version separately
and leaves the named session at its latest save.

```bash
docker compose run --rm -T --no-deps --entrypoint node mcp /opt/unkernel/call.mjs \
  9a447562e1b48c9e984bae269cb9710c1db80c4c39ab1a6b43292fd5a6865e28 < stdio-restore.js
```

## Use a stdio MCP client directly

For an app that accepts `mcpServers` JSON, enter the following configuration.
Replace the path ending in `compose.yaml` with the absolute path on your
computer. The app starts the packaged server and can send either JavaScript
file above to `run_js` as `code` with `wait: true`.

```json
{
  "mcpServers": {
    "unkernel": {
      "command": "docker",
      "args": [
        "compose", "-f", "/absolute/path/to/linux-vm-demo/compose.yaml",
        "run", "--rm", "-T", "--no-deps", "--entrypoint", "mcp-v8", "mcp",
        "--wasm-module=linux=/opt/unkernel/unkernel.wasm",
        "--init-script=@/opt/unkernel/init.js",
        "--heap-memory-max=192", "--heap-store=none", "--fs-store=dir",
        "--session-db-path=/data/stdio", "--session-id=unkernel-tutorial",
        "--policies-json=/etc/unkernel/policies.json"
      ]
    }
  }
}
```

To run extra JavaScript just before each submitted file, append
`"--pre-run-script=console.log('starting guest script')"` as another entry in
`args` and restart the app's MCP server. The message will appear in the tool
output before your script logs anything. The order is init script, pre-run
script, then your code. With heap persistence disabled, every call starts a
fresh JavaScript isolate and runs the init script again.
[Pre-run scripts](../how-to/pre-run-scripts.md)

Use a single running server per stdio store. Close the app's MCP connection
before invoking the one-shot terminal client again so it can reopen
`/data/stdio`. Both use the same named session, `unkernel-tutorial`.

## Where the checkpoint lives

`/work/guest.snap` belongs to the mcp-js session filesystem. The image's
filesystem policy grants your JavaScript the operations required to create
`/work` and read and write that snapshot. The stdio server stores the
filesystem's chunks and manifests in the volume under `/data/stdio/fs-blobs`.
Keep the volume to preserve your checkpoints across runs. To save later
guest changes, use `vm.snapshot({ commit: … })` again and keep the new
filesystem ID. [mcp-js filesystem snapshots](../how-to/fs-snapshots.md)

This diskless guest keeps its in-memory files in the checkpoint. If you attach
a distro image or writable disk, preserve its backing files separately in
their checkpoint-time state. Restore with the same kernel build, CPU count,
and device configuration. [unkernel snapshot and restore](https://github.com/pithings/unkernel/blob/v0.3.0-261202-b033dc7/README.md#save-and-restore-a-machine)
