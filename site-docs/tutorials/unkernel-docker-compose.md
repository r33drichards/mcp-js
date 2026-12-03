# Build a Linux VM tool with mcp-js and Docker Compose

Start in an empty folder. mcp-js runs the JavaScript you send over HTTP.
unkernel lets that JavaScript boot a Linux guest from a WebAssembly (Wasm)
kernel. You'll give an Alpine Linux guest outbound IPv4 TCP and UDP, install
a package over HTTPS, then replace the container and recover the installed
command and a file from a VM snapshot.

Use a Linux or macOS machine with an Intel/AMD 64-bit or ARM64 processor, or
a WSL 2 Linux terminal on Windows. You'll need Docker with Buildx and
Compose v2, `curl` to send requests, and `jq` to read JSON responses.

- **macOS with Homebrew** — Run `brew install --cask docker-desktop` and
  `brew install jq`. Open Docker Desktop and wait for its engine to start.
  macOS includes curl. Run `bash` in Terminal for the commands below.
- **Ubuntu 24.04** — Run `sudo apt-get update`, then
  `sudo apt-get install docker.io docker-buildx docker-compose-v2 curl jq`.
  Start Docker with `sudo systemctl enable --now docker`. If your account
  needs permission to use Docker, run `sudo usermod -aG docker "$USER"`
  and sign out and back in. The docker group grants administrator-level access.
- **Windows with WSL 2** — In PowerShell, install Docker Desktop with
  `winget install -e --id Docker.DockerDesktop`. Open Docker Desktop, enable
  your Linux distribution under **Settings → Resources → WSL Integration**,
  and apply the change. In an Ubuntu WSL terminal, run
  `sudo apt-get update && sudo apt-get install curl jq`.

Keep the same Bash terminal open for all six steps. Docker handles the
JavaScript dependencies inside the build.

## 1. Make the Docker image

Check your tools, then make an empty working folder. `docker version` should
show both **Client** and **Server**. Docker needs internet access to pull
the public images, Alpine guest disk, and JavaScript packages.

```bash
docker version
docker buildx version
docker compose version
curl --version
jq --version
mkdir -p linux-vm-demo
cd linux-vm-demo
```

Create a file named `Dockerfile` in that folder and paste in the full block
below. The runtime base is `docker.io/wholelottahoopla/mcp-js:0.23.3-rc.3`.
This release candidate includes the prebuilt server and supports both preload
flags used in step 3. The Node stage bundles the SDK with a checksum-verified
Alpine disk. It also installs Wisp, the service that will open network
connections for the guest. Compose runs both services from this one image.

```dockerfile
# syntax=docker/dockerfile:1
FROM node:24-bookworm-slim AS sdk
WORKDIR /build
RUN npm install --no-save --no-package-lock --no-fund --no-audit \
      unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2 \
 && npm install --prefix /opt/wisp --no-save --no-package-lock --no-fund --no-audit \
      @mercuryworkshop/wisp-js@0.5.4
ADD --checksum=sha256:2826402c876e22d1ac0fa07d9324eb66273234aaaf8e81b8b8521db517e3c395 https://github.com/pithings/unkernel/releases/download/v0.3.0-261202-b033dc7/alpine.erofs /build/alpine.erofs
COPY <<'JS' /build/init.mjs
import * as unkernel from "unkernel/web";
import image from "./alpine.erofs";
globalThis.unkernel = unkernel;
globalThis.alpineDisk = new unkernel.BaseDisk({
  size: image.length,
  identity: "sha256:2826402c876e22d1ac0fa07d9324eb66273234aaaf8e81b8b8521db517e3c395",
  read: (offset, length) => image.subarray(offset, offset + length)
});
JS
RUN ./node_modules/.bin/esbuild init.mjs --bundle --platform=browser \
      --format=iife --minify --loader:.erofs=binary --outfile=init.js \
      '--define:import.meta.url="file:///opt/unkernel/init.js"'

FROM docker.io/wholelottahoopla/mcp-js:0.23.3-rc.3@sha256:d5c78bed9ccfc4e617fbe281dd8481e73eaa66be8bcf7d2002ae5d0e82f0bed2
WORKDIR /opt/unkernel
COPY --from=sdk /opt/wisp/node_modules /opt/wisp/node_modules
COPY --from=sdk /build/init.js /build/node_modules/unkernel/dist/unkernel.wasm ./
COPY --from=sdk /build/node_modules/unkernel/LICENSE /build/node_modules/unkernel/LICENSE-MIT /build/node_modules/unkernel/THIRD-PARTY.md /usr/share/doc/unkernel/
COPY --from=sdk /usr/local/bin/node /usr/local/bin/node
COPY --from=sdk /usr/local/LICENSE /usr/share/doc/node/LICENSE
ENV PORT="" MCP_V8_ALLOWED_HOSTS=localhost,127.0.0.1
HEALTHCHECK --interval=10s --timeout=4s --start-period=5s --retries=3 \
  CMD node -e "fetch('http://127.0.0.1:8080/api/version').then(r => process.exit(r.ok ? 0 : 1)).catch(() => process.exit(1))"
```

