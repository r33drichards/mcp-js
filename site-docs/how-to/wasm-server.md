# Run the WebAssembly server locally or on Wasmer Edge

Choose **mcp-js-wasi** for local computation on a WASI Preview 1 host.
Choose **mcp-js-wasix** on Wasmer for [outbound HTTP and remote
imports](wasix-network.md), [downstream MCP tools](wasix-mcp.md),
[heap snapshots](#save-and-restore-globals) or [background jobs](#run-background-jobs).
Both packages support stdio and WCGI. WCGI lets the host handle incoming
HTTP even when the module has no socket access.

## Download a package

Open [GitHub Releases](https://github.com/r33drichards/mcp-js/releases)
and choose a tag whose **Assets** include the ZIP and its matching
`.zip.sha256` file. Both are public downloads. If a release predates
the Wasm packages or you need an unreleased revision, [build from
source](#build-from-source) using a checkout that includes `wasm/build.sh`.

To download a specific version into an empty directory, replace
`vVERSION` with the full tag, including the leading `v` and any
prerelease suffix such as `-rc.1`. Set `archive=mcp-js-wasix.zip`
for the network-enabled build.

```sh
tag=vVERSION
archive=mcp-js-wasi.zip
base="https://github.com/r33drichards/mcp-js/releases/download/$tag"
curl -fsSLO "$base/$archive" &&
  curl -fsSLO "$base/$archive.sha256"
```

Verify the download with `sha256sum -c "$archive.sha256"` on Linux
or `shasum -a 256 -c "$archive.sha256"` on macOS. Continue only when
the check reports `OK`.

```sh
unzip "$archive" && cd wasm
```

With the [Wasmer CLI](https://docs.wasmer.io/install) on your path,
[check the package](#check-the-package) before use.

## Build from source

Use a checkout of the repository, Rust via rustup, a host C compiler and
[WASI SDK 35](https://github.com/WebAssembly/wasi-sdk/releases/tag/wasi-sdk-35).
CI uses Rust 1.100.1. From the repository root, substitute the directory
where you extracted the SDK.

```sh
cd wasm
rustup target add wasm32-wasip1
export WASI_SDK=/absolute/path/to/wasi-sdk
export CC_wasm32_wasip1="$WASI_SDK/bin/clang"
export AR_wasm32_wasip1="$WASI_SDK/bin/llvm-ar"
./build.sh
```

Enter `target/packages/wasi/wasm/` or `target/packages/wasix/wasm/`.
Each directory contains its own binary, `wasmer.toml` and example policies.
Run the remaining commands from the package directory.

## Check the package

Validate the manifest and run a single TypeScript request over stdio.

```sh
wasmer package build --check .
wasmer run -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const n: number = 21; console.log(n * 2)"}}}
RPC
```

Decode `result.content[0].text` as JSON. Expect `output` to be `"42"`
and `execution_id` to be a UUID. An `error` field means the script
failed, even if the MCP request succeeded. The command exits at `RPC`,
so its in-memory history ends here.

## Connect a local MCP client

Give a trusted client the absolute path to the **directory containing
`wasmer.toml`**. Keep `-e stdio` because the package defaults to HTTP.

```json
{
  "mcpServers": {
    "js": {
      "command": "wasmer",
      "args": ["run", "-e", "stdio", "/absolute/path/to/wasm"]
    }
  }
}
```

Stdio trusts the launching client. Anyone who can write to that process
can use its configured capabilities. To run a binary directly on a WASI
host, use the [binary for your target](../reference/wasm-server.md#packages-and-commands).

## Prepare each run

Set `MCP_JS_INIT_SCRIPT` to define shared helpers and
`MCP_JS_PRE_RUN_SCRIPT` to prepare values for the submitted program.
For example, run this command from the package directory.

```sh
wasmer run \
  --env 'MCP_JS_INIT_SCRIPT=globalThis.twice = (x: number) => 2 * x' \
  --env 'MCP_JS_PRE_RUN_SCRIPT=globalThis.answer = twice(21)' -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log(answer)"}}}
RPC
```

Expect `"output":"42"`. Both settings accept inline JavaScript or
TypeScript. Use `globalThis` for values the next module needs. Each
`run_js` or `POST /api/exec` repeats both setup steps by default.
Restoring a snapshot skips initialization and still runs the pre-run script.
Keep secrets out of scripts and globals. A failing setup step stops the
run. Check [the execution result](../reference/wasm-server.md#execution-arguments)
for errors before retrying code that can change external state.

## Read console output by execution ID

Start `wasmer run -e stdio .` and leave it open. Paste this single
JSON-RPC message and press **Enter**.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log('tea'); console.log('coffee')"}}}
```

Copy the `execution_id` from the JSON in `result.content[0].text`.
Replace `UUID` in both lines below with that value. Send them to
the same process, one line at a time. The numeric `id` identifies
each JSON-RPC request.

```text
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_execution","arguments":{"execution_id":"UUID"}}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_execution_output","arguments":{"execution_id":"UUID","line_limit":1}}}
```

Expect `"status":"completed"` in the first reply. The second
includes `"data":"tea"`, `"has_more":true` and `"next_line_offset":2`.
To read `coffee`, repeat the last request with `id` set
to `4` and `"line_offset":2` alongside `"line_limit":1`.

To find an ID later, send this message before closing the process.

```json
{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_executions","arguments":{}}}
```

Look in `executions` for the run's status, timestamps and `execution_id`.
The newest run appears first. Press **Ctrl+D** to close the server.

Stdio keeps the latest 64 runs in memory by default. For sensitive
output, set `--env MCP_JS_EXECUTIONS=off` before `-e stdio` to disable
history. Use `--env MCP_JS_ARTIFACTS=off` to turn off artifact storage
independently. Scripts still return their inline results.

## Read a file and return an artifact

For a read-only example, create a dedicated temporary directory and mount
it at `/data`. The packaged `example.rego` allows small scripts,
`readFile` under `/data/public/` and text artifacts.

```sh
data=$(mktemp -d)
mkdir "$data/public"
printf 'hello' > "$data/public/greeting.txt"
wasmer run --env MCP_JS_FS=read \
  --env "MCP_JS_POLICY=$(cat example.rego)" --volume "$data:/data" -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const greeting = await fs.readFile('/data/public/greeting.txt', 'utf8'); artifact('greeting', 'text/plain', greeting)"}}}
RPC
```

Look for `greeting` in the first block's artifact metadata and `hello`
in the next block. This command exits after sending the reply. To
[retain the artifact](#keep-artifacts-across-requests), use a separate
artifact volume.

For temporary files without a mount, use `MCP_JS_FS=memory` and grant
the required operations in your policy. To persist files on Edge, mount
a [volume](https://docs.wasmer.io/edge/learn/volumes) at `/data` and
set `MCP_JS_FS` to `read` or `readwrite`. Mounted files are shared across
callers. Grant access only to a dedicated directory, exclude secrets
and links to other files, and set a storage quota.

## Deploy to Wasmer Edge

1. Set memory and wall-clock limits for the whole instance on the host.
   Review [execution limits](../reference/wasm-server.md#limits) and
   decide which callers should have permission to run code.
2. From the package directory, run `wasmer login` and `wasmer deploy`.
   Choose the namespace, a new app name and the local package. The CLI
   writes `app.yaml` for future deployments. The default `serve` command
   uses [WCGI](https://docs.wasmer.io/edge/guides/wcgi-on-edge).
3. Generate a token with `openssl rand -hex 32`. Save the value securely
   and set it as the [app secret](https://docs.wasmer.io/edge/learn/secrets)
   `MCP_JS_TOKEN`. Keep it out of the package and source control.
   Redeploy the app. Without valid authentication settings, execution
   returns HTTP 503 even if the public health check succeeds.
4. For per-user policy decisions, configure [local JWT verification](../reference/wasm-server.md#environment-variables)
   in place of a shared token. Set all three JWT variables together.
   Setting any one disables shared-token authentication.
5. To use WASIX networking, confirm the host permits outbound connections
   to the selected destinations. Configure the required [origins](wasix-network.md)
   or [MCP servers and policy](wasix-mcp.md) and redeploy.

## Keep execution history across requests

On Edge, WCGI starts a new instance per request. To look up runs over
HTTP, merge these settings into `app.yaml` and redeploy.

```yaml
env:
  MCP_JS_EXECUTIONS: volume
volumes:
  - name: executions
    mount: /executions
```

Give the host a dedicated writable [volume](https://docs.wasmer.io/edge/learn/volumes).
Console output and diagnostics can contain private data. Keep this
mount separate from the guest's `/data` directory. Guest filesystem
permissions are unnecessary for history. Save any records you need to
keep, since the 64 slots are shared across callers.

If the server reports that a script finished but saving history failed,
check any writes and downstream calls before retrying. An abrupt shutdown
can leave a `.pending` file on the volume. If these files accumulate,
stop all writers before removing stale `.pending` files from `/executions`.
Leave the `.record` files in place.

For a local stdio client that needs history across restarts, reuse
the same directory on each launch.

```sh
history_dir=$(mktemp -d)
wasmer run --env MCP_JS_EXECUTIONS=volume \
  --volume "$history_dir:/executions" -e stdio .
```

When using a custom policy, grant history access separately from `run_js`.
To restrict history to one verified JWT subject, replace any broader
history grants with this rule.

```rego
allow if {
    input.capability in {"list_executions", "get_execution", "get_execution_output"}
    input.claims.sub == "inventory-reader"
}
```

The server also checks [who owns the record](../reference/wasm-server.md#execution-history).
The example requires JWT authentication. The packaged `example.rego`
and `managed.rego` allow all three history operations without requiring JWTs.
`list_executions` includes only entries the caller can read with `get_execution`.

## Save and restore globals

Start `wasmer run --net -e stdio .` in the WASIX package directory.
Keep the process open and submit this message.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"globalThis.counter = 41","snapshot":true}}}
```

Copy `heap` from the JSON in `result.content[0].text`. Replace `DIGEST`
below with that value and send the message to the same process.

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log(++globalThis.counter)","heap":"DIGEST"}}}
```

Expect `"output":"42"` and a new `heap`. Use the new digest to continue
from 42 or the original digest to start another branch from 41.
With a custom policy, grant `save_heap` for the initial save and both
`restore_heap` and `save_heap` to continue. Keep globals [serializable](../reference/wasm-server.md#heap-snapshots).
For HTTP or across restarts, [enable volume history](#keep-execution-history-across-requests)
and use the same caller identity.

## Run background jobs

Use the WASIX package on a host where the gateway and worker share
a private writable directory with atomic file operations. Check these
guarantees before deploying on Edge. Queued jobs store code and verified
claims in this directory. Keep it separate from guest files.

From the package's `wasm/` directory, start a stdio gateway.

```sh
mkdir -m 700 executions
wasmer run --net --volume "$PWD/executions:/executions" \
  --env MCP_JS_EXECUTIONS=volume --env MCP_JS_JOBS=volume \
  target/wasm32-wasip1/release/mcp-js-wasix.wasm
```

Send a request with `wait` set to `false`. Copy the `execution_id`
from the `queued` reply.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"wait":false,"code":"console.log('started'); await new Promise(resolve => setTimeout(resolve, 5000)); console.log('done')"}}}
```

In another terminal in the same directory, start a worker. Use
`--worker-once` in place of `--worker` to process at most one queued
job and exit.

```sh
wasmer run --net --volume "$PWD/executions:/executions" \
  --env MCP_JS_EXECUTIONS=volume --env MCP_JS_JOBS=volume \
  target/wasm32-wasip1/release/mcp-js-wasix.wasm -- --worker
```

Back in the first terminal, [poll status and read output](#read-console-output-by-execution-id)
using the ID. You can read `started` before `done` appears. To stop a
queued or running job, replace `UUID` with its ID and send this request.

```json
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"cancel_execution","arguments":{"execution_id":"UUID"}}}
```

After `{"ok":true}`, check `get_execution` for the final status.
Cancellation is cooperative. Grant `cancel_execution` in a custom policy.

For HTTP, configure the same two volume settings and mount on the
gateway. Match the [worker settings](../reference/wasm-server.md#background-jobs)
and data mounts on both processes. To retrieve worker artifacts from the gateway,
use a [shared artifact volume](#keep-artifacts-across-requests).
Send `{"wait":false,"code":"console.log(42)"}` to `POST /api/exec`
for a `202` reply. To cancel an active job, send `{}` to
`POST /api/executions/{id}/cancel` with the same credentials.

### Recover after a worker crash

Stop **all gateways and workers** sharing the volume. Recovery treats
every running job as abandoned. Run the following command once before
restarting the workers.

```sh
wasmer run --net --volume "$PWD/executions:/executions" \
  --env MCP_JS_EXECUTIONS=volume --env MCP_JS_JOBS=volume \
  target/wasm32-wasip1/release/mcp-js-wasix.wasm -- --recover-jobs
```

Check the reported counts. Recovery marks abandoned jobs as failed,
finishes pending cancellations and preserves queued jobs and partial logs.
It clears recognizable interrupted updates on active records. Inspect
remaining stale `.pending` files while all writers are stopped. Check
external side effects before resubmitting any failed job.

## Keep artifacts across requests

For a local persistence check, run two separate stdio processes with
the same private artifact directory. This example uses the packaged
policy to write a text file, list it and read it after a restart.

```sh
artifact_dir=$(mktemp -d)
wasmer run --env MCP_JS_ARTIFACTS=volume --volume "$artifact_dir:/artifacts" \
  --env "MCP_JS_POLICY=$(cat example.rego)" -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"artifact('stock', 'text/csv', 'tea,12')"}}}
RPC
wasmer run --env MCP_JS_ARTIFACTS=volume --volume "$artifact_dir:/artifacts" \
  --env "MCP_JS_POLICY=$(cat example.rego)" -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_artifacts","arguments":{}}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_artifact","arguments":{"key":"stock"}}}
RPC
```

Look for `stock` in the list. The final response contains metadata in
`result.content[0].text` and `tea,12` in `result.content[1].text`.
A later script can also use `artifact.list()` and `artifact.get("stock")`.
Check for `null` before reading the returned `Uint8Array`.

```js
const file = artifact.get("stock")
if (file) console.log(new TextDecoder().decode(file.bytes))
```

To enable storage on Edge, merge these settings into `app.yaml` and
redeploy. Keep the volume separate from `/data` and `/executions`.

```yaml
env:
  MCP_JS_ARTIFACTS: volume
volumes:
  - name: artifacts
    mount: /artifacts
```

Use the same credentials to retrieve each artifact. All callers sharing
a bearer token share a set of keys. For separate users, configure JWTs
with unique subjects. Each caller can replace its own keys. The store
holds 128 keys across all callers and never evicts them automatically.
If an abrupt shutdown leaves stale `.pending` files, stop all writers
before removing those files. See [artifact access and policy](../reference/wasm-server.md#stored-artifacts).

## Verify HTTP access

Set `APP_URL` to the application's HTTPS origin without a trailing slash.
Set `MCP_JS_TOKEN` locally to the shared token or a valid signed JWT.
Use a non-browser client. All authenticated routes reject requests with
an `Origin` header.

```sh
curl -fsS "$APP_URL/health"
curl -fsS "$APP_URL/mcp" \
  -H "Authorization: Bearer $MCP_JS_TOKEN" \
  -H 'Accept: application/json, text/event-stream' \
  -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log(6 * 7)"}}}'
curl -fsS "$APP_URL/api/exec" \
  -H "Authorization: Bearer $MCP_JS_TOKEN" \
  -H 'Content-Type: application/json' \
  --data '{"code":"console.log(6 * 7)"}'
```

Check for `"status":"ok"` on the public route. The MCP reply wraps
a JSON object with `"output":"42"` in its first text block. REST returns
that object directly. Point your Streamable HTTP client at `$APP_URL/mcp` and
configure the same bearer header. See [error codes](../reference/wasm-server.md#errors)
if either request fails.

With [volume history](#keep-execution-history-across-requests) enabled,
copy the `execution_id` from either response and replace `UUID` below.
Use the same credentials as the original request.

```sh
curl -fsS "$APP_URL/api/executions" -H "Authorization: Bearer $MCP_JS_TOKEN"
execution_id=UUID
curl -fsS "$APP_URL/api/executions/$execution_id" \
  -H "Authorization: Bearer $MCP_JS_TOKEN"
curl -fsS "$APP_URL/api/executions/$execution_id/output?line_limit=1" \
  -H "Authorization: Bearer $MCP_JS_TOKEN"
```

Expect an execution list, `"status":"completed"` and `"data":"42"`.
For longer logs, follow the [pagination offsets](../reference/wasm-server.md#execution-history).

With [artifact storage](#keep-artifacts-across-requests) enabled, save
a CSV from one script, list the keys and download the raw bytes.

```sh
curl -fsS "$APP_URL/api/exec" \
  -H "Authorization: Bearer $MCP_JS_TOKEN" \
  -H 'Content-Type: application/json' \
  --data '{"code":"artifact(\"stock\", \"text/csv\", \"tea,12\")"}'
curl -fsS "$APP_URL/api/artifacts" -H "Authorization: Bearer $MCP_JS_TOKEN"
curl -fsS "$APP_URL/api/artifacts/stock" -H "Authorization: Bearer $MCP_JS_TOKEN" -o stock.csv
cat stock.csv
```

Expect `tea,12`. This example replaces an existing `stock` artifact
for your identity and writes `stock.csv` in the current directory.

### Test WCGI on loopback

Wasmer 7.6 runs WCGI on Edge. To exercise the HTTP routes locally with
Wasmer 7.1.0, use a disposable token and separate temporary directories.

```sh
export MCP_JS_TOKEN="$(openssl rand -hex 32)"
export APP_URL=http://127.0.0.1:18998
history_dir=$(mktemp -d)
artifact_dir=$(mktemp -d)
wasmer run --addr 127.0.0.1:18998 --env "MCP_JS_TOKEN=$MCP_JS_TOKEN" \
  --env MCP_JS_EXECUTIONS=volume --volume "$history_dir:/executions" \
  --env MCP_JS_ARTIFACTS=volume --volume "$artifact_dir:/artifacts" . &
runner=$!
```

Once the runner is listening, run the [HTTP checks](#verify-http-access)
in the same shell. Add `-H 'Connection: close'` to each local curl
command if the older runner stalls between requests. Stop the runner
with `kill "$runner"`, remove the temporary directories when you
no longer need the records and clear the disposable values with
`unset MCP_JS_TOKEN APP_URL`.
