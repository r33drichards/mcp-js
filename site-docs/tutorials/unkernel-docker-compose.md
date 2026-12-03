# Run unkernel locally with Docker Compose

Write JavaScript on your computer and run it inside the mcp-js `run_js`
tool. In this walkthrough you'll run `uname` in a Linux guest, save the
running guest to a file, replace the Docker container, and read a note
from the restored guest. You can then build your own image and run the same
JavaScript on it. The hosted-image walkthrough needs Docker, a terminal,
and a text editor.

**Where does the JavaScript run?** One Docker container runs mcp-js and
includes the unkernel WebAssembly (Wasm) kernel, its JavaScript SDK, and a
small Linux system with BusyBox commands. Your JavaScript calls unkernel
directly. The included terminal client sends your source to the tool over
the Model Context Protocol (MCP). You can also paste the same code into
`run_js` in your own MCP client.

## 1. Get Docker running

| Your computer | Where to start |
| --- | --- |
| macOS | Install Docker Desktop for your Mac's chip, open Docker Desktop and wait for its engine to start. Open Terminal. [Docker Desktop for Mac](https://docs.docker.com/desktop/setup/install/mac-install/) |
| Windows | Install Docker Desktop using its WSL 2 backend and enable integration for your Linux distribution. Open that distribution's terminal, such as Ubuntu, for the commands below. [Install WSL](https://learn.microsoft.com/en-us/windows/wsl/install) · [Docker Desktop for Windows](https://docs.docker.com/desktop/setup/install/windows-install/) · [WSL integration](https://docs.docker.com/desktop/features/wsl/) |
| Linux | Install Docker Engine and the Compose plugin for your distribution. Start the engine and open a terminal with access to it. [Docker Engine](https://docs.docker.com/engine/install/) · [Compose plugin](https://docs.docker.com/compose/install/linux/) |

```bash
docker version
docker compose version
```

The first command should show both **Client** and **Server**. If it only shows a
client or reports a connection error, start Docker and retry. The second
command should print a Compose version. Docker Desktop includes Compose.

## 2. Start the standalone image

The standalone image lives in GitHub Container Registry (GHCR) at
`ghcr.io/r33drichards/mcp-js-unkernel`. The image includes the server from mcp-js
commit `200ca608`, which supports operator-provided JavaScript preloads. The image runs on Intel/AMD and ARM64 computers.
To start the published image you need one small Compose file on your computer.
Open a terminal in a writable location and create a project folder:

```bash
mkdir -p unkernel-demo
cd unkernel-demo
```

**Trying PR #364?** Select its hosted preview in this terminal. The default
`main-200ca608` tag is published when the image workflow runs on `main`.

```bash
export UNKERNEL_IMAGE=ghcr.io/r33drichards/mcp-js-unkernel:pr-364
```

To keep using that tag when you reopen the terminal, put
`UNKERNEL_IMAGE=ghcr.io/r33drichards/mcp-js-unkernel:pr-364`
in a file named `.env` beside `compose.yaml`.

Create `compose.yaml` by pasting this block into your terminal:

```bash
cat > compose.yaml <<'YAML'
name: unkernel-local
services:
  mcp:
    image: ${UNKERNEL_IMAGE:-ghcr.io/r33drichards/mcp-js-unkernel:main-200ca608}
    ports:
      - "127.0.0.1:${UNKERNEL_PORT:-8787}:8080"
    volumes:
      - checkpoints:/data
volumes:
  checkpoints:
YAML
```

From the directory containing `compose.yaml`, pull the current image and start
it. Pulling also updates a previously cached preview.

```bash
docker compose pull
docker compose up -d --wait
docker compose ps
```

Look for service `mcp`, status `healthy`, and host port `127.0.0.1:8787`.
The named volume `checkpoints` gives Docker a place to keep saved guests.
Run the remaining commands in this same directory.

For an offline copy of the image and the three editable JavaScript files,
you can also download a GitHub Actions archive. Sign in to GitHub, open the PR’s
**Unkernel Docker image** run and download the artifact for your CPU
(`unkernel-linux-amd64` or `unkernel-linux-arm64`). Unzip it, open a
terminal in the directory containing its `compose.yaml`, and run:

```bash
unset UNKERNEL_IMAGE
docker image load -i unkernel-image.tar.gz
docker compose up -d --wait --pull never
```

Use the supplied Compose file and omit the preview override from any
`.env` file when running the archive. It includes the three editable
JavaScript files used below. [PR #364 checks](https://github.com/r33drichards/mcp-js/pull/364/checks)

## 3. Write JavaScript that runs a Linux command

Open a text editor in your project folder. Create `uname.js` with the
following contents, or open the copy in the preview download:

```js
const { createKernel } = globalThis.unkernel;
const vm = await createKernel({ kernel: __wasm_linux, memoryMiB: 64 });

try {
  const result = await vm.exec("uname", ["-sm"]);
  if (result.exitCode !== 0) throw new Error(result.stderr || "uname failed");
  console.log(result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
```

Before mcp-js runs your file, its `--init-script` loads the packaged
`unkernel/web` SDK onto `globalThis.unkernel`. The `--wasm-module` flag
provides the compiled kernel as `__wasm_linux`. Both globals are available
to code submitted through any MCP client.
`createKernel` boots a guest with 64 MiB of memory. `vm.exec` takes a Linux
program and its arguments and returns `stdout`, `stderr`, and `exitCode`.

Save the file and run it from the same terminal as before:

```bash
docker compose exec -T mcp run-js < uname.js
```

The shell reads your local file and the included client sends its contents
as the `code` argument to `run_js` with `wait: true`. You should see
`Linux aarch64` and a `Filesystem ID:` line. `uname` reports the guest
architecture even on an Intel or AMD computer.

To experiment, change the `vm.exec` line in `uname.js` and rerun the same
terminal command. For example, this pipeline prints `2`:

```js
const result = await vm.exec("sh", ["-c", "printf 'one\\ntwo\\n' | wc -l"]);
```

## 4. Write the snapshot to the mcp-js filesystem

Create or open `save.js` in the same folder:

```js
const { createKernel, encodeSnapshot } = globalThis.unkernel;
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
```

The shell inside the guest writes `/tmp/note` and prints the Linux boot ID.
The JavaScript outside the guest writes a different file, `/work/guest.snap`,
in the **mcp-js session filesystem**. `vm.snapshot` pauses the guest.
Its `commit` callback encodes the snapshot as bytes and gives them directly
to `fs.writeFile`. The guest stops when that write succeeds.

```bash
docker compose exec -T mcp run-js < save.js
```

You'll see two IDs. Keep both for the next step:

```text
Saved boot 12d05ace-9975-4ed2-9caf-973afd0937b7
Filesystem ID: 9a447562e1b48c9e984bae269cb9710c1db80c4c39ab1a6b43292fd5a6865e28
```

The **boot ID** identifies this running Linux guest. The **filesystem ID**
identifies the version of the mcp-js filesystem containing `/work/guest.snap`.
Docker keeps the filesystem data and session history under `/data/sessions`
in the `checkpoints` volume. This diskless BusyBox guest keeps its files
inside the snapshot. A guest with a separate writable disk also needs the
corresponding disk contents at restore time. [Upstream snapshot API](https://github.com/pithings/unkernel/blob/v0.3.0-261202-b033dc7/README.md#save-and-restore-a-machine)

## 5. Read the bytes and restore the guest

Create or open `restore.js` in the same folder:

```js
const { createKernel, decodeSnapshot } = globalThis.unkernel;
const bytes = await fs.readFile("/work/guest.snap");
const vm = await createKernel({ kernel: __wasm_linux, restore: decodeSnapshot(bytes) });

try {
  const bootId = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id"]);
  if (bootId.exitCode !== 0) throw new Error(bootId.stderr || "Reading the boot ID failed");
  const note = await vm.exec("cat", ["/tmp/note"]);
  if (note.exitCode !== 0) throw new Error(note.stderr || "Reading the guest note failed");
  console.log("Restored boot", bootId.stdout.trim());
  console.log(note.stdout.trimEnd());
} finally {
  vm.stop();
  await vm.exited;
}
```

Replace the container and run the file:

```bash
docker compose up -d --force-recreate --wait
docker compose exec -T mcp run-js < restore.js
```

Expect `Restored boot` with the **same boot ID** you saved, then
`hello from unkernel`. The new container reads the checkpoint from the volume.
The terminal client sends the session name `unkernel-compose`, which reopens
the latest filesystem for that session.

To try an earlier checkpoint, replace the example ID below with the
64-character filesystem ID from that save. This opens the selected version
in a separate session and preserves your current session's latest version.

```bash
docker compose exec -T mcp run-js 9a447562e1b48c9e984bae269cb9710c1db80c4c39ab1a6b43292fd5a6865e28 < restore.js
```

## 6. Paste JavaScript into your own MCP client

If you already use an MCP client, add a **Streamable HTTP** server with URL
`http://127.0.0.1:8787/mcp`. Choose the **run_js** tool, paste the contents
of any script above into its **code** field, and set **wait** to `true` to
see the completed result. The equivalent tool arguments for a first call
look like this:

```json
{
  "code": "const vm = await unkernel.createKernel({ kernel: __wasm_linux, memoryMiB: 64 }); try { console.log((await vm.exec('uname', ['-sm'])).stdout.trim()); } finally { vm.stop(); await vm.exited; }",
  "wait": true
}
```

To continue the terminal session, set the client initialization header
`X-MCP-Session-Id: unkernel-compose`. To select a particular filesystem,
pass its 64-character ID as the tool's `fs` argument. The client connects
to port **8787 on your computer**. mcp-js supplies the same preloaded SDK to
each client.

## 7. Configure JavaScript that runs before each call

The image starts mcp-js with `--init-script=@/opt/unkernel/init.js` and
`--wasm-module=linux=/opt/unkernel/unkernel.wasm`. The init file contains
the bundled SDK and exposes it as `globalThis.unkernel`. An init script runs
once for a fresh JavaScript heap. This image uses `--heap-store=none`, so
every tool call gets a fresh heap. The Linux snapshot you saved in step 4
persists independently in the session filesystem.

To run **your own JavaScript** just before every tool call, create
`compose.override.yaml` beside `compose.yaml` with this content. Compose
picks up the override automatically.

```yaml
services:
  mcp:
    environment:
      MCP_V8_PRE_RUN_SCRIPT: 'globalThis.sessionLabel = "local tutorial";'
```

Recreate the service and ask a new tool call to print the value:

```bash
docker compose up -d --force-recreate --wait
printf '%s\n' 'console.log(globalThis.sessionLabel)' | docker compose exec -T mcp run-js
```

Expect `local tutorial` followed by a filesystem ID. The environment
variable sets `--pre-run-script`. Its code runs after the SDK init script
and before your submitted JavaScript. Both flags also accept `@/path/to/file.js`
for a file mounted inside the container. To restore the packaged defaults,
move the override file aside and recreate the service. [Pre-run script reference](../how-to/pre-run-scripts.md)

## 8. Inspect or change the filesystem policy

The image reads its policies from `/etc/unkernel/policies.json`. The SDK
is already present and external module imports are disabled. Inspect the
configuration and the filesystem rules:

```bash
docker compose exec -T mcp cat /etc/unkernel/policies.json
docker compose exec -T mcp cat /etc/unkernel/filesystem.rego
```

JavaScript can call `fs.mkdir` on `/work` and `fs.writeFile` and
`fs.readFile` on `/work/guest.snap`. Linux commands like `cat /tmp/note`
operate inside the guest. Run these probes individually to see mcp-js
reject an external module and an unlisted filesystem path:

```bash
printf '%s\n' 'await import("https://example.com/other.mjs")' | docker compose exec -T mcp run-js
printf '%s\n' 'await fs.readFile("/work/other.snap")' | docker compose exec -T mcp run-js
```

To customize a rule **without rebuilding the image**, copy the shipped files
out of the running service:

```bash
mkdir -p policies
docker compose cp mcp:/etc/unkernel/. ./policies/
```

Open `policies/filesystem.rego` in a text editor. To allow a second
checkpoint file, replace `input.path == "/work/guest.snap"` in the
`readFile`/`writeFile` rule with this line and save the file:

```rego
    input.path in {"/work/guest.snap", "/work/second.snap"}
```

In `compose.yaml`, add the second volume entry shown below under
`services.mcp.volumes`. Then recreate the container to load the edited
policy:

```yaml
    volumes:
      - checkpoints:/data
      - ./policies:/etc/unkernel:ro
```

```bash
docker compose up -d --force-recreate --wait
```

Copy the checkpoint you saved in step 4 to the newly allowed path and read
it back:

```bash
docker compose exec -T mcp run-js <<'JS'
const bytes = await fs.readFile("/work/guest.snap");
await fs.writeFile("/work/second.snap", bytes);
console.log("Checkpoint bytes copied:", (await fs.readFile("/work/second.snap")).length);
JS
```

Expect a positive byte count followed by a filesystem ID. Both paths refer
to files in the mcp-js session. To restore from the copy, change the path in
your `restore.js` to `/work/second.snap` and run it again.
[Module policy reference](../how-to/module-imports.md) · [Filesystem policy reference](../how-to/filesystem.md)

## 9. Build your own Docker image and run it with Compose

You can package your own JavaScript in an image. This example adds a pre-run
script to the hosted image. It keeps the bundled Linux kernel, SDK, policies
and terminal client. Start in the same `unkernel-demo` folder as before.

### Create a Dockerfile

Create a small build directory and write a JavaScript file. Each tool call
will see the value your script puts on `globalThis`.

```bash
mkdir -p my-unkernel
cat > my-unkernel/before-call.js <<'JS'
globalThis.projectName = "my Linux guest";
JS
```

Now create `my-unkernel/Dockerfile`. `FROM` selects the parent image, `COPY`
adds your file, and `ENV` tells mcp-js to run it before each call.

```dockerfile
ARG BASE_IMAGE=ghcr.io/r33drichards/mcp-js-unkernel:main-200ca608
FROM ${BASE_IMAGE}
COPY --chmod=0444 before-call.js /opt/unkernel/before-call.js
ENV MCP_V8_PRE_RUN_SCRIPT=@/opt/unkernel/before-call.js
```

Build it in your terminal. Use the hosted preview as the parent while trying
PR #364. The tag `my-unkernel:local` is the name you'll use to start your
new image.

```bash
docker build --build-arg BASE_IMAGE=ghcr.io/r33drichards/mcp-js-unkernel:pr-364 \
  --tag my-unkernel:local ./my-unkernel
```

Once the default parent tag is published, the build command can be shortened
to `docker build --tag my-unkernel:local ./my-unkernel`.

### Run your new image

Select the tag you just built. The explicit `-f compose.yaml` uses the base
Compose file so the optional pre-run override from step 7 cannot replace the
value baked into your image. `--pull never` selects the image on this
computer. Compose will reuse your `checkpoints` volume.

```bash
export UNKERNEL_IMAGE=my-unkernel:local
docker compose -f compose.yaml up -d --force-recreate --wait --pull never
printf '%s\n' 'console.log(globalThis.projectName, typeof unkernel.createKernel)' | docker compose -f compose.yaml exec -T mcp run-js
docker compose -f compose.yaml exec -T mcp run-js < uname.js
```

The first tool call should print `my Linux guest function`. The second
should print `Linux aarch64`. Edit `my-unkernel/before-call.js`, repeat the
build command, and recreate the service to try your changes.

### Build the full standalone image from the project Dockerfile

To change the bundled server, SDK, or policies, start from the project's
[standalone Dockerfile](https://github.com/r33drichards/mcp-js/blob/ff1a4231efc95463f566759a432725dfc6b8eed7/examples/unkernel/Dockerfile).
This path also needs Git, internet access to download build inputs, and time
and disk space to compile the Rust server. The build runs inside Docker.

From `unkernel-demo`, download the source. The checkout commands below
select this tutorial's revision while PR #364 is open:

```bash
git clone --depth 1 https://github.com/r33drichards/mcp-js.git mcp-js-source
git -C mcp-js-source fetch --depth 1 origin refs/pull/364/head
git -C mcp-js-source checkout --detach FETCH_HEAD
```

After the tutorial merges into `main`, the clone alone is sufficient. Build
the image for your computer, select its tag, and execute your own JavaScript
against the newly built server:

```bash
docker build --tag my-unkernel:source ./mcp-js-source/examples/unkernel
export UNKERNEL_IMAGE=my-unkernel:source
docker compose -f compose.yaml up -d --force-recreate --wait --pull never
docker compose -f compose.yaml exec -T mcp run-js < uname.js
```

You should see `Linux aarch64` again. If you saved a checkpoint in step 4,
run `docker compose -f compose.yaml exec -T mcp run-js < restore.js` to
reopen it. To switch back to the hosted preview, export
`UNKERNEL_IMAGE=ghcr.io/r33drichards/mcp-js-unkernel:pr-364` and run
`docker compose -f compose.yaml up -d --force-recreate --wait`.

## Stop and start again

Run `docker compose down` to stop and remove the container. Later, return to
the same folder, run `docker compose up -d --wait` and repeat the restore
command. Docker reuses the named volume. The `-v` option on `down` also
deletes the volume and its checkpoints.

| Symptom | What to do |
| --- | --- |
| Docker cannot connect to the daemon | Start Docker Desktop or the Docker Engine service, then check that `docker version` prints a Server section. |
| The image tag is unavailable while testing the PR | Load the prebuilt artifact for your CPU as described in step 2. Confirm the loaded tag with `docker image ls ghcr.io/r33drichards/mcp-js-unkernel`. |
| Port 8787 is already in use | Run `export UNKERNEL_PORT=8788` and repeat `docker compose up -d --wait`. Your local endpoint now uses port 8788. |
| The service does not become healthy | Run `docker compose logs mcp` in the folder containing `compose.yaml`. If you supplied your own policies, check their paths and read permissions. |
| `unkernel` is undefined | Set the image tag from step 2, run `docker compose pull`, then `docker compose up -d --force-recreate --wait`. |
| Restore reports a missing checkpoint | Run the save example first, keep the `checkpoints` volume, and use the same session or pass its filesystem ID. |
