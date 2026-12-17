# Skills over MCP reference

mcp-v8 implements the [Skills extension, Beta](https://github.com/modelcontextprotocol/ext-skills/blob/c040fe23ec084fbb540390f994a50c8c75e72f7b/specification/beta/skills.mdx)
for MCP `2026-07-28` over stdio and Streamable HTTP. The
[Beta schema](https://github.com/modelcontextprotocol/ext-skills/blob/c040fe23ec084fbb540390f994a50c8c75e72f7b/schema/beta/schema.json)
defines discovery and reads. `register_skill` and `edit_skill` are optional
mcp-v8 tools. For setup instructions, see
[Serve skills over MCP](../how-to/skills.md).

## Configuration

Skills are off by default. A configured catalog requires at least one source
and an explicit `skills` policy. The server rejects unknown fields and
explicit Skills configuration with legacy `--sse-port`. Execution and
scheduled workers do not serve the catalog.

The [`--skills-config` flag](cli-flags.md#skills) takes precedence
over `MCP_V8_SKILLS_CONFIG`, then the [configuration file](config-file.md).
The flag and environment variable accept inline JSON or a path to a JSON
file containing the source object. In TOML, use `[skills]`. In a JSON server
config, use a `skills` object. The structured section and `skills_config`
key are mutually exclusive within a file.

This TOML fragment combines all three sources with agent editing disabled.
The [policy requirements](#policy-inputs) apply to each enabled source.

```toml
fs_store = "dir"

[skills]
host_dir = "/srv/skills"
snapshot = { label = "handbook", root = "/work/skills" }

[skills.agent]
id = "notebook"
allow_edits = false
```

| Field under `skills` | Type and constraints |
| --- | --- |
| `host_dir` | Nonblank directory path on Unix. The directory may be empty. Relative paths resolve from the process working directory. No `..` components or symlinks. |
| `snapshot.root` | Required for `snapshot`. Absolute path to a named directory in the virtual filesystem, such as `/work/skills`. |
| `snapshot.label` | Nonempty label to follow. The prefix `__mcp_skills__/` is reserved. Exactly one of `label` and `ca_id` is required. |
| `snapshot.ca_id` | Fixed snapshot root encoded as 64 hexadecimal digits. |
| `agent.id` | Required for `agent`. 1–64 ASCII letters, digits, hyphens or underscores, starting with a letter or digit. |
| `agent.allow_edits` | Boolean, default `false`. HTTP edits require [verified owner authentication](../how-to/authentication.md#enable-jwks-verification). |

| Source | Source URI | Root and refresh |
| --- | --- | --- |
| `host` | `skill://host` | Startup copy of `host_dir`. Restart to refresh. |
| `fs` | `skill://fs` | `snapshot.root` under the label head resolved for the request, or the pinned snapshot. |
| `agent` | `skill://agent/<id>` | `/work/skills` under the owner's reserved label `__mcp_skills__/<id>`. |

The entry point appends `/<relative-directory>/SKILL.md` to the source URI.
Resource URIs use percent-encoded UTF-8 paths. The exact URI returned by
the server identifies the resource.

## Request metadata

Every Skills request includes `params._meta`. The following is a complete
sessionless request for the first page.

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "skills/list",
  "params": {
    "_meta": {
      "io.modelcontextprotocol/protocolVersion": "2026-07-28",
      "io.modelcontextprotocol/clientInfo": {"name": "skill-reader", "version": "1"},
      "io.modelcontextprotocol/clientCapabilities": {}
    }
  }
}
```

Streamable HTTP uses `POST /mcp` with `Content-Type: application/json`,
`Accept: application/json, text/event-stream`, `MCP-Protocol-Version: 2026-07-28`
and `Mcp-Method` equal to the JSON-RPC method. `resources/read` also
requires `Mcp-Name` equal to `params.uri`. For `tools/call` it must equal
`params.name`. Existing transport authentication applies to each request.

## Methods

Parameters below are in addition to `_meta`. Successful Skills and resource
reads and lists carry `resultType: "complete"`, `ttlMs: 0` and
`cacheScope: "private"`.

| Method | Parameters | Result |
| --- | --- | --- |
| `server/discover` | None | A `capabilities.resources` object and `true` at `capabilities.extensions["io.modelcontextprotocol/skills"].directoryRead`. |
| `skills/list` | Optional `cursor` | `skills` array of visible manifests in URI order. Each manifest fits on one page. |
| `skills/get` | `uri` of an entry point | `skill` containing the same manifest as a list at that version. No prior listing required. |
| `resources/list` | Optional `cursor` | `resources` array of `docs://` resources and visible `SKILL.md` entry points. |
| `resources/directory/read` | Directory `uri` without a trailing slash, optional `cursor` | `resources` array of direct children. Directories use `inode/directory`. An empty directory returns `[]`. |
| `resources/read` | File `uri` | One item in `contents` with `uri`, `mimeType` and either UTF-8 `text` or standard base64 `blob`. Entry points use `text/markdown`. |

Pages contain up to 32 items. A response with more results includes
`nextCursor`. Its value is the next request's `cursor`. Cursors are opaque
and bound to the server process, visible catalog version, caller context,
method and directory. A new page sequence starts without `cursor`.

## Manifest

The following `skill` object describes the [tutorial bundle](../tutorials/first-skill.md).
`frontmatter` preserves the parsed YAML fields. Each resource gives its
original byte count and a lowercase SHA-256 digest of the file bytes.

```json
{
  "uri": "skill://host/javascript-workflow/SKILL.md",
  "frontmatter": {
    "name": "javascript-workflow",
    "description": "Run JavaScript tasks with mcp-v8 and inspect their results."
  },
  "resources": [
    {
      "uri": "skill://host/javascript-workflow/SKILL.md",
      "size": 267,
      "digest": "sha256:c7cfd2b565303140d6fb15d5455ce013c74cc620d0cea1ebf30355589b0c602c"
    },
    {
      "uri": "skill://host/javascript-workflow/references/execution.md",
      "size": 272,
      "digest": "sha256:cc931cc6a6ceecfc5242d01373e0436979894f5cf23ff297e9c5e9d8f788a8be"
    }
  ]
}
```

Managed entries also expose an opaque revision at
`skill._meta["io.github.r33drichards.mcp-js/revision"]`, including when
edits are disabled.

## Bundle format and limits

`SKILL.md` is a UTF-8 file in a named directory. It starts with YAML
frontmatter between two lines containing `---`. Keys must be unique strings
and values must be representable as JSON. YAML tags are unsupported.

| Field | Rule |
| --- | --- |
| `name` | Required. Matches the directory name. 1–64 characters. Allows Unicode lowercase, modifier and other letters, and numbers. Hyphens must be single and internal. |
| `description` | Required nonblank string, at most 1,024 characters. |
| `compatibility` | Optional nonblank string, at most 500 characters. |
| `license` | Optional string. |
| `metadata` | Optional object with string values. |

| Scope | Inclusive limit |
| --- | --- |
| One skill, including `SKILL.md` and all nested files | 512 files, 16 MiB total |
| One source | 4,096 file and directory entries, 64 MiB of files, 8 MiB of serialized manifests |
| Relative path | 32 components, 1,024 bytes total, 255 bytes per component |
| Frontmatter | 64 KiB of YAML, 16 levels of nesting and a separate 65,536-unit expansion limit |
| Catalog | Four concurrent scans or publications |
| MCP transport with editing enabled | 24 MiB per stdio request line or Streamable HTTP request body, including JSON and base64 overhead |

The expansion limit counts one unit per parsed value, including keys,
plus one unit per UTF-8 byte in strings. Repeated aliases count each time.

Path components must be Unicode NFKC normalized. Empty components, `.`,
`..`, backslashes, percent signs and control characters are invalid in
file paths. Symlinks, special files, duplicate paths and file/directory
conflicts are rejected. Empty files count toward file limits.

## Policy inputs

The `skills` hook is a gate. Its default Rego rule is `data.mcp.skills.allow`.

| Input | Value |
| --- | --- |
| `operation` | `discover`, `read`, `register` or `edit` |
| `source` | `host`, `fs` or `agent` |
| `uri` | Source URI, directory URI or file URI under consideration |
| `label` | Shared or managed label, or `null` for host and pinned sources |
| `principal` | `{"transport":"stdio"}`, verified HTTP `issuer` and `subject`, or `null` for unauthenticated HTTP |
| `session_id` | Session identifier when available, otherwise `null` |
| `mcp_headers` | Current request's `X-MCP-*` headers with lowercase keys and the prefix removed |

Visibility requires both `discover` and `read` for the source, ancestors
and the entire bundle. Tool listing checks the corresponding authoring
operation on the agent source. Calls also check visibility and permissions
for the affected bundle.

An optional [service policy](../concepts/policies.md#service-operations) covers
`runtime.entropy` for cursors and `skills.readdir` and `skills.read` for
host paths. The `fs` and `agent` sources require a filesystem store,
label metadata, a `filesystem` policy and an `fs_snapshot`
policy. Snapshot reads use `pull`, `lstat`, `readdir` and `readFile`.
Managed writes additionally require `writeFile` and a conditional `push`.
For standalone publication with a service policy, grant `metadataFlush` for the
`labels` domain. The server flushes the label head and its history before
reporting success. If the flush fails, the write may already be visible.
[Check the current skill](../how-to/skills.md#recover-from-a-conflict-or-a-lost-reply)
before retrying.

## Authoring tools

The [generated tool schemas](mcp-tools.md#optional-skill-authoring) list the
arguments for `tools/call`. Only the agent source supports authoring.

| Tool | Required arguments | Effect |
| --- | --- | --- |
| `register_skill` | `name`, `files` | Creates a new directory. The batch must include `SKILL.md`. |
| `edit_skill` | `uri`, `expectedRevision`, `files` | Adds or replaces files in an existing managed skill. Other files survive. |

Each batch contains 1–512 files. Each file has a unique relative `path`
and exactly one of `text` or standard base64 `blob`. Deletion, renaming,
creating nested skills and selecting a different snapshot are unsupported.

On success, `result.content[0].text` contains a JSON string encoding an
object with `uri` and `revision`. Revisions cover one skill and all its files.
An unrelated skill can change without invalidating the revision.

For [concurrent edits](../how-to/skills.md#edit-alongside-other-agents),
the server uses `expectedRevision` to recover the original skill. If the
skill changed, the server searches the last 256 managed label updates for
the displaced revision. This requires `snapshot.log`, access to the retained
snapshot and, for local label storage, `metadataScan`. An unavailable base
requires a refresh. Older head-based revisions also require a refresh.

The server merges separate files and identical writes automatically.
For divergent writes to an existing file, it attempts a three-way line
merge when all three versions are UTF-8 without NUL bytes and each is at
most 64 KiB. Unresolved conflicts reject the entire batch and identify
the file URI. A competing publication triggers a fresh merge, up to eight
attempts. An uncertain publication never triggers an automatic retry.

## Errors

| Signal | Meaning |
| --- | --- |
| JSON-RPC `-32601` | Method unavailable, for example `skills/list` with no configured source. |
| JSON-RPC `-32602` | Invalid request metadata, unknown or inaccessible URI, wrong resource kind, invalid cursor or disabled authoring tool. |
| JSON-RPC `-32603` | Internal catalog failure, including an unreadable snapshot. |
| `result.isError: true` from a tool | The operation was denied, the batch was invalid, a revision conflicted, or storage or publication failed. The text describes the outcome. |

[Recover from a conflict or a lost reply](../how-to/skills.md#recover-from-a-conflict-or-a-lost-reply)
before resubmitting a write.