Build the image from this folder. The dot selects the current directory.
`--load` makes the result available to Compose. The pinned Docker Hub
image supplies the server executable, its entrypoint, and the non-root user.

```bash
docker buildx build --load --tag linux-vm:local .
docker image ls linux-vm:local
```

Look for repository `linux-vm` and tag `local`. That is the image your
Compose service will use.

## 2. Make the policies and pre-run script

Create `config/policies.json` to load the filesystem and WebSocket rules.
The paths refer to files inside the container.

```bash
mkdir -p config
cat > config/policies.json <<'JSON'
{
  "filesystem": {
    "policies": [{ "url": "file:///etc/linux-vm/filesystem.rego" }]
  },
  "websocket": {
    "policies": [{ "url": "file:///etc/linux-vm/websocket.rego" }]
  }
}
JSON
```

Create the rules. The JavaScript you send to mcp-js can create `/work` and
read or write one binary checkpoint at `/work/guest.snap`. The guest has its
own Linux filesystem, where it can write files such as `/tmp/note`.

```bash
cat > config/filesystem.rego <<'REGO'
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
REGO
```

Allow mcp-js to open a WebSocket to the Wisp service on the Compose network.
The guest will carry its TCP streams and UDP datagrams over that connection.

```bash
cat > config/websocket.rego <<'REGO'
package mcp.websocket

default allow = false

allow if {
    input.url == "ws://wisp:5001/"
}
REGO
```

Create the JavaScript that runs **before each request**. `__wasm_linux` is
the kernel that mcp-js loads in step 3. `alpineDisk` supplies the guest OS,
and `net` gives its network interface a Wisp backend.

```bash
cat > config/before-call.js <<'JS'
globalThis.vmOptions = {
  kernel: __wasm_linux,
  memoryMiB: 96,
  distro: alpineDisk,
  net: { kind: "net", backend: { kind: "wisp", servers: "ws://wisp:5001/" } }
};
globalThis.checkpointFile = "/work/guest.snap";
JS
chmod a+rx config
chmod a+r config/policies.json config/filesystem.rego config/websocket.rego config/before-call.js
```

## 3. Make the Compose file

Create `compose.yaml` in `linux-vm-demo`. It uses the image you built,
mounts your configuration read-only, and keeps mcp-js filesystem data in a
Docker volume named `checkpoints`. The `wisp` service has no host port.

```bash
cat > compose.yaml <<'YAML'
name: linux-vm-demo
services:
  wisp:
    image: linux-vm:local
    pull_policy: never
    entrypoint: ["/opt/wisp/node_modules/.bin/wisp-js-server"]
    command: ["--host", "0.0.0.0", "--port", "5001", "--options", '{"wisp_version":1}']
    healthcheck:
      test: ["CMD", "node", "-e", "fetch('http://127.0.0.1:5001/').then(r => process.exit(r.ok ? 0 : 1)).catch(() => process.exit(1))"]
      interval: 5s
      timeout: 3s
      retries: 10
  mcp:
    depends_on:
      wisp:
        condition: service_healthy
    image: linux-vm:local
    pull_policy: never
    ports:
      - "127.0.0.1:8787:8080"
    volumes:
      - ./config:/etc/linux-vm:ro
      - checkpoints:/data
    command:
      - --http-port=8080
      - --execution-timeout=120
      - --wasm-module=linux=/opt/unkernel/unkernel.wasm
      - --init-script=@/opt/unkernel/init.js
      - --pre-run-script=@/etc/linux-vm/before-call.js
      - --policies-json=/etc/linux-vm/policies.json
      - --heap-memory-max=192
      - --heap-store=none
      - --fs-store=dir
      - --session-db-path=/data/sessions
volumes:
  checkpoints:
YAML
```

The init script exposes the official SDK as `unkernel`. Next, mcp-js runs
your `before-call.js`, then the JavaScript in your request. Each request
gets a fresh JavaScript heap. The volume holds saved files across requests
and container replacements.

The 120-second execution timeout gives package downloads time to finish.
The WebSocket rule controls which relay JavaScript can use. Wisp resolves
the final destination and opens outbound sockets from its container. Its
defaults allow public destinations on TCP and UDP ports and block private
and loopback addresses. Guest HTTPS uses the guest's own TLS trust store.
Wisp gives guest names synthetic IPv4 addresses and resolves them at
connection time. Live sockets close when the VM stops. Wisp also cannot
signal a TCP write-side half-close to the destination. A protocol that waits
for end-of-input before replying may time out.

## 4. Start the server

```bash
docker compose up -d --wait
api=http://127.0.0.1:8787/api
curl -fsS "$api/version" | jq .
```

You should see the server version. If startup fails, `docker compose logs mcp wisp`
shows the server and relay logs. Run the remaining commands in
this terminal so `$api` stays set.

## 5. Use curl to run JavaScript in a Linux VM

