# Run unkernel locally with Docker Compose

Start one Docker container on your computer, run a Linux command inside it,
save a file in that Linux guest, then recover the file after replacing the
container. The image includes the server, the Linux kernel, the JavaScript
helpers, a terminal client, and the policies used in this walkthrough.

**What is running?** unkernel runs a Linux kernel compiled to WebAssembly
(Wasm). Its bundled BusyBox system provides commands such as `uname`, `sh`,
and `cat`. mcp-js supplies a tool called `run_js` that executes JavaScript.
The included client calls that tool over the Model Context Protocol (MCP).
You can do the entire walkthrough in a terminal before connecting an AI app.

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

The image name is `wholelottahoopla/mcp-js:unkernel-0.23.2`. The
`unkernel-` part of the tag selects the image with Linux already installed.
With the published image you need only one small file on your computer.
Open a terminal in a writable location and create a project folder:

```bash
mkdir -p unkernel-demo
cd unkernel-demo
```

**Trying the pull request before the Docker Hub tag is published?** Open the
**Unkernel Docker image** workflow run for the PR in GitHub Actions. Under **Artifacts**,
download `unkernel-linux-amd64` for Intel/AMD computers or
`unkernel-linux-arm64` for Apple silicon or ARM64 Linux. Sign in to GitHub
to download the artifact. Unzip it into `unkernel-demo` so `compose.yaml` and
`unkernel-image.tar.gz` sit together. Run `docker image load -i unkernel-image.tar.gz`
once. This loads the finished image, including unkernel, and the supplied
Compose file is ready to use. [PR #364 checks](https://github.com/r33drichards/mcp-js/pull/364/checks)

For the Docker Hub version, paste this entire block to create `compose.yaml`:

```bash
cat > compose.yaml <<'YAML'
name: unkernel-local
services:
  mcp:
    image: wholelottahoopla/mcp-js:unkernel-0.23.2
    ports:
      - "127.0.0.1:${UNKERNEL_PORT:-8787}:8080"
    volumes:
      - checkpoints:/data
volumes:
  checkpoints:
YAML
```

Start the service from the directory containing `compose.yaml`. Docker pulls
the image automatically if it is missing locally.

```bash
docker compose up -d --wait
docker compose ps
```

Look for service `mcp`, status `healthy`, and host port `127.0.0.1:8787`.
The named volume `checkpoints` gives Docker a place to keep saved guests.
Run the remaining commands in this same directory.

## 3. Run your first Linux command

```bash
docker compose exec -T mcp run-js --example uname
```

Look for `Linux aarch64` followed by a `Filesystem ID:` line. This works on an
Intel or AMD host too: `uname -sm` reports the **guest** architecture. Here
`docker compose exec` starts the included client inside the container,
`run-js` sends the request to mcp-js, and the example runs `uname` in Linux.

To run your own commands, paste the whole block below, including the final
`JS` line. This boots a fresh machine and runs a shell pipeline:

```bash
docker compose exec -T mcp run-js <<'JS'
const { bootGuest } = await import("http://127.0.0.1:8000/unkernel.mjs");
const vm = await bootGuest();
try {
  const result = await vm.exec("sh", ["-c", "printf 'one\\ntwo\\n' | wc -l"]);
  if (result.exitCode !== 0) throw new Error(result.stderr);
  console.log(result.stdout.trim());
} finally {
  await vm.stop();
}
JS
```

The output should be `2`. Change the program and argument array in
`vm.exec(program, args)` to try another command, such as
`vm.exec("ls", ["/"])`. Each `bootGuest()` starts a fresh Linux system.

## 4. Save a guest and prove it survived

First, boot a guest, write `hello from unkernel` to its `/tmp/note`, and save
the running machine. One tool call performs all three operations:

```bash
docker compose exec -T mcp run-js --example save
```

The output has two identifiers. Your values will differ:

```text
Saved boot 12d05ace-9975-4ed2-9caf-973afd0937b7
Filesystem ID: 9a447562e1b48c9e984bae269cb9710c1db80c4c39ab1a6b43292fd5a6865e28
```

The **boot ID** identifies the Linux boot. The **filesystem ID** selects a
version of the mcp-js filesystem containing the saved machine. Keep the
filesystem ID if you want to return to this particular checkpoint later.

Now replace the container, keeping its volume, and restore the guest:

```bash
docker compose up -d --force-recreate --wait
docker compose exec -T mcp run-js --example restore
```

Expect `Restored boot` with the **same boot ID**, followed by
`hello from unkernel` and the filesystem ID. The client reopens its latest
checkpoint by sending the session name `unkernel-compose`. If you save a
second guest, you can still restore the first. Paste its 64-character
filesystem ID in place of the example value below. This leaves the named
session pointing to the newer checkpoint.

```bash
docker compose exec -T mcp run-js --example restore 9a447562e1b48c9e984bae269cb9710c1db80c4c39ab1a6b43292fd5a6865e28
```

### Where the snapshot goes

Inside the guest, `/tmp/note` is an ordinary Linux file. The JavaScript helper
`saveGuest(vm)` pauses the VM, encodes its state into bytes, and writes them
as `/work/guest.snap` in the **mcp-js session filesystem**:

```js
await fs.mkdir("/work", { recursive: true });
await vm.snapshot({
  commit: (snapshot) => fs.writeFile("/work/guest.snap", encodeSnapshot(snapshot)),
});
```

The server stores that virtual filesystem's chunks and metadata under
`/data/sessions` in the named volume. `restoreGuest()` reads the bytes,
decodes them, and resumes the same kernel. For your own workflow, use
`bootGuest()` or `restoreGuest()`, run commands with `vm.exec`, then
`await saveGuest(vm)` after the commands succeed. A successful save stops
the guest. Keep the filesystem ID from the completed tool call. [Snapshot API and disk compatibility](https://github.com/pithings/unkernel/blob/v0.3.0-261202-b033dc7/README.md#save-and-restore-a-machine)

## 5. Connect your own MCP client

In a client running on this computer, add a **Streamable HTTP** MCP server
with URL `http://127.0.0.1:8787/mcp`. To continue the terminal client's
session, set the initialization header `X-MCP-Session-Id: unkernel-compose`.
Choose the **run_js** tool and try these arguments:

```json
{
  "code": "const { bootGuest } = await import('http://127.0.0.1:8000/unkernel.mjs'); const vm = await bootGuest(); try { console.log((await vm.exec('uname', ['-sm'])).stdout.trim()); } finally { await vm.stop(); }",
  "wait": true
}
```

`wait: true` returns the completed result and its console output. To open a
particular saved filesystem, add `"fs"` with the saved 64-character ID.
The client connects to **8787 on your computer**. The import in the JavaScript
uses **8000 inside the container**, where the bundled SDK is served on loopback.

## 6. Inspect or change the access policies

The image already contains the policies used above. At startup mcp-js loads
the packaged kernel with `--wasm-module=linux=/opt/unkernel/unkernel.wasm`,
making it available as `__wasm_linux`. The helper passes this module to
unkernel's `createKernel`. The `--allow-external-modules` and
`--policies-json=/etc/unkernel/policies.json` flags enable loading the
packaged SDK under the configured rules. To see the exact configuration:

```bash
docker compose exec -T mcp cat /etc/unkernel/policies.json
docker compose exec -T mcp cat /etc/unkernel/modules.rego
docker compose exec -T mcp cat /etc/unkernel/filesystem.rego
```

The **module policy** allows the exact import URL
`http://127.0.0.1:8000/unkernel.mjs`. The **filesystem policy** allows
`mkdir` on `/work` and `readFile` and `writeFile` on `/work/guest.snap`.
These rules control the JavaScript wrapper. Linux commands inside the guest
use the guest's own filesystem.

Try the following checks individually. Each is expected to exit with a
policy denial; the saved checkpoint remains available:

```bash
printf '%s\n' 'await import("http://127.0.0.1:8000/other.mjs")' | docker compose exec -T mcp run-js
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
to files in the mcp-js session. The built-in `restore` example continues to
use `/work/guest.snap`.
[Module policy reference](../how-to/module-imports.md) · [Filesystem policy reference](../how-to/filesystem.md)

## Stop and start again

Run `docker compose down` to stop and remove the container. Later, return to
the same folder, run `docker compose up -d --wait` and repeat the restore
command. Docker reuses the named volume. The `-v` option on `down` also
deletes the volume and its checkpoints.

| Symptom | What to do |
| --- | --- |
| Docker cannot connect to the daemon | Start Docker Desktop or the Docker Engine service, then check that `docker version` prints a Server section. |
| The image tag is unavailable while testing the PR | Load the prebuilt artifact for your CPU as described in step 2. Confirm the loaded tag with `docker image ls wholelottahoopla/mcp-js`. |
| Port 8787 is already in use | Run `export UNKERNEL_PORT=8788` and repeat `docker compose up -d --wait`. Your local endpoint now uses port 8788. |
| The service does not become healthy | Run `docker compose logs mcp` in the folder containing `compose.yaml`. If you supplied your own policies, check their paths and read permissions. |
| Restore reports a missing checkpoint | Run the save example first, keep the `checkpoints` volume, and use the same session or pass its filesystem ID. |
