# Build a Linux VM tool with mcp-js and Docker Compose

Start in an empty folder. mcp-js runs the JavaScript you send over HTTP.
unkernel lets that JavaScript boot a Linux guest from a WebAssembly (Wasm)
kernel. You'll run a command inside Alpine, recover a saved file after
replacing the container, and send a screenshot of the guest to a model. An
optional extension then adds outbound networking and installs a package from
Alpine’s mirror.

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

Keep the same Bash terminal open as you work through the guide. Docker handles the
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
Alpine disk and a PNG encoder so the guest and screenshot step can run offline.

<!-- tutorial-file: Dockerfile -->
```dockerfile
# syntax=docker/dockerfile:1
FROM node:24-bookworm-slim AS sdk
WORKDIR /build
RUN --mount=type=secret,id=proxy_ca \
    if [ -s /run/secrets/proxy_ca ]; then \
      export NODE_EXTRA_CA_CERTS=/run/secrets/proxy_ca; \
    fi; \
    npm install --no-save --no-package-lock --no-fund --no-audit \
      unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2 pngjs@7.0.0
ADD --checksum=sha256:2826402c876e22d1ac0fa07d9324eb66273234aaaf8e81b8b8521db517e3c395 https://github.com/pithings/unkernel/releases/download/v0.3.0-261202-b033dc7/alpine.erofs /build/alpine.erofs
COPY init.mjs /build/init.mjs
RUN ./node_modules/.bin/esbuild init.mjs --bundle --platform=browser \
      --format=iife --minify --loader:.erofs=binary --outfile=init.js \
      '--define:import.meta.url="file:///opt/unkernel/init.js"'

FROM docker.io/wholelottahoopla/mcp-js:0.23.3-rc.3@sha256:d5c78bed9ccfc4e617fbe281dd8481e73eaa66be8bcf7d2002ae5d0e82f0bed2
WORKDIR /opt/unkernel
COPY --from=sdk /build/init.js /build/node_modules/unkernel/dist/unkernel.wasm ./
COPY --from=sdk /build/node_modules/unkernel/LICENSE /build/node_modules/unkernel/LICENSE-MIT /build/node_modules/unkernel/THIRD-PARTY.md /usr/share/doc/unkernel/
COPY --from=sdk /build/node_modules/pngjs/LICENSE /usr/share/doc/pngjs/LICENSE
COPY --from=sdk /usr/local/bin/node /usr/local/bin/node
COPY --from=sdk /usr/local/LICENSE /usr/share/doc/node/LICENSE
ENV PORT="" MCP_V8_ALLOWED_HOSTS=localhost,127.0.0.1
HEALTHCHECK --interval=10s --timeout=4s --start-period=5s --retries=3 \
  CMD node -e "fetch('http://127.0.0.1:8080/api/version').then(r => process.exit(r.ok ? 0 : 1)).catch(() => process.exit(1))"
```

Save the SDK initialization script next to the Dockerfile as `init.mjs`.

<!-- tutorial-file: init.mjs -->
```javascript
import * as unkernel from "unkernel/web";
import { PNG } from "pngjs/browser.js";
import image from "./alpine.erofs";
globalThis.unkernel = unkernel;
globalThis.alpineDisk = new unkernel.BaseDisk({
  size: image.length,
  identity: "sha256:2826402c876e22d1ac0fa07d9324eb66273234aaaf8e81b8b8521db517e3c395",
  read: (offset, length) => image.subarray(offset, offset + length)
});
globalThis.encodePng = ({ width, height, data }) => {
  const png = new PNG({ width, height });
  png.data.set(data);
  return PNG.sync.write(png);
};
```

Build the image from this folder. The dot selects the current directory.
`--load` makes the result available to Compose. The pinned Docker Hub
image supplies the server executable, its entrypoint, and the non-root user.

If your Docker build uses a proxy that inspects HTTPS, set
`PROXY_CA_FILE` to the absolute path of its trusted PEM CA file. BuildKit
mounts the file during `npm install` so Node can verify the proxy's
certificates.

