# Build a Linux VM tool with mcp-js and Docker Compose

Start in an empty folder. mcp-js runs the JavaScript you send over HTTP.
unkernel lets that JavaScript boot a Linux guest from a WebAssembly (Wasm)
kernel. You'll run a command in that guest, save it, replace the Docker
container, and read a file from the restored guest.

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

Keep the same Bash terminal open for all six steps. Docker installs
unkernel, Node.js, and the Rust build tools inside the image build.

## 1. Make the Docker image

Check your tools, then make an empty working folder. `docker version` should
show both **Client** and **Server**. Building the image requires internet
access and enough disk space to compile the Rust server.

```bash
docker version
docker buildx version
docker compose version
curl --version
jq --version
mkdir -p linux-vm-demo
cd linux-vm-demo
```

Create a file named `Dockerfile` in that folder and paste the entire block
below into it. Docker downloads the pinned mcp-js source, compiles the
version that supports preload scripts, and bundles unkernel's JavaScript
SDK and Wasm kernel. Everything used by a `COPY` instruction comes from
an earlier build stage.

```dockerfile
# syntax=docker/dockerfile:1
FROM scratch AS v8-amd64
ADD --checksum=sha256:b6683e9afcb77fbd8cb2c3acf45d34d52029ab216b332522c95179c12f0fed3c https://github.com/denoland/rusty_v8/releases/download/v152.2.0/librusty_v8_release_x86_64-unknown-linux-gnu.a.gz /v8.a.gz
FROM scratch AS v8-arm64
ADD --checksum=sha256:c40196bbf182532e583f65b7daf0196fdbb3354e6fac59b31d0539c20f931f3d https://github.com/denoland/rusty_v8/releases/download/v152.2.0/librusty_v8_release_aarch64-unknown-linux-gnu.a.gz /v8.a.gz
FROM v8-${TARGETARCH} AS v8-archive

FROM rust:1.100.1-trixie AS server-build
RUN apt-get update && apt-get install -y --no-install-recommends clang libclang-dev lld cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
ADD https://github.com/r33drichards/mcp-js.git#200ca608a6e3f096b746e119dcb4b2cbc380dd72 /src
COPY --from=v8-archive /v8.a.gz /tmp/v8.a.gz
RUN gzip -d /tmp/v8.a.gz
# Keep all three CLI downloads provided by the base server.
ADD --checksum=sha256:715ebb7dce1d2e61429ea57d93291bfe75cc4e474c14532da511484eafb67837 https://github.com/r33drichards/mcp-js/releases/download/v0.23.2/mcp-v8-cli-linux-x86_64 /cli/linux-x86_64
ADD --checksum=sha256:bb80157c659630093c95cd9925747a809e8c2d85f2051db6ebe96f2c954ff166 https://github.com/r33drichards/mcp-js/releases/download/v0.23.2/mcp-v8-cli-linux-arm64 /cli/linux-arm64
ADD --checksum=sha256:364c08d264445585d7f392047fe863fdd2e74320dc2010423dfc2d91558da414 https://github.com/r33drichards/mcp-js/releases/download/v0.23.2/mcp-v8-cli-macos-arm64 /cli/macos-arm64
ENV RUSTY_V8_ARCHIVE=/tmp/v8.a \
    MCP_V8_CLI_LINUX_X86_64=/cli/linux-x86_64 \
    MCP_V8_CLI_LINUX_AARCH64=/cli/linux-arm64 \
    MCP_V8_CLI_MACOS_AARCH64=/cli/macos-arm64 \
    RUSTFLAGS="-C link-arg=-fuse-ld=lld" \
    RELEASE_VERSION=0.1.0+git.200ca608
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release --jobs=2 -p server \
    && install -s target/release/server /usr/local/bin/mcp-v8
FROM node:24-bookworm-slim AS sdk
WORKDIR /build
RUN npm install --no-save --no-package-lock --no-fund --no-audit \
      unkernel@0.3.0-261202-b033dc7 esbuild@0.28.2
RUN printf '%s\n' 'import * as unkernel from "unkernel/web";' \
      'globalThis.unkernel = unkernel;' > init.mjs \
    && ./node_modules/.bin/esbuild init.mjs --bundle --platform=browser \
         --format=iife --minify --outfile=init.js \
         '--define:import.meta.url="file:///opt/unkernel/init.js"'

FROM wholelottahoopla/mcp-js:0.23.2
WORKDIR /opt/unkernel
COPY --from=server-build /usr/local/bin/mcp-v8 /usr/local/bin/mcp-v8
COPY --from=sdk /build/init.js /build/node_modules/unkernel/dist/unkernel.wasm ./
COPY --from=sdk /build/node_modules/unkernel/LICENSE /build/node_modules/unkernel/LICENSE-MIT /build/node_modules/unkernel/THIRD-PARTY.md /usr/share/doc/unkernel/
COPY --from=sdk /usr/local/bin/node /usr/local/bin/node
COPY --from=sdk /usr/local/LICENSE /usr/share/doc/node/LICENSE
USER mcpuser
ENV PORT="" MCP_V8_ALLOWED_HOSTS=localhost,127.0.0.1
HEALTHCHECK --interval=10s --timeout=4s --start-period=5s --retries=3 \
  CMD node -e "fetch('http://127.0.0.1:8080/api/version').then(r => process.exit(r.ok ? 0 : 1)).catch(() => process.exit(1))"
ENTRYPOINT ["mcp-v8"]
```

