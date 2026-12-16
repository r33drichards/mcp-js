# Serve skills over MCP

Choose a [host directory](#serve-a-host-directory), a
[shared filesystem snapshot](#publish-from-a-shared-snapshot) or an
[agent's own catalog](#enable-agent-editing). You can
[combine all three](../reference/skills.md#configuration).
For a first run with a working client, follow
[Read and verify your first MCP skill](../tutorials/first-skill.md).

Use an [installed mcp-v8 server](../tutorials/first-skill.md#1-install-mcp-v8)
with Skills support and a client that speaks MCP `2026-07-28`. Configure
your stdio client to launch the server with the commands below. The server
waits for JSON-RPC messages on stdin.

## Serve a host directory

[Download the example](../tutorials/first-skill.md#2-download-the-example)
and set the client's working directory to `mcp-skill-demo`. The read-only
configuration serves `skill://host/javascript-workflow/SKILL.md` without
enabling guest filesystem access or requiring a snapshot store.

```sh
mcp-v8 --config examples/skills-over-mcp/read-only.toml
```

To publish your own `daily` skill from `/srv/skills`, copy the example
configuration and make these changes.

1. Put a UTF-8 [`SKILL.md`](../reference/skills.md#bundle-format-and-limits)
   with `name: daily` and a description in `/srv/skills/daily/`. Place
   supporting files under the same directory.
2. Set `host_dir = "/srv/skills"` in `[skills]`. Keep the `skills` policy
   that allows `discover` and `read` for the `host` source.
3. In the example's `mcp.service` policy, replace the two rules matching
   `examples/skills` with the following rules. Keep the startup and
   transport grants. Allow the same paths in any
   [OS sandbox](os-sandbox.md).

```rego
allow if {
    input.operation == "skills.readdir"
    input.metadata.path == "/srv/skills"
}
allow if {
    input.operation in {"skills.readdir", "skills.read"}
    startswith(input.metadata.path, "/srv/skills/")
}
```

Restart with your edited configuration. Call `skills/get` with
`{"uri":"skill://host/daily/SKILL.md"}` and check the description.
Restart again whenever you change the files on disk.

## Publish from a shared snapshot

Use this recipe when a publisher maintains a collection and readers should
see new versions without a server restart. Start with a working
[filesystem snapshot store](fs-snapshots.md#enable-the-feature).
Keep the same blob store and label metadata across restarts.

Add this section to the server config. If `[skills]` already exists,
add the `snapshot` field there.

```toml
[skills]
snapshot = { label = "handbook", root = "/work/skills" }
```

Add a rule to the `mcp.skills` policy for the readers of this source. For
example, in a dedicated stdio process this rule grants access to the `fs`
source and its members.

```rego
allow if {
    input.principal.transport == "stdio"
    input.source == "fs"
    input.operation in {"discover", "read"}
}
```

Allow `pull` for `handbook` in `fs_snapshot`, and `lstat`, `readdir` and
`readFile` on the selected subtree in `filesystem`. Keep the corresponding
[service grants](../concepts/policies.md#service-operations). Restrict
`writeFile` and `push` to your publisher. Restart the server to load the
configuration.

To publish a new `daily` skill, use this JavaScript as the `code` argument
in step 2. It writes the entry point into the snapshot workspace.

```js
await fs.writeFile(
  "/work/skills/daily/SKILL.md",
  "---\nname: daily\ndescription: Summarize the day.\n---\nList decisions.\n"
);
```

1. As the publisher, [pull the label](fs-snapshots.md#resolve-a-label-pull)
   and save the current snapshot ID. For a new label, start with a fresh
   workspace.
2. Call `run_js` with `wait: true`. For an existing label, pass the saved ID
   as `fs`. Save the `fs` value from the completed execution.
3. [Push the snapshot](fs-snapshots.md#push-advance-a-label) with `fs_push`.
   Set `label` to `handbook`, `ca_id` to the execution's `fs` value and
   `expected` to the previous ID. Omit `expected` for first publication.
   Check for `status: "advanced"`.
4. As a reader, call `skills/get` for `skill://fs/daily/SKILL.md`. A
   successful `run_js` alone leaves the published bundle unchanged.

To **pin a version**, replace `label` in the `snapshot` table with `ca_id`
set to the full 64-digit hexadecimal ID. Update `fs_snapshot` to allow
`pull` for that `ca_id` and restart. Subsequent moves of `handbook` leave
the pinned version unchanged.

## Enable agent editing

Use a dedicated stdio process for one trusted owner. The
[authoring configuration](https://github.com/r33drichards/mcp-js/blob/v0.24.0/examples/skills-over-mcp/author.toml)
assigns the ID `notebook`, sets `allow_edits = true` and grants the
necessary operations on its managed label. Save the file as `author.toml`
in the client's working directory. Use a private data directory and reuse it
on restart.

```sh
mcp-v8 --config author.toml --session-db-path ./notebook-data
```

Check `tools/list` for `register_skill` and `edit_skill`. Changing the
agent ID also requires changing the `fs_snapshot` policy's label to
`__mcp_skills__/<id>`. Use a separate owner deployment for each mutually
untrusted agent.

### Publish changes

Use each JSON object below as the `params` of a `tools/call` request.
Add the [required `_meta`](../reference/skills.md#request-metadata).
Start with a new skill name.

```json
{
  "name": "register_skill",
  "arguments": {
    "name": "daily",
    "files": [
      {
        "path": "SKILL.md",
        "text": "---\nname: daily\ndescription: Summarize the day.\n---\nList decisions.\n"
      }
    ]
  }
}
```

Check for a JSON-RPC error or `result.isError: true` first. On success,
parse `result.content[0].text` as JSON and save `uri` and `revision`.
Use the returned URI and replace `REVISION_FROM_REGISTER` with that
revision to change the instructions and add a reference in one publication.

```json
{
  "name": "edit_skill",
  "arguments": {
    "uri": "skill://agent/notebook/daily/SKILL.md",
    "expectedRevision": "REVISION_FROM_REGISTER",
    "files": [
      {
        "path": "SKILL.md",
        "text": "---\nname: daily\ndescription: Summarize the day.\n---\nFollow references/format.md.\n"
      },
      {"path": "references/format.md", "text": "List decisions and owners.\n"}
    ]
  }
}
```

Call `skills/get` with the returned URI. Both files should appear in
`result.skill.resources`. Read the reference with `resources/read` and
check its digest. Files omitted from an edit keep their previous contents.

### Edit alongside other agents

Keep the revision from `skills/get` or the previous publication. Prepare
changes locally and send only the files you want to add or replace.
The server creates the private branch and merges it in the same
`edit_skill` call. You can update `references/format.md` while another
agent updates `SKILL.md`. Neither agent needs a lock or a branch name.
If the error names a conflicting file, read that file before resubmitting.

### Recover from a conflict or a lost reply

1. Fetch the current manifest with `skills/get`. After an uncertain
   registration, use the expected entry point URI, such as
   `skill://agent/notebook/daily/SKILL.md`. Allow for follower lag in a cluster.
2. Compare the manifest and the affected files with your intended changes.
   If the changes are already present, stop. If storage or access failed,
   restore access and check again before writing.
3. If an edit is still needed, reconcile any intervening changes. Use
   `result.skill._meta["io.github.r33drichards.mcp-js/revision"]` as the
   new `expectedRevision`. [Independent edits merge automatically](../concepts/skills.md#how-private-edits-merge-into-the-catalog).

### Keep existing skills read-only

Set `allow_edits = false` and remove the agent's `register`, `edit`,
`writeFile` and `push` permissions. Keep the same agent ID, storage and
read grants. Restart and confirm that `skills/get` still works and
`tools/list` omits both authoring tools.

For operator rollback, use the storage API to conditionally move the
managed label to a retained reflog root. Generic `fs_push`, `fs_label` and
`fs_reset` calls reject reserved labels. Coordinate garbage collection
across processes if they share a blob backend.

## Connect over Streamable HTTP

Use [`--http-port`](transports.md#expose-streamable-http) and the `/mcp`
endpoint. The bundled examples authorize stdio. For HTTP, grant the HTTP
transport operations and replace the stdio condition in the `skills`
policy with checks on the verified `input.principal.issuer` and
`input.principal.subject`. For edits, configure
[JWKS owner verification](authentication.md#enable-jwks-verification).
Keep the source and operation restrictions in place.

With `MCP_URL` set to the server's base URL and `MCP_TOKEN` set to the
owner's bearer token, check the first page of visible skills.

```sh
curl --fail-with-body "$MCP_URL/mcp" \
  -H "Authorization: Bearer $MCP_TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: skills/list' \
  --data-binary '{
    "jsonrpc": "2.0", "id": 1, "method": "skills/list",
    "params": {"_meta": {
      "io.modelcontextprotocol/protocolVersion": "2026-07-28",
      "io.modelcontextprotocol/clientInfo": {"name": "skill-reader", "version": "1"},
      "io.modelcontextprotocol/clientCapabilities": {}
    }}
  }'
```

## Check what a client can read

To verify discovery and file access with actual clients, follow
[Test Skills with Pi and Codex](development-validation.md#test-skills-with-pi-and-codex).

- If `server/discover` advertises Skills but the list is empty, check
  [policy inputs](../reference/skills.md#policy-inputs) for the source URI,
  ancestor directories and every file in the bundle. Confirm the label
  actually points to the published snapshot.
- For each `resources/read` result, encode `text` as UTF-8 or decode `blob`
  from base64. Compare the byte count and SHA-256 with the manifest. Parse
  the entry point's YAML and compare it with `frontmatter`. On a mismatch,
  discard the bundle and refresh with `skills/get` before seeking approval.
- If a cursor expires, restart the same list or directory request without
  `cursor`. See [methods and pagination](../reference/skills.md#methods)
  for the response fields.