```sh
export PROXY_CA_FILE=/absolute/path/to/proxy-ca.pem
```

```bash
build_secrets=()
if [[ -n ${PROXY_CA_FILE:-} ]]; then
  build_secrets=(--secret "id=proxy_ca,src=$PROXY_CA_FILE")
fi
docker buildx build --load --tag linux-vm:local "${build_secrets[@]}" .
docker image ls linux-vm:local
```

Look for repository `linux-vm` and tag `local`. That is the image your
Compose service will use.

## 2. Make the policies and pre-run script

Create the configuration directory. The policy paths in the configuration
refer to files inside the container.

```bash
mkdir -p config
```

Save this as `config/policies.json`.

<!-- tutorial-file: config/policies.json -->
```json
{
  "filesystem": {
    "policies": [{ "url": "file:///etc/linux-vm/filesystem.rego" }]
  }
}
```

Save the following policy as `config/filesystem.rego`. The JavaScript you
send to mcp-js can create `/work` and read or write one binary checkpoint at
`/work/guest.snap`. The guest has its own Linux filesystem, where it can write
files such as `/tmp/note`.

<!-- tutorial-file: config/filesystem.rego -->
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

Create the JavaScript that runs **before each request**. `__wasm_linux` is
the kernel that mcp-js loads in step 3. `alpineDisk` supplies the guest OS.
This guest runs offline.

Save this as `config/before-call.js`.

<!-- tutorial-file: config/before-call.js -->
```javascript
globalThis.vmOptions = {
  kernel: __wasm_linux,
  memoryMiB: 96,
  distro: alpineDisk
};
globalThis.checkpointFile = "/work/guest.snap";
```

Make the configuration readable inside the container.

```bash
chmod a+rx config
chmod a+r config/policies.json config/filesystem.rego config/before-call.js
```

## 3. Make the Compose file

Save this as `compose.yaml` in `linux-vm-demo`. It uses the image you built,
mounts your configuration read-only, and keeps mcp-js filesystem data in a
Docker volume named `checkpoints`.

<!-- tutorial-file: compose.yaml -->
```yaml
name: linux-vm-demo
services:
  mcp:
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
      - --heap-memory-max=384
      - --heap-store=none
      - --fs-store=dir
      - --session-db-path=/data/sessions
volumes:
  checkpoints:
```

The init script exposes the official SDK as `unkernel`. Next, mcp-js runs
your `before-call.js`, then the JavaScript in your request. Each request
gets a fresh JavaScript heap. The volume holds saved files across requests
and container replacements. The 384 MiB JavaScript heap limit leaves room to
load a checkpoint and encode its replacement in the same request.

## 4. Start the server

```bash
docker compose up -d --wait
api=http://127.0.0.1:8787/api
curl -fsS "$api/version" | jq .
```

You should see the server version. If startup fails, `docker compose logs mcp`
shows the server logs. Run the remaining commands in
this terminal so `$api` stays set.

## 5. Use curl to run JavaScript in a Linux VM

Write JavaScript that boots a guest and runs `uname -sm` inside it.

Save this as `uname.js`.

