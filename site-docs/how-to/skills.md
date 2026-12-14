# Serve skills over MCP

Use the [Skills extension, Beta](https://github.com/modelcontextprotocol/ext-skills/blob/c040fe23ec084fbb540390f994a50c8c75e72f7b/specification/beta/skills.mdx)
with MCP `2026-07-28` over stdio or Streamable HTTP. The server publishes
files as data. Clients decide whether to load, approve or execute them.
The server never interprets scripts or grants permissions from `allowed-tools`.

## Try the local examples

Build the server and run one example from the repository root. Each command
starts a dedicated stdio process for one trusted owner.

```sh
cargo build --locked -p server --bin server
target/debug/server --config examples/skills-over-mcp/read-only.toml
```

The [read-only example](https://github.com/r33drichards/mcp-js/blob/main/examples/skills-over-mcp/read-only.toml)
serves `skill://host/javascript-workflow/SKILL.md` and its reference file.
It needs no filesystem snapshot store or guest filesystem grant.

```sh
target/debug/server --config examples/skills-over-mcp/author.toml --session-db-path ./notebook-data
```

The [authoring example](https://github.com/r33drichards/mcp-js/blob/main/examples/skills-over-mcp/author.toml)
uses directory-backed blobs and sled metadata under a private data directory.
It grants only the managed label to the snapshot policy. To make the same
skills read-only, set `allow_edits = false` and remove the write grants.

## Choose sources

The following configuration fragment combines all three sources. Supply
your own transport, authentication, storage and policy settings. Omit
`skills` to disable the extension. The flag `--skills-config` accepts a JSON
object or a path to a JSON file. Precedence runs from the flag to
`MCP_V8_SKILLS_CONFIG` to the [config file](../reference/config-file.md).
Use `--http-port` for HTTP. Legacy `--sse-port` cannot serve skills.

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

| Example URI | Source and refresh behavior |
| --- | --- |
| `skill://host/daily/SKILL.md` | The server captures a read-only copy at startup. Restart to refresh. |
| `skill://fs/daily/SKILL.md` | Each request resolves the configured label once. Replace `label` with `ca_id` to pin a 64-hex snapshot. |
| `skill://agent/notebook/daily/SKILL.md` | All sessions for this owner and agent share the reserved label `__mcp_skills__/notebook`. |

Keep the full URI and server identity when selecting a skill. Names can
repeat. Put each bundle in a named directory containing UTF-8 `SKILL.md`
with YAML frontmatter. Nested skills have separate entries. Their files
also appear in each enclosing manifest. Keep symbolic links, special files,
dot segments, percent signs, backslashes and conflicting file and directory
names out of the tree. Use NFKC-normalized path segments.

Each skill can contain 512 files and 16 MiB in total. Each source allows
4,096 entries, 64 MiB of file bytes and 8 MiB of serialized manifests.
Relative paths have at most 32 components and 1,024 bytes. YAML frontmatter
is bounded to 64 KiB and 16 levels. The server permits four concurrent
catalog scans or publications. A malformed bundle fails validation as a
unit. Correct invalid host bundles before restarting.

## Set the policy boundaries

Configure an explicit `skills` policy with the default Rego rule
`data.mcp.skills.allow`. It receives `operation` (`discover`, `read`,
`register` or `edit`), `source` (`host`, `fs` or `agent`), `uri`, `label`,
`principal`, `session_id` and `mcp_headers`. Grant the source URI and its
members. Discovery and direct access require both discovery and read access
to the complete skill. Denying any member withholds the bundle. Tool listing
checks the corresponding operation on the agent source. Calls also check
the affected members.

- A verified HTTP principal contains `issuer` and `subject`. Unauthenticated
  HTTP reads have a null principal. Stdio supplies `{"transport":"stdio"}`.
  HTTP edits require [owner authentication](../concepts/authentication.md).
  Session IDs and client headers never establish ownership.
- Use one operator-assigned agent ID per owner. It starts with an ASCII
  letter or digit and contains up to 64 letters, digits, hyphens or
  underscores. Isolate mutually untrusted agents in separate deployments.
- Host startup requires `skills.readdir` and `skills.read` service grants
  on the configured absolute paths, plus OS sandbox access. A host catalog
  does not enable guest filesystem access. Cursor creation uses
  `runtime.entropy`.
- Snapshot and agent sources also require `filesystem` and `fs_snapshot`
  policies, a blob store, label metadata and the corresponding
  [service grants](../concepts/policies.md#service-operations). Reads use
  `pull`, `lstat`, `readdir` and `readFile`. Authoring adds `writeFile`
  and a conditional `push`. The snapshot view rejects redirected paths
  and never falls through to the host, even with `--fs-passthrough`.
- Control publishers of the shared label independently. A publisher can
  use `run_js` to write a detached snapshot and `fs_push` to advance
  `handbook` with the previous ID as `expected`. Only the push publishes
  it. Generic operations cannot use `__mcp_skills__/` labels.

## Discover and read

Include the following object as `params._meta` in every request. Use
the same protocol version in the HTTP header and supply the standard
`Mcp-Method` and applicable `Mcp-Name` headers.

```json
{
  "io.modelcontextprotocol/protocolVersion": "2026-07-28",
  "io.modelcontextprotocol/clientInfo": {"name": "notebook", "version": "1"},
  "io.modelcontextprotocol/clientCapabilities": {}
}
```

1. Check `server/discover` for `io.modelcontextprotocol/skills` and
   `directoryRead`. List manifests with `skills/list` or call `skills/get`
   directly with the entry point URI.
2. Use `resources/read` on a listed file. Decode `blob` as base64 or
   encode `text` as UTF-8. Check both the byte length and SHA-256 against
   the manifest. Compare the parsed frontmatter too. If they differ, discard
   the bytes and refresh the manifest. Ask for approval again after changes.
3. Use `resources/directory/read` on a directory URI without a trailing slash
   to list direct children. `resources/list` includes documentation and
   visible skill entry points. Follow `nextCursor` as `cursor` with the same
   caller, method and directory. Restart pagination on a stale cursor
   (`-32602`). Responses have private cache scope and zero TTL.

## Publish changes

Set `allow_edits = true` and grant the write policies to enable
[the two authoring tools](../reference/mcp-tools.md#optional-skill-authoring).
Call `tools/call` with the usual metadata and these parameters.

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

Use the returned `revision` in place of `r1`. It is also available under
`skill._meta["io.github.r33drichards.mcp-js/revision"]`.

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

Each unique relative path takes exactly one of `text` or base64 `blob`.
Omitted files survive. The tools cannot delete, rename or create nested skills.
A successful batch advances the managed head and appends one reflog entry.
Any head change invalidates prior revisions for all skills on that label.
On a conflict or lost reply, fetch the latest manifest and compare it with
the intended state before deciding whether to retry. Followers can lag.

Persist both metadata and blobs. For rollback, an operator can use the
storage API to conditionally advance the label to a retained reflog root.
The collector protects configured detached roots and in-flight skill
operations on the same store. Coordinate collection externally across
independent processes sharing a blob backend.
