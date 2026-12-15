# Filesystem snapshots

Recipes for enabling the content-addressed filesystem, mounting a snapshot in `run_js`, and driving every label operation across the three surfaces: the MCP `fs_*` tools, the `/api/fs/...` HTTP endpoints, and the `mcp-v8-cli fs ...` verbs. For the model behind these operations — the content/pointer planes, the overlay mount, and the merge design — see [Concepts: Filesystem snapshots](../concepts/fs-snapshots.md).

The HTTP and CLI examples assume a server reachable at `http://localhost:3000`; the CLI honours `--url` (or `MCP_V8_URL`), defaulting to that address.

## Enable the feature

Rust embedders must supply an authorizer when constructing `FsConfig`. Both
`FsConfig::new(policy)` and `FsConfig::new_with_hooks(hooks)` return a
`Result`. Propagate the error at startup before calling `Engine::with_fs_config`.

Filesystem snapshots are off by default. Snapshot storage requires a nonempty filesystem policy, even when passthrough is disabled. For example, `/etc/mcp-v8/filesystem.rego` can authorize the virtual paths used below:

```rego
package mcp.filesystem
default allow = false
allow if { startswith(input.path, "/data/") }
allow if { startswith(input.path, "/work/") }
```

Install the [local service policy](policies.md#start-a-local-server) and add the following rule to its `mcp.service` package for the local snapshot store. Restrict the set to the operations this installation needs.

```rego
allow if {
    input.caller == "service"
    input.operation in {
        "snapshot.create", "snapshot.resolve", "snapshot.push", "snapshot.reset",
        "snapshot.log", "snapshot.list", "snapshot.pull", "snapshot.warm",
        "snapshot.commit", "snapshot.merge", "snapshot.collect",
    }
}
```

Reference the policies from `/etc/mcp-v8/policies.json`. The `fs_snapshot` entry below permits a pull. Extend it with the required label operations and limits before using the management examples. Session history also requires the [runtime grants](sessions-and-heaps.md).

```json
{
  "service": {"policies":[{"url":"file:///etc/mcp/service.rego"}]},
  "fs_snapshot": {"policies":[{"url":"inline:rego:package mcp.fs_snapshot\nallow if { input.op == \"pull\" }"}]},
  "filesystem": {
    "policies": [{"url": "file:///etc/mcp-v8/filesystem.rego"}]
  }
}
```

Then turn snapshots on with `--fs-store dir`:

```bash
mcp-v8 --bind-host=127.0.0.1 --http-port=3000 --fs-store dir \
       --policies-json=/etc/mcp-v8/policies.json
```

The server rejects a missing policy, an explicitly empty policy, or an executor-only filesystem stack. With a valid policy, snapshot mode injects the `fs` global against an isolated overlay. An execution without a nonempty `fs` handle or a saved session snapshot receives a fresh empty overlay, so an omitted handle cannot select the host filesystem and overlay misses return `ENOENT`.

To expose policy-authorized host files as a read-only lower layer, add `--fs-passthrough`. Passthrough uses the same required policy and remains disabled by default; see [Filesystem access](filesystem.md).

Two stores are created. Both default under `--session-db-path` and can be overridden:

| Store | Flag | Default |
|---|---|---|
| Blob store (chunks + manifests) | `--fs-dir DIR` | `<session-db-path>/fs-blobs` |
| Label / reflog database (sled by default) | `--fs-labels-db PATH` | `<session-db-path>/fs-labels` |

```bash
mcp-v8 --bind-host=127.0.0.1 --http-port=3000 --fs-store dir \
       --fs-dir=/var/lib/mcp-v8/fs-blobs \
       --fs-labels-db=/var/lib/mcp-v8/fs-labels \
       --policies-json=/etc/mcp-v8/policies.json
```

### Cluster storage requirement

Before switching to a cluster, update the [service policy](../concepts/policies.md#service-operations) for the cluster peers, S3 and cache operations. The local-only profile denies remote storage.

The node-local blob store is **single-node only**. In a cluster, labels replicate cluster-wide but node-local blobs do not, so a label advanced on one node would resolve on another to a manifest that node is missing. The server therefore **rejects** `--fs-store dir` in cluster mode. Select `--fs-store s3` instead. Use `--fs-store s3 --s3-bucket BUCKET` (optionally with `--cache-dir` for a write-through cache):

```bash
mcp-v8 --http-port=3000 --cluster-port=4000 --node-id=node1 \
       --peers=node2@node2:4000,node3@node3:4000 \
       --fs-store s3 \
       --s3-bucket=my-mcp-fs \
       --cache-dir=/var/lib/mcp-v8/fs-cache \
       --policies-json=/etc/mcp-v8/policies.json
```

With `--fs-store s3 --s3-bucket BUCKET`, blobs and tree nodes live in S3 (so every node resolves them identically), and `--cache-dir` is a **size-bounded** local write-through cache in front of it — it never tries to mirror the whole bucket, so a multi-terabyte snapshot store stays usable on a node with a modest local disk.

## Mount staging and cache budget

Before guest execution, the Engine stages reachable snapshot trees and chunks on
its owning runtime. Prefetch overlaps directory lookahead and chunk requests
under a shared 32-operation I/O budget. Cache staging reservations protect warm
batches during concurrent prefetch; they do not permanently pin an entire mount.
Cold staging cost grows with the reachable snapshot. See the
[prefetch model](../concepts/fs-snapshots.md#the-userspace-overlay-mount) and
[benchmark procedure](development-validation.md#reproduce-the-filesystem-workload).

## Mount a snapshot in run_js

### Request-scoped hosts (Lambda)

Session-capable `run_js` calls are asynchronous by default. A host that freezes
the process when an HTTP response ends can suspend the execution before its
snapshot and session metadata are persisted. Send `"wait": true` to keep the
call open until the execution settles, including when the client supports MCP
tasks. The response includes `status`, `fs`, `execution_id`, and bounded console
`output` (up to 1 MiB; check `output_truncated`).

Keep the host's request timeout above the execution and storage deadlines.
Waiting is bounded to 305 seconds; `wait_timed_out: true` preserves the original
execution ID and is **not** permission to replay a possibly completed write.
With `--dynamodb-table`, completed execution records and console output can be
read by a fresh process; running isolates and cancellation handles remain
process-local. Without a shared metadata backend, do not rely on another
process recovering an execution ID. For durable serverless files,
combine `--fs-store s3` with `--dynamodb-table` and leave `--cache-dir` unset.
See the [Lambda deployment tutorial](../tutorials/lambda-dynamodb.md) for image,
IAM, invocation and recovery steps.

```json
{"tool":"run_js","arguments":{"code":"console.log(await fs.readFile('/work/state.txt', 'utf8'))","wait":true}}
```

Pass the `fs` parameter to `run_js`. The handle is either a **label name** (mounted at the label's current head) or a **64-hex CA id** (mounted detached/pinned). It is independent of the `heap` parameter.

MCP tool call:

```json
{
  "tool": "run_js",
  "arguments": {
    "code": "await fs.writeFile('/data/out.txt', 'hello'); 'done'",
    "fs": "main"
  }
}
```

The same over the REST execution endpoint, then reading back the resulting snapshot id from the execution status:

```bash
# Start the execution; the body carries an `fs` handle.
EXEC=$(curl -s -X POST http://localhost:3000/api/exec \
  -H "Content-Type: application/json" \
  -d '{"code":"await fs.writeFile(\"/data/out.txt\",\"hello\"); \"done\"","fs":"main"}' \
  | jq -r .execution_id)

# Poll status; the resulting snapshot appears as the `fs` field.
curl -s http://localhost:3000/api/executions/$EXEC | jq '{status, fs}'
# => { "status": "completed", "fs": "9f2c...<64 hex>" }
```

The `fs` field of a completed execution is the durable CA id of the snapshot the run produced. It is **not** automatically attached to any label — pushing it to a label is a separate step (`fs_push`).

### Writing a large file without buffering it

`fs.writeFile(path, value)` hands the whole `value` across in one call. For a file too big to hold in memory, use a streaming write handle — feed it in pieces (`Uint8Array` or string), then `close()`; the bytes are chunked on the fly and the file appears only after `close()`:

```js
const w = await fs.createWriteStream("/big/dump.bin");
for await (const chunk of source) {   // chunks of any size
  await w.write(chunk);
}
await w.close();
```

Copying a large file is also cheap: `fs.copyFile(src, dest)` clones the source's content-addressed entry by reference — no bytes are read or re-chunked.

## Operations table

Every operation routes through the same engine logic regardless of surface, so behaviour is identical across the three.

| Operation | MCP tool | HTTP | CLI verb |
|---|---|---|---|
| List labels | `fs_ls` | `GET /api/fs/labels` | `fs ls` |
| Resolve a label to its head | `fs_pull` | `GET /api/fs/labels/{label}` | `fs pull <label>` |
| Create / repoint a label | `fs_label` | `POST /api/fs/labels` | `fs label <name> <ca_id>` |
| Show a label's reflog | `fs_log` | `GET /api/fs/labels/{label}/log?limit=N` | `fs log <label> [--limit N]` |
| Advance a label (push) | `fs_push` | `POST /api/fs/push` | `fs push <ca_id> --label <l>` |
| Reset a label (rollback) | `fs_reset` | `POST /api/fs/reset` | `fs reset <label> <ca_id>` |
| Merge two snapshots | `fs_merge` | `POST /api/fs/merge` | `fs merge <ours> <theirs>` |

## List labels

```json
{ "tool": "fs_ls", "arguments": {} }
```

```bash
curl -s http://localhost:3000/api/fs/labels | jq
```

```bash
mcp-v8-cli fs ls
```

Returns each label name and its current head CA id.

## Resolve a label (pull)

Resolve a label to the CA id it currently points at. Use this value as the `fs` argument to `run_js` to mount the label's current head, or as the `expected` value when pushing.

```json
{ "tool": "fs_pull", "arguments": { "label": "main" } }
```

```bash
curl -s http://localhost:3000/api/fs/labels/main | jq
```

```bash
mcp-v8-cli fs pull main
```

A label that does not exist returns an error (`404` over HTTP).

## Create or repoint a label

Create a new label, or move an existing one, to a CA id. Accepts an optional `message`.

```json
{
  "tool": "fs_label",
  "arguments": { "name": "main", "ca_id": "9f2c...", "message": "seed snapshot" }
}
```

```bash
curl -s -X POST http://localhost:3000/api/fs/labels \
  -H "Content-Type: application/json" \
  -d '{"name":"main","ca_id":"9f2c...","message":"seed snapshot"}' | jq
```

```bash
mcp-v8-cli fs label main 9f2c... -m "seed snapshot"
```

## Push: advance a label

`fs_push` advances a label to a CA id — typically the `fs` value from a completed execution. The default is **reject-and-rebase**: pass `expected` (the head you pulled before the run) and the push fails if the label moved since.

To [publish skills from a shared snapshot](skills.md#publish-from-a-shared-snapshot),
push to the configured label. For labels under `__mcp_skills__/`, use the
[agent authoring tools](skills.md#publish-changes). Generic label operations
reject that reserved prefix.

```json
{
  "tool": "fs_push",
  "arguments": {
    "ca_id": "9f2c...",
    "label": "main",
    "expected": "1a4b...",
    "message": "add out.txt"
  }
}
```

```bash
curl -s -X POST http://localhost:3000/api/fs/push \
  -H "Content-Type: application/json" \
  -d '{"ca_id":"9f2c...","label":"main","expected":"1a4b..."}' | jq
```

```bash
mcp-v8-cli fs push 9f2c... --label main --expected 1a4b...
```

If the label moved since you pulled, the push is **rejected** — over HTTP this is status **`409`** with a body reporting the label's `current` head. Re-pull, rebase or merge your snapshot onto the new head, and push again.

Two explicit opt-outs of the safe default.

**`force`** moves the label unconditionally (still recording a reflog entry):

```bash
curl -s -X POST http://localhost:3000/api/fs/push \
  -H "Content-Type: application/json" \
  -d '{"ca_id":"9f2c...","label":"main","force":true}' | jq

mcp-v8-cli fs push 9f2c... --label main --force
```

**`detach`** touches no label and just echoes the CA id back (no `label` required):

```bash
curl -s -X POST http://localhost:3000/api/fs/push \
  -H "Content-Type: application/json" \
  -d '{"ca_id":"9f2c...","detach":true}' | jq
# => { "status": "detached", "ca_id": "9f2c..." }

mcp-v8-cli fs push 9f2c... --detach
```

## Reset: roll a label back

`fs_reset` moves a label back to an earlier CA id from its reflog. By default the target must already appear in the label's reflog (see `fs_log`); pass `allow_unlogged` to reset to any CA id anyway.

```json
{
  "tool": "fs_reset",
  "arguments": { "label": "main", "ca_id": "1a4b...", "message": "roll back bad run" }
}
```

```bash
curl -s -X POST http://localhost:3000/api/fs/reset \
  -H "Content-Type: application/json" \
  -d '{"label":"main","ca_id":"1a4b...","message":"roll back bad run"}' | jq
```

```bash
mcp-v8-cli fs reset main 1a4b... -m "roll back bad run"
```

A CA id that is not in the reflog (and without `allow_unlogged`) returns an error (`400` over HTTP):

```bash
mcp-v8-cli fs reset main deadbeef... --allow-unlogged
```

Resetting past a snapshot does not lose it: the snapshot stays reachable through its reflog entry (so you can roll forward) until that entry ages out of the GC retention window.

## Read the reflog

`fs_log` returns a label's move history oldest-first. Each entry has `at`, `from`, `to` (CA ids), `op` (`create` / `push` / `reset` / `force`), and an optional `message`. Use a `to` value as the `ca_id` for a reset. Bound long histories with `limit` / `?limit=N`, which returns only the most recent N entries.

```json
{ "tool": "fs_log", "arguments": { "label": "main", "limit": 20 } }
```

```bash
curl -s "http://localhost:3000/api/fs/labels/main/log?limit=20" | jq
```

```bash
mcp-v8-cli fs log main --limit 20
```

## Merge two snapshots

`fs_merge` combines two snapshots (CA ids) into a new one. Pass `base` — the snapshot both sides diverged from (e.g. the label head you mounted before two runs) — so that only paths **both** sides changed conflict; omit it for a 2-way merge where any path both sides changed conflicts.

```json
{
  "tool": "fs_merge",
  "arguments": { "ours": "9f2c...", "theirs": "7b3d...", "base": "1a4b..." }
}
```

```bash
curl -s -X POST http://localhost:3000/api/fs/merge \
  -H "Content-Type: application/json" \
  -d '{"ours":"9f2c...","theirs":"7b3d...","base":"1a4b..."}' | jq
```

```bash
mcp-v8-cli fs merge 9f2c... 7b3d... --base 1a4b...
```

Text files are merged at line level: edits to different lines of the same file auto-merge cleanly. The response is one of two shapes:

- **Clean** — `{ "status": "merged", "ca_id": "..." }`. The merge produced a new snapshot; push it to a label separately (it does not move any label on its own).
- **Conflict** — `{ "status": "conflict", "conflicts": [...] }`. Each conflict carries the `path`, each side's content id (`base` / `ours` / `theirs`, with `null` meaning the file is absent on that side), a `kind` (e.g. `text`, `modify/delete`), and for text the diff3 conflict `markers` plus unified `diff_ours` / `diff_theirs`. Resolve text conflicts by editing the markers, writing the file back, and pushing.

Auto-resolve every remaining conflict to one side with `prefer`:

```bash
mcp-v8-cli fs merge 9f2c... 7b3d... --base 1a4b... --prefer ours
```

```bash
curl -s -X POST http://localhost:3000/api/fs/merge \
  -H "Content-Type: application/json" \
  -d '{"ours":"9f2c...","theirs":"7b3d...","base":"1a4b...","prefer":"theirs"}' | jq
```

Valid `prefer` values are `ours`, `theirs`, or omitted/`none` (report conflicts).

## A full round-trip

1. `fs pull main` → note the current head `H` (use as `expected`).
2. `run_js` with `fs: "main"`, then read the execution's `fs` field → snapshot `S`.
3. `fs push <S> --label main --expected <H>` → advances `main`, or returns `409` if someone else moved it first.
4. On rejection: `fs pull main` again for the new head, `fs merge <S> <new-head> --base <H>`, then push the merged id.

## Optional reflog messages

`fs_push`, `fs_reset`, and `fs_label` each accept an optional `message` — a commit-style note recorded on the reflog entry and shown in `fs_log`. Messages are capped at **4096 bytes**; a longer message is rejected. On the CLI the flag is `-m` / `--message`.

## Policy gating

When an `fs_snapshot` policy chain is configured, snapshot reads, discovery, merges, and label-moving operations are gated through it. Every input retains the common fields:

```json
{
  "op": "list|pull|log|push|reset|label|merge",
  "label": "<submitted label or null>",
  "ca_id": "<resolved or target CA id, or null>",
  "session_id": "<MCP session id, when available>",
  "mcp_headers": { "<x-mcp-name>": "<value>" }
}
```

Each merge source first receives a `pull` decision with that source in `ca_id`, followed by one aggregate `merge` decision over all validated operands. Every decision occurs before any tree or file content is read; the aggregate input is:

```json
{
  "op": "merge",
  "label": null,
  "ca_id": null,
  "merge": {
    "ours": "<hex>",
    "theirs": "<hex>",
    "base": "<hex or null>",
    "prefer": "none|ours|theirs"
  }
}
```

`list` evaluates each label and resolved `ca_id`, and `log` evaluates each entry with `reflog.from` and `reflog.to`; denied records are omitted. `pull` policies receive both a submitted label and its resolved `ca_id`, or only `ca_id` for a detached snapshot. Push and reset inputs also include `current_ca_id` plus their operation-specific `expected_ca_id`, `force`, or `allow_unlogged` fields. A denied merge, mount, or pointer move returns an error before snapshot content is read or state changes. See [Policies](../concepts/policies.md) for how to configure a policy chain.

## See also

- [Concepts: Filesystem snapshots](../concepts/fs-snapshots.md)
- [How-to: Stateful sessions & heap snapshots](sessions-and-heaps.md)
- [How-to: Heap storage backends](storage-backends.md)
- [How-to: Clustering & replication (Raft)](clustering.md)
- [Concepts: Policies](../concepts/policies.md)

## Metadata and runtime payloads

`--sqlite-path` or `--dynamodb-table` selects metadata for session history,
heap tags, filesystem labels/reflogs, execution records, and upload grants.
[Metadata backend setup](metadata-backends.md) explains their independent
selectors and startup restrictions. In cluster mode the existing label
operations still use Raft; neither selector replaces Raft persistence.

Artifact and console bytes always use the configured S3 bucket or local runtime
blob directory. Other metadata obeys native database limits: there is no 128 KiB
spillover fallback. Filesystem GC does not collect runtime payloads. See
[runtime storage](../concepts/runtime-storage.md) for local runtime maintenance.

On Lambda, use `run_js` with `wait: true` so the request stays open through
execution and persistence. Durable metadata does not resume an interrupted
isolate or enable cancellation from another process.