<!-- tutorial-file: uname.js -->
```javascript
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

## 6. Snapshot the VM, run it again, and read its file

Create a request that writes `/tmp/note` **inside Linux** and prints the boot
ID. In the same request, `vm.snapshot` pauses the guest. Its commit callback
writes the encoded snapshot to the **mcp-js filesystem**.

Save this as `save.js`.

<!-- tutorial-file: save.js -->
```javascript
const vm = await unkernel.createKernel(vmOptions);
try {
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
```

Send the snapshot request and keep the returned filesystem ID.

```bash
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
`createKernel`. Its only guest command reads the boot ID and the note.

Save this as `restore.js`.

<!-- tutorial-file: restore.js -->
```javascript
const bytes = await fs.readFile(checkpointFile);
const vm = await unkernel.createKernel({
  ...vmOptions,
  restore: unkernel.decodeSnapshot(bytes)
});
try {
  const result = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id", "/tmp/note"]);
  if (result.exitCode !== 0) throw new Error(result.stderr);
  console.log(result.stdout.trimEnd());
} finally {
  vm.stop();
  await vm.exited;
}
```

Send the restore request and read its output.

```bash
restore_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @restore.js "$api/exec?fs=$fs_id" | jq -er .execution_id)
wait_for_run "$restore_id" >/dev/null &&
  curl -fsS "$api/executions/$restore_id/output" | jq -r .data
```

The first line should match the boot ID printed by `save.js`. The second
line is the file you wrote before replacing the container.

```text
12d05ace-9975-4ed2-9caf-973afd0937b7
hello from the saved VM
```

## 7. Boot a graphical guest and send a screenshot to a model

Boot a fresh guest with a 640×480 display. The display makes `/dev/fb0`
available inside Alpine. Launch Glimmer, unkernel's bundled graphical demo,
and wait for it to draw. The SDK reads the framebuffer as RGBA pixels.
Encode those pixels as a PNG and store it with mcp-js's
`artifact(key, mime, bytes)` function.

Save this as `screenshot.js`.

<!-- tutorial-file: screenshot.js -->
```javascript
async function waitForFrame(vm) {
  const deadline = Date.now() + 5000;
  while (Date.now() < deadline) {
    const frame = vm.frame();
    if (frame?.data.some((value, index) => index % 4 !== 3 && value !== 0)) {
      return frame;
    }
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error("Glimmer did not draw a frame");
}

const vm = await unkernel.createKernel({
  ...vmOptions,
  display: { width: 640, height: 480 }
});
try {
  const gui = await vm.spawn("glimmer", ["--no-sound"], { pty: false });
  try {
    const frame = await waitForFrame(vm);
    artifact("guest-screen", "image/png", encodePng(frame));
  } finally {
    await gui.close();
  }
} finally {
  vm.stop();
  await vm.exited;
}
```

Send the screenshot request and download the PNG.

```bash
gui_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @screenshot.js "$api/exec" | jq -er .execution_id)
wait_for_run "$gui_id" | jq -e '.artifacts[] | select(.key == "guest-screen")'
curl -fsS "$api/artifacts/guest-screen" -o guest-screen.png
```

Open `guest-screen.png` to see the Glimmer title screen. To send it to a
model, connect a local MCP client that supports image results to the
Streamable HTTP endpoint `http://127.0.0.1:8787/mcp`. Ask the model to call
`list_artifacts` to find the screenshot, then call `get_artifact` with
`{"key":"guest-screen"}` and describe the guest's screen.

`get_artifact` returns an MCP image content block with MIME type
`image/png`. The client passes that block to the model as an image.
See [Returning images & artifacts](../how-to/artifacts.md).

## 8. Restore the GUI and send keyboard and mouse input

Start Glimmer in a fresh guest, save it, then send input from a second
request. This time use a **detachable PTY** so you can reattach to the same
Glimmer process and read what it reports. Glimmer's test mode draws a test
pattern and prints the input events it receives.

Save this as `save-gui.js`.

<!-- tutorial-file: save-gui.js -->
```javascript
const vm = await unkernel.createKernel({
  ...vmOptions,
  display: { width: 640, height: 480 }
});
try {
  const gui = await vm.spawn("glimmer", ["--test", "300", "--no-sound"], {
    detachable: true
  });
  if (!gui.sessionId) throw new Error("Glimmer did not get a detachable PTY");

  const deadline = Date.now() + 10000;
  while (true) {
    const frame = vm.frame();
    const red = (2 * 640 + 2) * 4; // Red swatch in Glimmer's test pattern.
    if (vm.evdev.keyboardOpen && vm.evdev.mouseOpen &&
        frame?.data[red] === 255 && frame.data[red + 1] === 0 &&
        frame.data[red + 2] === 0) break;
    if (Date.now() >= deadline) throw new Error("Glimmer did not get ready");
    await new Promise(resolve => setTimeout(resolve, 50));
  }

  await fs.mkdir("/work", { recursive: true });
  // Leave Glimmer open so the checkpoint includes its process and PTY.
  await vm.snapshot({
    commit: snapshot => fs.writeFile(checkpointFile, unkernel.encodeSnapshot(snapshot))
  });
  console.log("Saved Glimmer PID", gui.pid);
} finally {
  vm.stop();
  await vm.exited;
}
```

Send the request in a new session and keep the filesystem ID.

```bash
gui_save_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @save-gui.js "$api/exec?session=linux-vm-gui" | jq -er .execution_id)
gui_fs_id=$(wait_for_run "$gui_save_id" | jq -er .fs)
curl -fsS "$api/executions/$gui_save_id/output" | jq -r .data
```

Now restore with the same display settings. Reattach to the saved PTY with
`replay: false` so you see only new output. Send an **A** key tap, move the
mouse five units right and three up, then click the left button. These are
Linux input codes sent to the guest, not to your computer's desktop.

Save this as `gui-input.js`.

<!-- tutorial-file: gui-input.js -->
```javascript
const snapshot = unkernel.decodeSnapshot(await fs.readFile(checkpointFile));
const [savedTty] = snapshot.ttys;
if (!savedTty) throw new Error("No Glimmer PTY in the checkpoint");

const vm = await unkernel.createKernel({
  ...vmOptions,
  display: { width: 640, height: 480 },
  restore: snapshot
});
try {
  const gui = await vm.attach(savedTty, { replay: false });
  if (gui.pid !== savedTty.pid) throw new Error("Glimmer PID changed");
  console.log("Resumed Glimmer PID", gui.pid);

  const input = vm.evdev;
  const deadline = Date.now() + 10000;
  while (!input.keyboardOpen || !input.mouseOpen) {
    if (Date.now() >= deadline) throw new Error("Guest input devices did not open");
    await new Promise(resolve => setTimeout(resolve, 50));
  }

  if (!input.key(30, true) || !input.key(30, false) || // KEY_A
      !input.move(5, -3) ||
      !input.button(272, true) || !input.button(272, false)) { // BTN_LEFT
    throw new Error("Guest rejected an input event");
  }

  // Read the new PTY output while the guest handles the events.
  const reader = gui.output.getReader();
  const decoder = new TextDecoder();
  let output = "";
  let readError;
  void (async () => {
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        output += decoder.decode(value, { stream: true });
      }
    } catch (error) {
      readError = error;
    } finally {
      reader.releaseLock();
    }
  })();

  const events = () => output.split("\n").slice(0, -1)
    .filter(line => /^glimmer: event event\d+ EV_(KEY|REL) /.test(line));
  const inputDeadline = Date.now() + 10000;
  while (events().length < 6) {
    if (readError) throw readError;
    if (Date.now() >= inputDeadline) throw new Error("Glimmer did not report the input");
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  console.log(output.trim());

  artifact("guest-after-input", "image/png", encodePng(vm.frame()));
  await vm.snapshot({
    commit: next => fs.writeFile(checkpointFile, unkernel.encodeSnapshot(next))
  });
} finally {
  vm.stop();
  await vm.exited;
}
```

Send it as a separate request. Save the new filesystem ID and download the
frame, just as you did in step 7. Keep the session name so the request can
write the next checkpoint.

```bash
gui_input_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @gui-input.js "$api/exec?session=linux-vm-gui&fs=$gui_fs_id" | jq -er .execution_id)
gui_fs_id=$(wait_for_run "$gui_input_id" | jq -er .fs)
curl -fsS "$api/executions/$gui_input_id/output" | jq -r .data
curl -fsS "$api/artifacts/guest-after-input" -o guest-after-input.png
```

The PID should match the one printed by `save-gui.js`. Look for
`EV_KEY 30 1` and `EV_KEY 30 0` (A down and up), `EV_REL 0 5` and
`EV_REL 1 -3` (mouse movement), and `EV_KEY 272 1` and `EV_KEY 272 0`
(left button down and up). The PNG shows the guest's framebuffer; the event
log is how you tell that Glimmer received the input.

To send another input turn, edit the input calls and run the last Bash block
again with the newest `$gui_fs_id`. If you change the number of events, update
the expected count too. Send one request at a time per guest. The guest is
paused between requests, so this is turn-by-turn control, not live streaming.

You can stop here with `docker compose down`. The `checkpoints` volume keeps
the saved filesystem. To try the extension, stay in the same directory and
terminal so `$api` and `wait_for_run` are available.

## Optional extension — add outbound networking with Wisp

Wisp lets programs inside the guest open outbound IPv4 TCP and UDP
connections. You'll add a relay beside the existing mcp-js service, allow
one WebSocket from mcp-js to that relay, then use `apk add` over HTTPS.

### Give the guest a network connection

Make a separate configuration directory for the extension. It starts with
the filesystem rule and pre-run script you already used. The new rule
authorizes mcp-js to connect to exactly `ws://wisp:5001/`.

```bash
mkdir -p config-network
cp config/filesystem.rego config/before-call.js config-network/
```

Save the following policy as `config-network/websocket.rego`.

<!-- tutorial-file: config-network/websocket.rego -->
```rego
package mcp.websocket

default allow = false

allow if {
    input.url == "ws://wisp:5001/"
}
```

Register the policy.

```bash
jq '.websocket = {policies: [{url: "file:///etc/linux-vm/websocket.rego"}]}' \
  config/policies.json > config-network/policies.json
```

To configure the guest to use the relay, append these lines to
`config-network/before-call.js` on a new line.

<!-- tutorial-file: config-network/before-call.js append -->
```javascript
vmOptions.net = {
  kind: "net",
  backend: { kind: "wisp", servers: "ws://wisp:5001/" }
};
```

Make the network configuration readable inside the container.

```bash
chmod a+rx config-network
chmod a+r config-network/*.js config-network/*.json config-network/*.rego
```

Create a Compose override for networking. Compose pulls the upstream
`wisp-wt-relay` image for AMD64 or ARM64. The guest uses its Wisp WebSocket
listener at `ws://wisp:5001/`. Only `mcp` publishes a host port.

Save this as `compose.network.yaml`.

<!-- tutorial-file: compose.network.yaml -->
```yaml
services:
  mcp:
    volumes:
      - ./config-network:/etc/linux-vm:ro
    depends_on:
      wisp:
        condition: service_healthy
  wisp:
    image: ghcr.io/octember/wisp-wt-relay:v0.1.1@sha256:8864bf6e54ae5bda629d7d76b09964b53ca516ee8c91d7c09bbac2a036554357
    command: ["--self-signed", "--allow-any-origin", "--ws-bind", "0.0.0.0:5001"]
    healthcheck:
      test: ["CMD", "/bin/bash", "-ec", ": >/dev/tcp/127.0.0.1/5001"]
      interval: 5s
      timeout: 3s
      retries: 10
```

Select the base Compose file and the network override.

```bash
network_compose=(docker compose -f compose.yaml -f compose.network.yaml)
```

The relay accepts WebSockets without a browser Origin header because mcp-js
connects from a container. The WebSocket policy allows only this relay.
The relay resolves guest hostnames, opens outbound TCP and UDP sockets, and
blocks private and loopback destinations by default.

`--self-signed` creates a certificate for the relay’s separate WebTransport
listener, which stays on container loopback. For direct package downloads,
the relay container needs outbound TCP port 443 to `dl-cdn.alpinelinux.org`.
The optional public DNS check also needs outbound UDP port 53.

### Use an HTTP CONNECT proxy if your network requires one

If the relay has direct internet access, continue to
[Install an Alpine package with apk add](#install-an-alpine-package-with-apk-add).
On a proxy-only network, set `WISP_HTTP_PROXY` to the `http://` URL of your
HTTP CONNECT proxy. Use an address reachable from a Docker container.

```sh
export WISP_HTTP_PROXY=http://proxy.example:3128
```

The additional Compose file puts the relay on an internal network and limits
guest connections to `alpine-proxy`. That service tunnels only
`dl-cdn.alpinelinux.org:443` through your HTTP proxy. Alpine verifies TLS and
trusts the CA from `PROXY_CA_FILE` when you supply one.

Save this as `config-network/alpine-proxy.mjs`.

<!-- tutorial-file: config-network/alpine-proxy.mjs proxy -->
```javascript
import { createServer, request } from "node:http";

const mirror = "dl-cdn.alpinelinux.org:443";
const proxyUrl = process.env.WISP_HTTP_PROXY;
if (!URL.canParse(proxyUrl) || new URL(proxyUrl).protocol !== "http:") {
  throw new Error("Set WISP_HTTP_PROXY to an http:// CONNECT proxy URL");
}
const proxy = new URL(proxyUrl);
const headers = { Host: mirror };
if (proxy.username || proxy.password) {
  const credentials = [proxy.username, proxy.password].map(decodeURIComponent).join(":");
  headers["Proxy-Authorization"] = "Basic " + Buffer.from(credentials).toString("base64");
  proxy.username = "";
  proxy.password = "";
}

const server = createServer((_, response) => response.writeHead(405).end());
server.on("connect", (incoming, client, pending) => {
  client.on("error", () => client.destroy());
  if (incoming.url !== mirror) {
    client.end("HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
    return;
  }

  const connect = request(proxy, {
    method: "CONNECT", path: mirror, headers, agent: false, timeout: 15000
  });
  connect.on("timeout", () => connect.destroy(new Error("CONNECT timed out")));
  connect.on("error", error => {
    console.error("Alpine proxy connection failed", error.code || error.message);
    client.end("HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
  });
  connect.on("connect", (response, upstream, initial) => {
    if (response.statusCode !== 200) {
      console.error("Alpine proxy CONNECT returned", response.statusCode);
      upstream.destroy();
      client.end("HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
      return;
    }
    client.on("close", () => upstream.destroy());
    upstream.on("error", () => client.destroy());
    client.write("HTTP/1.1 200 Connection Established\r\n\r\n");
    if (pending.length) upstream.write(pending);
    if (initial.length) client.write(initial);
    client.pipe(upstream).pipe(client);
  });
  connect.end();
});
server.listen(3128, "0.0.0.0");
```

Save this as `compose.proxy.yaml`.

<!-- tutorial-file: compose.proxy.yaml proxy -->
```yaml
services:
  mcp:
    networks: [default, proxy]
  wisp:
    networks: [proxy]
    depends_on:
      alpine-proxy:
        condition: service_healthy
    command:
      - --self-signed
      - --allow-any-origin
      - --ws-bind=0.0.0.0:5001
      - --allow-loopback
      - --allow-host=alpine-proxy
  alpine-proxy:
    image: node:24-bookworm-slim
    command: [node, /opt/alpine-proxy.mjs]
    environment:
      WISP_HTTP_PROXY: "${WISP_HTTP_PROXY:?Set WISP_HTTP_PROXY to your HTTP CONNECT proxy}"
    volumes:
      - ./config-network/alpine-proxy.mjs:/opt/alpine-proxy.mjs:ro
    networks: [default, proxy]
    healthcheck:
      test: ["CMD", "node", "-e", "fetch('http://127.0.0.1:3128').then(r => process.exit(r.status === 405 ? 0 : 1)).catch(() => process.exit(1))"]
      interval: 2s
      timeout: 3s
      retries: 10
networks:
  proxy:
    internal: true
```

Run these commands to enable the proxy override.

```bash
if [[ -n ${WISP_HTTP_PROXY:-} ]]; then
  chmod a+r config-network/alpine-proxy.mjs
  network_compose+=(-f compose.proxy.yaml)

  printf '%s\n' 'globalThis.apkProxy = "http://alpine-proxy:3128";' >> config-network/before-call.js
  if [[ -n ${PROXY_CA_FILE:-} ]]; then
    jq -nr --rawfile ca "$PROXY_CA_FILE" '"globalThis.apkProxyCA = \($ca | @json);"' \
      >> config-network/before-call.js
  fi
fi
```

### Install an Alpine package with apk add

Start the relay and mcp-js using the Compose files you selected. If startup
fails, inspect the logs with `"${network_compose[@]}" logs`.

```bash
"${network_compose[@]}" up -d --wait
```

Boot a fresh guest with networking enabled. Run `apk add --no-cache tree`
as guest root so Alpine downloads the package and its dependencies from its
configured HTTPS mirror. In proxy mode the request passes `https_proxy` to
`apk`. Then take a snapshot in a new session and keep its filesystem ID.

Save this as `install.js`.

<!-- tutorial-file: install.js -->
```javascript
const vm = await unkernel.createKernel(vmOptions);
try {
  const options = { user: "root" };
  if (globalThis.apkProxy) {
    options.env = { https_proxy: globalThis.apkProxy };
  }
  if (globalThis.apkProxyCA) {
    const trust = await vm.exec("sh", ["-c",
      "printf '\\n%s\\n' \"$1\" >> /etc/ssl/certs/ca-certificates.crt",
      "sh", globalThis.apkProxyCA
    ], { user: "root" });
    if (trust.exitCode !== 0) throw new Error(trust.stderr);
  }
  const install = await vm.exec("apk", ["add", "--no-cache", "tree"], options);
  if (install.exitCode !== 0) throw new Error(install.stderr || install.stdout);
  console.log(install.stdout.trim());

  const boot = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id"]);
  if (boot.exitCode !== 0) throw new Error(boot.stderr);
  await fs.mkdir("/work", { recursive: true });
  await vm.snapshot({
    commit: snapshot => fs.writeFile(checkpointFile, unkernel.encodeSnapshot(snapshot))
  });
  console.log("Saved networked boot", boot.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
```

Send the install request and keep its filesystem ID.

```bash
install_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @install.js "$api/exec?session=linux-vm-packages" | jq -er .execution_id)
package_fs=$(wait_for_run "$install_id" | jq -er .fs)
curl -fsS "$api/executions/$install_id/output" | jq -r .data
```

Look for an `Installing tree` line and a boot ID. To check the install
survives a restart, replace the containers and restore the networked snapshot
with the same disk and network settings. Run the installed executable again.

```bash
"${network_compose[@]}" up -d --force-recreate --wait
```

Save this as `restore-package.js`.

<!-- tutorial-file: restore-package.js -->
```javascript
const bytes = await fs.readFile(checkpointFile);
const vm = await unkernel.createKernel({
  ...vmOptions,
  restore: unkernel.decodeSnapshot(bytes)
});
try {
  const boot = await vm.exec("cat", ["/proc/sys/kernel/random/boot_id"]);
  if (boot.exitCode !== 0) throw new Error(boot.stderr);
  console.log(boot.stdout.trim());
  const tree = await vm.exec("tree", ["--version"]);
  if (tree.exitCode !== 0) throw new Error(tree.stderr);
  console.log(tree.stdout.trim());
} finally {
  vm.stop();
  await vm.exited;
}
```

Send the restore request and read its output.

```bash
package_run=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @restore-package.js "$api/exec?fs=$package_fs" | jq -er .execution_id)
wait_for_run "$package_run" >/dev/null &&
  curl -fsS "$api/executions/$package_run/output" | jq -r .data
```

The output should show the same networked boot ID followed by `tree v2.3.2`
or the version currently in Alpine's repository.

With a direct connection from the relay, you can try UDP too. Replace the
`vm.exec` line in `uname.js` with the following line and repeat step 5's
request and polling commands. This sends a DNS query to a public resolver on
UDP port 53.

```js
const result = await vm.exec("busybox", ["nslookup", "-type=A", "example.org", "1.1.1.1"]);
```

Wisp supplies synthetic IPv4 addresses for guest hostnames and resolves them
at connection time. Live sockets close when the VM stops. Wisp cannot signal
a TCP write-side half-close, so protocols that wait for end-of-input before
replying may time out. Internet ICMP ping and inbound connections are outside
this setup.

When finished, run `"${network_compose[@]}" down`.
This keeps the checkpoint volume. To return to the offline setup, run
`docker compose up -d --wait` with the base file alone. Adding `-v` to the
`down` command deletes the saved checkpoints.
