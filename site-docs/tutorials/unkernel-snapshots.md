# Save and restore an unkernel guest over stdio

Use a local MCP client to boot Alpine Linux, write a note inside the guest, and save
the whole machine. Restart the MCP connection and recover the note in a second
tool call. The client talks to `mcp-v8` over standard input and output (stdio).

## 1. Connect your MCP client

Complete steps 1–4 of the Compose tutorial to build `linux-vm:local` and
create `linux-vm-demo/compose.yaml` and its `config` directory. The base
Compose file defines a single `mcp` service. These tool calls run offline
using the Alpine disk included in the image.
[Build a Linux VM tool with mcp-js and Docker Compose](unkernel-docker-compose.md)

For a desktop app that accepts `mcpServers` JSON, add this entry to its MCP
configuration. Replace `/absolute/path/to/linux-vm-demo/compose.yaml` with the
actual path on the computer where the app runs. Reconnect the app and confirm
that the `unkernel` server offers a tool named `run_js`.

```json
{
  "mcpServers": {
    "unkernel": {
      "command": "docker",
      "args": [
        "compose", "-f", "/absolute/path/to/linux-vm-demo/compose.yaml",
        "run", "--rm", "-T", "--no-deps", "-e", "PORT=",
        "--entrypoint", "/usr/local/bin/mcp-v8", "mcp",
        "--wasm-module=linux=/opt/unkernel/unkernel.wasm",
        "--init-script=@/opt/unkernel/init.js",
        "--pre-run-script=@/etc/linux-vm/before-call.js",
        "--policies-json=/etc/linux-vm/policies.json",
        "--execution-timeout=120", "--heap-memory-max=192", "--heap-store=none", "--fs-store=dir",
        "--session-db-path=/data/stdio", "--session-id=unkernel-stdio"
      ]
    }
  }
}
```

This starts a separate container from the `mcp` service. Compose mounts your
`config` directory at `/etc/linux-vm` and the `checkpoints` volume at `/data`.
The init script exposes the upstream SDK as `unkernel`. Your mounted pre-run
script defines `vmOptions` and `checkpointFile` before each tool call. The
stdio server stores its sessions under `/data/stdio`, so the HTTP service
can run at the same time using `/data/sessions`.

## 2. Save a running guest

Open the client's `run_js` tool. Set `wait` to the boolean `true`, paste
this JavaScript in the `code` field, and run the tool.

```js
const vm = await unkernel.createKernel(vmOptions);
try {
  const result = await vm.exec("sh", [
    "-c",
    "echo 'hello from stdio' > /tmp/message && cat /proc/sys/kernel/random/boot_id",
  ]);
  if (result.exitCode !== 0) throw new Error(result.stderr);

  await fs.mkdir("/work", { recursive: true });
  await vm.snapshot({
    commit: snapshot => fs.writeFile(checkpointFile, unkernel.encodeSnapshot(snapshot)),
  });
  console.log("Saved boot", result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
```

The shell writes `/tmp/message` inside Linux. The snapshot commit writes the
guest's encoded state to `/work/guest.snap` in the mcp-js session filesystem.
The tool response reports `status` as `completed`. Keep these two values:

- `output` contains `Saved boot` followed by the Linux boot ID.
- `fs` is the 64-character mcp-js filesystem ID that contains the checkpoint.

## 3. Reconnect and restore

Disconnect the `unkernel` server in your app, then reconnect it with the same
configuration. Docker starts a fresh stdio container with the same volume.
Open `run_js` again, set `wait` to `true`, paste the filesystem ID from
step 2 into the `fs` field, and put this JavaScript in `code`.

```js
const bytes = await fs.readFile(checkpointFile);
const vm = await unkernel.createKernel({
  ...vmOptions,
  restore: unkernel.decodeSnapshot(bytes),
});
try {
  const result = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id", "/tmp/message"]);
  if (result.exitCode !== 0) throw new Error(result.stderr);
  console.log(result.stdout.trimEnd());
} finally {
  vm.stop();
  await vm.exited;
}
```

The first line of `output` should match the saved boot ID. The second line
should be `hello from stdio`. To resume the latest checkpoint in another
call, omit `fs` and the server uses the `unkernel-stdio` session. Keep the
Compose volume for future calls. [mcp-js filesystem snapshots](../how-to/fs-snapshots.md)

This guest keeps its in-memory files in the checkpoint. If you attach a
writable disk, keep its backing file in the state it had at snapshot time and
use the same kernel and device configuration when restoring.
[Upstream snapshot API](https://github.com/pithings/unkernel/blob/v0.3.0-261202-b033dc7/README.md#save-and-restore-a-machine)

For outbound TCP and UDP, complete the optional networking section after
step 6 of the Compose tutorial and keep its `wisp` service running. In the
client's `args`, insert `"-f", "/absolute/path/to/linux-vm-demo/compose.network.yaml"`
immediately after the base Compose path and before `"run"`, then reconnect.
Compose now mounts `config-network` at `/etc/linux-vm`. Use the same network
configuration for saving and restoring a networked guest.
