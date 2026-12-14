# Plan for Skills over MCP

**Proposed.** Let an MCP client discover and read skills from a host directory
and the supplied copy-on-write (CoW) filesystem in the same session. An operator
can also let an agent register and revise its own skills in that filesystem.
Clients can discover a published edit on their next request and after a
restart. This proposal changes no runtime behavior.

Implement the server side of the [Skills extension, Beta][beta] (SEP-2640)
on MCP `2026-07-28`. The extension defines discovery and reads. It reserves
`skills/` for protocol methods. Use two ordinary, optional MCP tools for
authoring. Loading, approval and execution remain with the client.

## Operator choices

This proposed TOML fragment shows all sources enabled. The deployment also
needs its usual storage, authentication and policy configuration.

```toml
fs_store = "s3"
s3_bucket = "example-agent-data"

[skills]
host_dir = "/srv/skills"
snapshot = { label = "handbook", root = "/work/skills" }

[skills.agent]
id = "notebook"
allow_edits = true
```

| Source | Example entry point | How changes appear |
| --- | --- | --- |
| Host directory | `skill://host/daily/SKILL.md` | Read-only snapshot at startup. Restart to refresh. |
| Configured CoW subtree | `skill://fs/daily/SKILL.md` | Read-only through Skills. Follow the published label head or pin a snapshot with `ca_id` in place of `label`. |
| Agent's own CoW label | `skill://agent/notebook/daily/SKILL.md` | Publish through the two tools when enabled. Turn edits off to keep serving existing skills read-only. |

All three entries can coexist. Resolve by full URI and preserve the source
prefix. Never pick a winner by name. The host and CoW sources work independently.
Omit `skills` to preserve today's capabilities, tools and I/O. A host-only
deployment needs no snapshot store. Both CoW sources reuse the configured
`FsStore` and `LabelStore`, including S3, its optional cache and the owner's
metadata backend. A durable setup must persist both blobs and label metadata.
For example, a publisher can write a skill with `run_js` and advance
`handbook` with `fs_push`. A detached execution result alone leaves the
published catalog unchanged. Restrict writes to this shared label to its
publishers, independently of the agent's edit permission.

Use one operator-assigned agent ID per [deployment owner][owner]. Map that ID
to a dedicated, reserved label in the owner's existing store, with skills under
`/work/skills/<name>/`. Keep the label independent of the current `run_js`
mount, session history and heap. Sessions for that agent share its skills.
Use separate owner deployments for mutually untrusted agents. Neither a
session ID nor a client-supplied header proves agent identity.

## What the agent sees

With edits enabled and authorized, a client calls `tools/call` with the
following name and arguments.

```json
{
  "name": "register_skill",
  "arguments": {
    "name": "daily",
    "files": [
      {"path": "SKILL.md", "text": "---\nname: daily\ndescription: Summarize the day.\n---\nList decisions.\n"}
    ]
  }
}
```

The tool returns the published URI and an opaque revision. The client can
call `skills/get` directly with that URI, even before listing. Its result
for this example uses `r1` as a stand-in for the revision.

```json
{
  "resultType": "complete",
  "ttlMs": 0,
  "cacheScope": "private",
  "skill": {
    "uri": "skill://agent/notebook/daily/SKILL.md",
    "frontmatter": {"name": "daily", "description": "Summarize the day."},
    "resources": [
      {
        "uri": "skill://agent/notebook/daily/SKILL.md",
        "size": 68,
        "digest": "sha256:e09bd679e0ca955a8c37938e524601993dd798395376ce025199d986fc3b5a7b"
      }
    ],
    "_meta": {"io.github.r33drichards.mcp-js/revision": "r1"}
  }
}
```

The client reads the file with `resources/read`. To revise the instructions
and add a reference in one publication, it calls `tools/call` again.

```json
{
  "name": "edit_skill",
  "arguments": {
    "uri": "skill://agent/notebook/daily/SKILL.md",
    "expectedRevision": "r1",
    "files": [
      {"path": "SKILL.md", "text": "---\nname: daily\ndescription: Summarize the day.\n---\nFollow references/format.md.\n"},
      {"path": "references/format.md", "text": "List decisions and owners.\n"}
    ]
  }
}
```

`register_skill` creates a new directory and requires `SKILL.md`.
`edit_skill` requires an existing managed entry and replaces only the named
files. Omitted files survive. Accept exactly one of UTF-8 `text` or base64
`blob` per relative path. Keep deletion, renames, nested skill creation and
arbitrary snapshot selection out of these tools. After success, refresh
`skills/get` or `skills/list` to see the new manifest. Publication grants no
approval to act on the revised content.

## Implementation sequence

