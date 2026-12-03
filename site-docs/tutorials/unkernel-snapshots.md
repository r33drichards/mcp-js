# Save and restore an unkernel guest over stdio

Write two JavaScript files. The first boots Linux, writes a note in the guest,
and saves a checkpoint. The second reads the checkpoint and resumes the guest
in a new server process. Both files use unkernel's public JavaScript API and
the mcp-js `fs` global directly.

This walkthrough is for a locally installed `mcp-v8` server. The standalone
Docker image includes the server, unkernel and a terminal client.
[Run unkernel locally with Docker Compose](unkernel-docker-compose.md)

## 1. Prepare the stdio client

Start in the root of the mcp-js checkout with Node.js 24, npm, and `mcp-v8`
v0.23.2 on your PATH. Each command below uses the `examples/unkernel`
directory. [Server binaries for v0.23.2](https://github.com/r33drichards/mcp-js/releases/tag/v0.23.2)

```bash
mcp-v8 --version
cd examples/unkernel
npm install --prefix . --no-save --no-package-lock \
  unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2 @modelcontextprotocol/sdk@1.32.2
```

`call.mjs` reads your JavaScript from standard input, bundles its npm imports
using esbuild, and sends it to the `run_js` tool. It starts a local server,
waits for your call to finish, prints the result, and closes the server.

## 2. Write a guest file and save the machine

Create `save.js` in your editor with this JavaScript.

```js
import { createKernel, encodeSnapshot } from "unkernel/web";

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
node call.mjs < save.js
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

Create `restore.js` next to `save.js`.

```js
import { createKernel, decodeSnapshot } from "unkernel/web";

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
node call.mjs < restore.js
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
node call.mjs 9a447562e1b48c9e984bae269cb9710c1db80c4c39ab1a6b43292fd5a6865e28 < restore.js
```

## Where the checkpoint lives

| Setting in `call.mjs` | What it does |
| --- | --- |
| `--wasm-module linux=node_modules/unkernel/dist/unkernel.wasm` | Makes the compiled kernel available as `__wasm_linux` inside each call. |
| `--heap-store none` | Lets V8 run preloaded Wasm. Each call starts with fresh JavaScript state. |
| `--fs-store dir --session-db-path ./state` | Stores filesystem chunks and manifests under `./state/fs-blobs` and keeps session history under `./state`. |
| `--session-id unkernel-tutorial` | Reopens the latest filesystem for this stdio session when you omit an explicit filesystem ID. |

Keep the whole `examples/unkernel/state/` directory across restarts. To save
later guest changes, call `vm.snapshot({ commit: … })` again before stopping
the restored VM, then keep the new tool call's filesystem ID.
[mcp-js filesystem snapshots](../how-to/fs-snapshots.md)

This diskless guest keeps its in-memory files in the checkpoint. If you attach
a distro image or writable disk, preserve its backing files separately in
their checkpoint-time state. Restore with the same kernel build, CPU count,
and device configuration. [unkernel snapshot and restore](https://github.com/pithings/unkernel/blob/v0.3.0-261202-b033dc7/README.md#save-and-restore-a-machine)
