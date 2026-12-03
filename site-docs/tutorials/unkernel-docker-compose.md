# Run unkernel locally with Docker Compose

Run BusyBox commands inside a Linux guest hosted by the published
`wholelottahoopla/mcp-js:0.23.2` image. Save the guest, replace the server
container, and recover its boot ID and a file from its `/tmp`. All examples
use the real MCP `run_js` tool.

You need Git, Docker with Compose v2 (`docker compose`), and a shell such as
Bash, zsh, or WSL. Docker installs the example's Node dependencies inside a
container. The server and kernel both come prebuilt.

## 1. Get the example and install unkernel

If you already have a checkout containing `examples/unkernel/compose.yaml`,
start at its root. For a fresh checkout:

```bash
git clone https://github.com/r33drichards/mcp-js.git
cd mcp-js
```

When following an unmerged pull request, check out its branch first.
Then start the stack:

```bash
cd examples/unkernel
docker compose version
docker compose pull
docker compose up -d --wait
docker compose ps
```

The `sdk` service runs `compose/start-sdk.sh` in `node:24-bookworm-slim`.
This is the install command Compose has just run inside that container:

```sh
npm install --prefix /assets --no-save --no-package-lock --no-fund --no-audit \
  unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2 @modelcontextprotocol/sdk@1.32.2
```

The `unkernel` package in the `assets` volume contains the Wasm kernel and
a BusyBox root filesystem. The script
bundles the JavaScript in `linux.mjs` with `unkernel/web` and serves the
result at `http://sdk:8000/unkernel.mjs` **inside the Compose network**.
Startup needs network access to Docker Hub and npm.

The `mcp` service mounts `assets` read-only. Its startup flag
`--wasm-module=linux=/assets/node_modules/unkernel/dist/unkernel.wasm` makes
the compiled module available to each tool call as `__wasm_linux`. The SDK
supplies the host functions it needs to boot. Verify the installed version,
the Wasm mount, and the loaded policies:

```bash
docker compose exec -T sdk node -p 'require("unkernel/package.json").version'
docker compose exec -T mcp ls -lh /assets/node_modules/unkernel/dist/unkernel.wasm
docker compose logs mcp
```

Expect `0.3.0-261202-b033dc7`, a roughly 13 MB kernel file, and log entries
for the `linux` Wasm module and the `modules` and `filesystem` policy chains.

## 2. Connect a client and run Linux commands

The local **Streamable HTTP** endpoint is `http://127.0.0.1:8787/mcp`. You can
enter that URL in an MCP client, or use the terminal client included here.
Define this shell function in the same terminal for the remaining steps:

```bash
run_js() { docker compose exec -T sdk node client.mjs "$@"; }
```

It sends JavaScript from standard input to `run_js` with `wait: true` and
prints the console output and filesystem ID. With no argument it sets the
`X-MCP-Session-Id` header to `unkernel-compose`. To use a different MCP
client, give it that header or pass the saved ID as the tool's `fs` argument.
Paste the JavaScript between the `JS` lines into the tool's `code` field.

```bash
run_js <<'JS'
const { bootGuest } = await import("http://sdk:8000/unkernel.mjs");
const vm = await bootGuest();
try {
  const result = await vm.exec("uname", ["-sm"]);
  console.log(result.stdout.trim(), "exit", result.exitCode);
  const pipeline = await vm.exec("sh", ["-c", "printf 'one\\ntwo\\n' | wc -l"]);
  console.log(pipeline.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
JS
```

Expect `Linux aarch64 exit 0`, followed by `2`. `vm.exec(program, argv)`
returns `stdout`, `stderr`, `exitCode`, and `signal`. Pass arguments as an
array. Use BusyBox `sh -c` when a command needs a pipe or redirection. Both
commands run in the guest. `bootGuest()` starts fresh each time.

## 3. Allow the SDK import and checkpoint operations

The Compose file passes `--allow-external-modules` and
`--policies-json=/etc/unkernel/policies.json` to the server. That JSON file
loads the two Rego files from the bind-mounted `compose/` directory. The
`file://` URLs in the JSON refer to policy files inside the server container.

```json
{
  "modules": {
    "policies": [{ "url": "file:///etc/unkernel/modules.rego" }]
  },
  "filesystem": {
    "policies": [{ "url": "file:///etc/unkernel/filesystem.rego" }]
  }
}
```

In `compose/modules.rego`, allow the exact URL that the SDK service serves:

```rego
package mcp.modules

default allow = false

allow if {
    input.specifier_type == "url"
    input.resolved_url == "http://sdk:8000/unkernel.mjs"
}
```