### 1. Add the protocol and a read-only host catalog

Raise the primary [rmcp dependency](../../server/Cargo.toml) and workspace
lockfile from 3.5.1 to a tested release with [typed Skills handlers][sdk]
(target 3.14.0). Keep `rmcp_legacy` unchanged. Reuse fixtures and loader
tests from [PR #272](https://github.com/r33drichards/mcp-js/pull/272) where
applicable. Its SDK fork and direct S3 prefix scan are unnecessary here.

Add a typed `skills` section in [config.rs](../../server/src/config.rs)
backed by `--skills-config` / `MCP_V8_SKILLS_CONFIG`. Validate at
[bootstrap](../../server/src/bootstrap.rs) using normal precedence. Reject
empty roots, invalid agent IDs, ambiguous snapshot selectors, incompatible
transports and configurations lacking required stores or policies. In
[main.rs](../../server/src/main.rs), construct one catalog for the public
server and share it across requests. Exclude execution and scheduled workers.

Add a deny-by-default `skills` hook for discovery, reads, registration and
editing. Carry verified request identity and policy context into resource
handlers too, including the first sessionless HTTP request. Authorize each
request against its source and check entries before disclosing names,
metadata or bytes. Withhold a whole skill if any member is denied. Apply
the same visibility rules to directory listings and direct access. Never
interpret instructions, run scripts or grant `allowed-tools`.

Build a common index in `server/src/skills/`. Walk only configured roots.
For the host, extend the [descriptor-bound helpers][host] to descend from
an opened root with no-follow opens. Require explicit service grants for
directory and file I/O and honor the OS sandbox. Capture the bytes once
in a bounded blocking task. Serve only indexed URIs. Reject symlinks,
special files, traversal, encoded separators, duplicate normalized paths
and file/directory conflicts in both sources. Never reopen a client URI as
a path. Host publication must not enable guest filesystem access.

Validate every `SKILL.md` against [Agent Skills][format]. Parse bounded
UTF-8 YAML, check the required description and matching directory name,
and preserve all frontmatter fields as JSON. Each manifest lists the entry
point and every supporting file exactly once, with byte length and lowercase
`sha256:` digest of the original bytes. A nested skill gets its own entry and its
files also count toward every enclosing manifest. Accept up to 512 files
and 16 MiB per skill. Bound total entries, path depth, metadata, bytes and
concurrent scans separately, including empty files. Reject an invalid
bundle as a unit. Never truncate a manifest.

Implement the same behavior in `McpService` and `StatelessMcpService` in
[mcp.rs](../../server/src/mcp.rs) for stdio and Streamable HTTP.

| Method | Contract |
| --- | --- |
| `server/discover` | With a configured source, declare `resources` and `extensions["io.modelcontextprotocol/skills"]`. Enable `directoryRead` only once all served directories support it. |
| `skills/list` | Return authorized entries in URI order with opaque cursors. Keep each manifest on one page. |
| `skills/get` | Resolve the full `SKILL.md` URI independently of prior pages. Return the same entry as the list for that version. |
| `resources/list` | Preserve `docs://` entries and paginate the combined list with visible skill entry points. |
| `resources/read` | Preserve docs. Return a single indexed file as text or a base64 blob with the correct MIME type. Use `text/markdown` for `SKILL.md`. |
| `resources/directory/read` | Page through direct children. Return an empty array for an empty directory. Directories use `inode/directory` and URIs without a trailing slash. |

Require the base request `params._meta` for protocol version, client info
and capabilities. For successful skill and resource results set
`resultType: "complete"`, `ttlMs: 0` and `cacheScope: "private"`. Reject
unknown or inaccessible URIs, wrong resource kinds and invalid cursors with
`-32602`. Use `-32603` for internal errors and `-32601` for unadvertised
methods. Preserve older clients' tools and docs. Reject explicit skills
configuration on legacy `--sse-port` with guidance to use `--http-port`.

### 2. Read the supplied CoW filesystem

Resolve the configured label once per request, or use the configured
64-hex content address. Reuse the engine's supplied snapshot handles.
Pin the root with [SessionMount][mount]. Walk only the selected subtree
on the storage runtime. Disable passthrough for
this view even if guests have `--fs-passthrough`. Avoid warming a whole
workspace. Use the same index builder as for host files. Compute SHA-256
from file bytes, since the store uses BLAKE3 for tree and chunk identity.

Keep [filesystem hooks][fs], `fs_snapshot` pull/push checks and
[service I/O approvals][service] independent. Constrain effective paths
after hook rewrites and hash exactly the bytes served. Do not treat a
storage failure as an empty catalog or fall back to another source.

Cache bounded immutable indexes by owner, source, root hash, subtree
and authorization context. Recheck
access on every hit. Bind cursors to the visible catalog version, caller,
method and directory. Reject a stale cursor and restart pagination.
If a label moves between discovery and a read, the client verifies bytes
against its held manifest, discards a mismatch and refreshes via `skills/get`.
Cluster followers can lag until they apply the change. Keep configured
detached roots reachable during [garbage collection][gc] and coordinate
collection with in-flight reads and publication.

### 3. Enable agent authoring separately

Default `allow_edits` to false. Require a configured agent and a trusted
binding to the verified HTTP owner or a dedicated local stdio process.
When disabled, omit both tools and reject calls by name. Gate tool
listing, lookup and invocation, including direct calls. Keep
`docs://tools` consistent with discovery. Pass the trusted binding through
[dispatch](../../server/src/mcp_dispatch.rs). Reserve agent labels in the
[shared engine operations][engine] so generic label, push, reset and mount
paths cannot publish changes around these checks. Apply this across MCP,
REST and native callers. Leave ordinary workspace labels unchanged.

1. Resolve and authorize the managed head. Allow an empty overlay only on
   confirmed absence for first registration. Distinguish absence from policy
   denial and storage failure internally. Reject duplicate registration,
   foreign URIs and stale revisions. Derive the revision from the managed
   head and URI. This deliberately invalidates revisions after any change
   to the agent label, including edits to another skill.
2. Apply the batch to one isolated mount. Validate the complete candidate
   catalog and all limits before publication. Flush immutable chunks and
   tree nodes with `SessionMount::push`. This produces a detached root.
3. Check the push policy against the original and proposed roots. Advance
   the label and reflog together with [LabelStore::cas][labels], expecting
   the original head or absence. Only then return the URI and new revision.
   A losing writer gets a tool error and must refresh before retrying.
   Never force a push or automatically replay an ambiguous result.
4. A failed validation or blob write leaves the prior head intact. If the
   commit acknowledgement is lost, read back the head and compare the
   manifest before deciding whether another write is needed. Retain old
   heads per reflog policy for operator rollback. Log the operation, source,
   outcome and revision without file contents, header values or credentials.

## Acceptance checks

- [ ] Validate wire fixtures against the [pinned Beta schema][schema] and
      assert the prose requirements separately. Exercise real stdio and
      [sessionless HTTP][http] requests, empty and disabled catalogs,
      pagination, direct lookup, directory errors, text and binary reads.
      Retest legacy initialization, SSE, tasks and `docs://` resources.
- [ ] Run identical fixtures on host, directory-backed CoW and S3-backed CoW
      with a local S3-compatible endpoint. Test mixed sources, duplicate
      names, nested manifests, invalid YAML, exact and exceeded limits,
      symlink swaps and a missing CoW file with host passthrough enabled.
- [ ] Prove that disabled tools cannot be called by name. Exercise denied
      reads on a warm cache, changed policy, wrong owner, rewritten paths,
      reserved labels and attempts to edit host or shared entries.
- [ ] Register, read, edit and rediscover a skill from a fresh process with
      the same blob and metadata stores. Verify every digest, including a
      changed reference. Race two creates and two edits. Inject a failed
      upload and a lost commit reply. Check the head, reflog, rollback,
      collection and [cluster convergence][cluster] after each scenario.
- [ ] Ship an example bundle, minimal read-only and authoring policies,
      updated CLI/config/tool and Nix references, and the service operation
      inventory. Run `cargo test --locked -p server -- --test-threads=1`
      and the generated documentation check with the implementation.

[beta]: https://github.com/modelcontextprotocol/ext-skills/blob/c040fe23ec084fbb540390f994a50c8c75e72f7b/specification/beta/skills.mdx
[schema]: https://github.com/modelcontextprotocol/ext-skills/blob/c040fe23ec084fbb540390f994a50c8c75e72f7b/schema/beta/schema.json
[format]: https://agentskills.io/specification
[sdk]: https://github.com/modelcontextprotocol/rust-sdk/blob/rmcp-v3.14.0/crates/rmcp/src/handler/server.rs
[owner]: ../../site-docs/concepts/authentication.md
[host]: ../../server/src/engine/host_fs.rs
[mount]: ../../server/src/engine/fs_mount.rs
[fs]: ../../server/src/engine/fs.rs
[engine]: ../../server/src/engine/ffi.rs
[labels]: ../../server/src/engine/fs_labels.rs
[gc]: ../../server/src/engine/fs_gc.rs
[service]: ../../server/src/service_io.rs
[http]: ../../server/tests/sessionless_http_e2e.rs
[cluster]: ../../server/tests/fs_cluster.rs
