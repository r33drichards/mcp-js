# Save and restore an unkernel guest

Boot a Linux shell in one `run_js` call, write a message to its `/tmp`, and read
that message in another call after restarting `mcp-v8`. The two calls print
Linux's boot ID so you can verify that the second call resumed the same boot.
For a local MCP endpoint you can use from your own client, see
[Run unkernel locally with Docker Compose](unkernel-docker-compose.md).

Two filesystems participate. Inside Linux, BusyBox writes `/tmp/message`.
Outside Linux, the JavaScript wrapper writes an unkernel checkpoint to
`/work/guest.snap` in the **mcp-js session filesystem**. The completed MCP
call returns a filesystem ID identifying the version that contains that file.

## 1. Install the example

Start in the root of the mcp-js checkout with Node.js 24, npm, and the
`mcp-v8` server on your PATH. The example was tested with server v0.23.2 and
uses unkernel's bundled BusyBox system. [Server binaries for v0.23.2](https://github.com/r33drichards/mcp-js/releases/tag/v0.23.2)

```bash
mcp-v8 --version
cd examples/unkernel
npm install --prefix . --no-save --no-package-lock \
  unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2 @modelcontextprotocol/sdk@1.32.2
npx --no-install esbuild guest.mjs --bundle --platform=browser \
  --format=iife --global-name=Guest --minify \
  '--define:import.meta.url="file:///unkernel/web.mjs"' \
  --outfile=guest.bundle.js
```

The bundle supplies unkernel's JavaScript host functions. Its fixed module URL
gives the browser SDK a base for resolving asset names. The VM receives its
actual kernel from the preloaded `__wasm_linux` global. Guest networking and
optional browser devices are unnecessary for this example.

## 2. Save the running guest

```bash
node call.mjs save
```

The client starts a local `mcp-v8` server over stdio, invokes `run_js` with
`wait: true`, prints the result, and closes the server. Look for these two
lines among the server logs. Your IDs will differ.

```text
Saved boot 12d05ace-9975-4ed2-9caf-973afd0937b7
Filesystem ID: 9a447562e1b48c9e984bae269cb9710c1db80c4c39ab1a6b43292fd5a6865e28
```

`guest.mjs` calls `bootGuest()` from `linux.mjs`, then runs a guest command
that writes `/tmp/message`. In `linux.mjs`, `bootGuest()` gives the kernel
64 MiB of guest memory and `saveGuest(vm)` writes the checkpoint to the
mcp-js filesystem:

```js
const checkpointPath = "/work/guest.snap";

export async function saveGuest(vm) {
  await fs.mkdir("/work", { recursive: true });
  await vm.snapshot({
    commit: (snapshot) => fs.writeFile(checkpointPath, encodeSnapshot(snapshot)),
  });
}
```

`encodeSnapshot` produces binary bytes. Pass them directly to `fs.writeFile`.
The VM pauses during the commit and stops after the write succeeds. At the
outer layer, `wait: true` lets the client check that mcp-js completed the run
and produced a filesystem ID before using that version.

## 3. Restore after restarting the server

From the same directory, run:

```bash
node call.mjs restore
```

This starts a new server process. The client uses the same session name and
local store, so mcp-js mounts that session's latest filesystem. The new
JavaScript isolate calls `restoreGuest()` from `linux.mjs`. It reads the file
as bytes and passes the saved guest to unkernel:

```js
const options = { kernel: __wasm_linux, memoryMiB: 64, worker: false };

export async function restoreGuest() {
  const bytes = await fs.readFile(checkpointPath);
  return createKernel({ ...options, restore: decodeSnapshot(bytes) });
}
```

The restored guest runs `cat /proc/sys/kernel/random/boot_id` and
`cat /tmp/message`. Compare the boot ID with the one from the save:

```text
Restored boot 12d05ace-9975-4ed2-9caf-973afd0937b7
hello from the first call
```

To open a particular saved version, pass its 64-character filesystem ID.
For example, after two saves, supply the **first** ID to recover the first
boot. The example uses a separate invocation without the named session when
you supply an ID.

```bash
node call.mjs restore YOUR_SAVED_FILESYSTEM_ID
```

## Where the checkpoint lives

| Setting in `call.mjs` | What it does |
| --- | --- |
| `--wasm-module linux=node_modules/unkernel/dist/unkernel.wasm` | Makes the compiled kernel available as `__wasm_linux` inside each call. |
| `--heap-store none` | Lets V8 run preloaded Wasm. Each call starts with fresh JavaScript state. |
| `--fs-store dir --session-db-path ./state` | Stores filesystem chunks and manifests under `./state/fs-blobs` and keeps the session history under `./state`. |
| `--session-id unkernel-tutorial` | Reopens the latest filesystem for this stdio session when no explicit filesystem ID is supplied. |

`/work/guest.snap` is a file in the mounted mcp-js filesystem. On the host,
keep the whole `examples/unkernel/state/` directory across restarts. To read
the checkpoint, mount its filesystem ID and use `fs.readFile` on the virtual
path. To save later guest changes, call `vm.snapshot({ commit: … })` again
before stopping the restored VM, and keep the new completed run's filesystem
ID. [mcp-js filesystem snapshots](../how-to/fs-snapshots.md)

This diskless guest keeps its in-memory files in the checkpoint. If you attach
a distro image or writable disk, preserve those backing files separately in
their checkpoint-time state. Restore with the same kernel build, CPU count,
and device configuration. [unkernel snapshot and restore](https://github.com/pithings/unkernel/blob/v0.3.0-261202-b033dc7/README.md#save-and-restore-a-machine)