In `compose/filesystem.rego`, grant the three operations the checkpoint
helper needs. These paths belong to the mcp-js session filesystem. The guest
uses its own Linux filesystem for commands such as `cat /tmp/note`.

```rego
package mcp.filesystem

default allow = false

allow if {
    input.operation == "mkdir"
    input.path == "/work"
}

allow if {
    input.operation in {"readFile", "writeFile"}
    input.path == "/work/guest.snap"
}
```

The shipped rules already match these examples. Try each of these checks
separately. Each should exit with a policy denial:

```bash
printf '%s\n' 'await import("http://sdk:8000/other.mjs")' | run_js
printf '%s\n' 'await fs.readFile("/work/other.snap")' | run_js
```

If you choose a different checkpoint path, change `checkpointPath` in
`linux.mjs` and the matching filesystem rules. Run
`docker compose up -d --force-recreate --wait` to rebundle the helper and
reload policies. These examples require only the module and filesystem
policies. [Module policies](../how-to/module-imports.md) · [Filesystem policies](../how-to/filesystem.md)

## 4. Save a running guest to the filesystem

```bash
run_js <<'JS'
const { bootGuest, saveGuest } = await import("http://sdk:8000/unkernel.mjs");
const vm = await bootGuest();
try {
  const result = await vm.exec("sh", ["-c",
    "echo 'saved in the guest' > /tmp/note && cat /proc/sys/kernel/random/boot_id"
  ]);
  if (result.exitCode !== 0) throw new Error(result.stderr);
  await saveGuest(vm);
  console.log("Saved boot", result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
JS
```

Record the **Linux boot ID** and the **64-character filesystem ID**. The
boot ID identifies the running Linux system. The filesystem ID identifies
the version of the mcp-js filesystem holding its checkpoint.

In `linux.mjs`, `saveGuest(vm)` creates `/work` and commits the machine's
binary snapshot with `fs.writeFile`. The guest stops after the write succeeds:

```js
await vm.snapshot({
  commit: (snapshot) => fs.writeFile("/work/guest.snap", encodeSnapshot(snapshot)),
});
```

The `mcp` flags `--heap-store=none --fs-store=dir --session-db-path=/data/sessions`
give each call a fresh JavaScript isolate and store the session filesystem in
the Docker volume mounted at `/data`. The guest file `/tmp/note` is inside the
checkpoint. The virtual file `/work/guest.snap` is represented by chunks and
metadata in the volume.

## 5. Recreate the container and restore the guest

```bash
docker compose up -d --no-deps --force-recreate --wait mcp
```

```bash
run_js <<'JS'
const { restoreGuest } = await import("http://sdk:8000/unkernel.mjs");
const vm = await restoreGuest();
try {
  const result = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id", "/tmp/note"]);
  if (result.exitCode !== 0) throw new Error(result.stderr);
  console.log(result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
JS
```

Compare the first output line with the boot ID from the save. The second
line should read `saved in the guest`. `restoreGuest()` reads the snapshot as
bytes and passes `restore: decodeSnapshot(bytes)` to `createKernel` with the
same kernel and boot options.

To restore **an older checkpoint**, pass its filesystem ID to the same shell
function: replace the first line of the restore example with
`run_js YOUR_SAVED_FILESYSTEM_ID <<'JS'`. The client mounts that version using
the MCP `fs` argument, leaving the default session at its current version.
To keep changes made after restoring, import `saveGuest` alongside
`restoreGuest`, call `await saveGuest(vm)` after a successful command and before
`vm.stop()`, and record the filesystem ID from the completed call.

## Stop or troubleshoot the stack

- **Keep your checkpoints.** Run `docker compose down` to stop the services.
  From this same Compose project, `docker compose up -d --wait` reuses the
  named volumes. Adding `-v` to `down` deletes them, including the checkpoints.
- **Port already in use.** Set `export UNKERNEL_PORT=8788` before bringing up
  the stack. The endpoint then becomes `http://127.0.0.1:8788/mcp`.
- **Startup or import failure.** Check `docker compose logs sdk mcp`. The SDK
  service must be healthy, and the import URL must match the policy exactly.
  On a network with a corporate proxy, configure its CA for npm and include
  `sdk`, `mcp`, `localhost`, and `127.0.0.1` in the containers' proxy bypass
  settings for service-to-service connections.
- **Checkpoint missing.** A restore needs a successful save and either the
  original session or its filesystem ID. Keep the named volume mounted at
  `/data`. If you add distro images or writable disks to this diskless
  example, keep their checkpoint-time contents and restore with the same
  kernel build, CPU count, and devices. [unkernel snapshot compatibility](https://github.com/pithings/unkernel/blob/v0.3.0-261202-b033dc7/README.md#save-and-restore-a-machine)
