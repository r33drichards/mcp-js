# Build a Linux VM tool with mcp-js and Docker Compose

Start in an empty folder. You'll build a Docker image, configure what JavaScript
can write, run a Linux command with `curl`, and recover a file from a saved VM
after replacing the container.

Use a Bash terminal on Linux, macOS, or Windows with WSL. You'll need Docker
with Compose, Git, curl and jq. Docker Desktop includes Compose. Start Docker
and make sure `docker version` shows a **Server** section. Keep the same
terminal open for all six steps. [Install Docker](https://docs.docker.com/get-started/get-docker/) · [Install jq](https://jqlang.org/download/)

## 1. Make the Docker image

Create a working directory and fetch the Dockerfile and its build inputs.
The commit below pins the recipe used in this walkthrough.

```bash
mkdir -p linux-vm-demo
cd linux-vm-demo
git init -q image-source
git -C image-source fetch --depth 1 https://github.com/r33drichards/mcp-js.git ff1a4231efc95463f566759a432725dfc6b8eed7
git -C image-source checkout -q --detach FETCH_HEAD

docker build --tag linux-vm:local image-source/examples/unkernel
docker image ls linux-vm:local
```

You now have a local image named `linux-vm:local`. Its Dockerfile builds
the mcp-js server with JavaScript preload support, bundles the upstream
`unkernel/web` SDK, and includes the Wasm kernel and a BusyBox Linux system.
The first build downloads dependencies and compiles Rust. You can edit the
recipe at `image-source/examples/unkernel/Dockerfile` and repeat the build.
[Dockerfile](https://github.com/r33drichards/mcp-js/blob/ff1a4231efc95463f566759a432725dfc6b8eed7/examples/unkernel/Dockerfile)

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
and container replacements. [Pre-run script reference](../how-to/pre-run-scripts.md)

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
the filesystem ID: it selects the version containing `/work/guest.snap`.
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
replaced:

```text
12d05ace-9975-4ed2-9caf-973afd0937b7
hello from the saved VM
```

Run `docker compose down` when finished. Docker keeps the `checkpoints`
volume for the next start. Adding `-v` to that command deletes it.