Write JavaScript that boots a guest and runs `uname -sm` inside it.

```bash
cat > uname.js <<'JS'
const vm = await unkernel.createKernel(vmOptions);
try {
  const result = await vm.exec("uname", ["-sm"]);
  if (result.exitCode !== 0) {
    throw new Error(result.stderr || result.stdout || `Guest exited ${result.exitCode}`);
  }
  console.log(result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
JS
```

Send the file as the HTTP request body. The server returns an execution ID
immediately. Use it to wait for this request and read its console output.

```bash
run_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @uname.js "$api/exec" | jq -er .execution_id)

wait_for_run() {
  local state status
  while true; do
    state=$(curl -fsS "$api/executions/$1") || return 1
    status=$(jq -er .status <<< "$state") || return 1
    case "$status" in
      completed) printf '%s\n' "$state"; return 0 ;;
      running) sleep 1 ;;
      *) printf '%s\n' "$state" >&2; return 1 ;;
    esac
  done
}

wait_for_run "$run_id" >/dev/null &&
  curl -fsS "$api/executions/$run_id/output" | jq -r .data
```

Expect `Linux aarch64`. That's the guest architecture on both Intel/AMD and
ARM hosts. To try another command, change the `vm.exec` line in `uname.js`
and send the edited file again.

For a UDP example, replace the `vm.exec` line in `uname.js` with the one
below, then repeat the same request and polling commands. This sends a DNS
query to a public resolver on UDP port 53. Use a reachable public resolver
if your network filters that address or port.

```js
const result = await vm.exec("busybox", ["nslookup", "-type=A", "example.org", "1.1.1.1"]);
```

The next step exercises TCP by downloading a package over HTTPS. The relay
uses the Docker host's outbound connectivity; both protocols need a reachable
destination. Guest IPv6, inbound port forwarding, and Internet ICMP ping
are outside this setup.

## 6. Snapshot the VM, run it again, and read its file

Create a request that installs `tree` from Alpine's configured HTTPS mirror
as guest root, writes `/tmp/note` **inside Linux**, and prints the boot ID.
In the same request, `vm.snapshot` pauses the guest. Its commit callback
writes the encoded snapshot to the **mcp-js filesystem**.

```bash
cat > save.js <<'JS'
const vm = await unkernel.createKernel(vmOptions);
try {
  const install = await vm.exec("apk", ["add", "--no-cache", "tree"], { user: "root" });
  if (install.exitCode !== 0) throw new Error(install.stderr || install.stdout);
  console.log(install.stdout.trim());

  const result = await vm.exec("sh", ["-c",
    "echo 'hello from the saved VM' > /tmp/note && cat /proc/sys/kernel/random/boot_id"
  ]);
  if (result.exitCode !== 0) throw new Error(result.stderr);
  await fs.mkdir("/work", { recursive: true });
  await vm.snapshot({
    commit: snapshot => fs.writeFile(checkpointFile, unkernel.encodeSnapshot(snapshot))
  });
  console.log("Saved boot", result.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
JS

save_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @save.js "$api/exec?session=linux-vm-demo" | jq -er .execution_id)
fs_id=$(wait_for_run "$save_id" | jq -er .fs)
curl -fsS "$api/executions/$save_id/output" | jq -r .data
echo "Saved mcp-js filesystem: $fs_id"
```

You'll see a Linux boot ID and a 64-character mcp-js filesystem ID. Keep
the filesystem ID so the next request can mount the version containing `/work/guest.snap`.
Replace the container to prove the next request can start from disk.

```bash
docker compose up -d --force-recreate --wait
```

Now send a **separate request**. It mounts the saved filesystem using
`?fs=$fs_id`, reads and decodes the checkpoint, and passes it to
`createKernel`. Read the boot ID and the note, then run the installed command.

```bash
cat > restore.js <<'JS'
const bytes = await fs.readFile(checkpointFile);
const vm = await unkernel.createKernel({
  ...vmOptions,
  restore: unkernel.decodeSnapshot(bytes)
});
try {
  const result = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id", "/tmp/note"]);
  if (result.exitCode !== 0) throw new Error(result.stderr);
  console.log(result.stdout.trimEnd());
  const tree = await vm.exec("tree", ["--version"]);
  if (tree.exitCode !== 0) throw new Error(tree.stderr);
  console.log(tree.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
JS

restore_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @restore.js "$api/exec?fs=$fs_id" | jq -er .execution_id)
wait_for_run "$restore_id" >/dev/null &&
  curl -fsS "$api/executions/$restore_id/output" | jq -r .data
```

The first line should match the boot ID printed by `save.js`. The second
line is the file you wrote before replacing the container. The last line
confirms the installed program survived. Its version can change as Alpine
updates the package.

```text
12d05ace-9975-4ed2-9caf-973afd0937b7
hello from the saved VM
tree v2.3.2 …
```

Run `docker compose down` when finished. Docker keeps the `checkpoints`
volume for the next start. Adding `-v` to that command deletes it.