Build the image from this folder. The dot selects the current directory.
`--load` makes the result available to Compose. The first build compiles the
server and can take a while.

```bash
docker buildx build --load --tag linux-vm:local .
docker image ls linux-vm:local
```

Look for repository `linux-vm` and tag `local`. That is the image your
Compose service will use.

## 2. Make the policies and pre-run script

Create `config/policies.json` to tell mcp-js which filesystem rules to load.
Paths inside this file are container paths.

```bash
mkdir -p config
cat > config/policies.json <<'JSON'
{
  "filesystem": {
    "policies": [{ "url": "file:///etc/linux-vm/filesystem.rego" }]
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

Create the JavaScript that runs **before each request**. It gives your code
the options for a 64 MiB guest and the checkpoint path. `__wasm_linux` is
the compiled WebAssembly kernel that mcp-js will load in step 3.

```bash
cat > config/before-call.js <<'JS'
globalThis.vmOptions = { kernel: __wasm_linux, memoryMiB: 64 };
globalThis.checkpointFile = "/work/guest.snap";
JS
chmod a+rx config
chmod a+r config/policies.json config/filesystem.rego config/before-call.js
```

## 3. Make the Compose file

Create `compose.yaml` in `linux-vm-demo`. It uses the image you built,
mounts your configuration read-only, and keeps mcp-js filesystem data in a
Docker volume named `checkpoints`.

```bash
cat > compose.yaml <<'YAML'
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

## 4. Start the server

```bash
docker compose up -d --wait
api=http://127.0.0.1:8787/api
curl -fsS "$api/version" | jq .
```

You should see the server version. If startup fails, `docker compose logs mcp`
shows the configuration or startup error. Run the remaining commands in
this terminal so `$api` stays set.

## 5. Use curl to run JavaScript in a Linux VM

Write JavaScript that boots a guest and runs `uname -sm` inside it.

```bash
cat > uname.js <<'JS'
const vm = await unkernel.createKernel(vmOptions);
try {
  const result = await vm.exec("uname", ["-sm"]);
  if (result.exitCode !== 0) throw new Error(result.stderr);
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

## 6. Snapshot the VM, run it again, and read its file

Create a request that writes `/tmp/note` **inside Linux** and prints its boot
ID. In the same request, `vm.snapshot` pauses that guest. Its commit callback
encodes the snapshot and writes the bytes to the **mcp-js filesystem**.

```bash
cat > save.js <<'JS'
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
`createKernel`. Its only Linux command reads the boot ID and the note.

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
line is the content of the guest file you wrote before the container was
replaced.

```text
12d05ace-9975-4ed2-9caf-973afd0937b7
hello from the saved VM
```

Run `docker compose down` when finished. Docker keeps the `checkpoints`
volume for the next start. Adding `-v` to that command deletes it.
