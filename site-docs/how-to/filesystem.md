# Filesystem access

Recipes for enabling `fs` access, restricting it to a sandbox directory, and performing common file operations from JS.

## Enable filesystem access

Filesystem access is off by default. To enable it, supply a `filesystem` entry in the `--policies-json` configuration. For local HTTP, install the [development service policy](policies.md#start-a-local-server) and save these entries together in `/etc/mcp-v8/policies.json`. Later examples show the guest entry to replace.

```json
{
  "service": {"policies":[{"url":"file:///etc/mcp/service.rego"}]},
  "filesystem": {
    "policies": [
      {"url": "file:///etc/mcp-v8/fs-policy.rego"}
    ]
  }
}
```

Pass it on startup:

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port 8080 --policies-json /etc/mcp-v8/policies.json
```

Or inline:

```bash
mcp-v8 --bind-host 127.0.0.1 --http-port 8080 \
  --policies-json '{"service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},"filesystem":{"policies":[{"url":"file:///etc/mcp-v8/fs-policy.rego"}]}}'
```

The `fs` global becomes available to JS code as soon as the server starts with a valid policy chain. Without a `filesystem` entry the global is not injected and any attempt to access `fs` will throw a `ReferenceError`.

## Restrict access to a directory

Use a Rego policy that checks `input.path` (and `input.destination` for operations such as `rename` and `copyFile`) against an allowed prefix. Create `/etc/mcp-v8/fs-policy.rego`:

```rego
package mcp.filesystem

default allow = false

allow if {
    within_workspace(input.path)
    check_destination
}

within_workspace(path) if {
    path == "/var/mcp-workspace"
}

within_workspace(path) if {
    startswith(path, "/var/mcp-workspace/")
}

# Operations with no destination (readFile, writeFile, stat, etc.) always pass
check_destination if {
    not input.destination
}

# For rename, copyFile, and symlink, the destination must also be within the sandbox
check_destination if {
    input.destination
    within_workspace(input.destination)
}
```

For host-backed calls, `input.path` and `input.destination` are absolute,
symlink-resolved paths. The server performs I/O through the verified object or
parent-directory descriptors used to establish those values, so `..`, symlink,
and path-replacement races cannot redirect an allowed operation outside the
workspace. The original strings remain available as `input.requested_path` and
`input.requested_destination` when a policy also needs them for auditing.

Point your policies configuration at this file and restart the server. Any attempt to read or write outside `/var/mcp-workspace/` will be denied with:

```
fs.<operation> denied by policy: <path> is not allowed
```

## Restrict by operation

You can allow only specific operations by checking `input.operation`:

```rego
package mcp.filesystem

default allow = false

# Allow reads anywhere under the data directory but no writes
allow if {
    input.operation in {"readFile", "readdir", "stat", "exists"}
    startswith(input.path, "/data/")
}
```

Operation names match exactly what the JS wrapper passes: `readFile`, `writeFile`, `appendFile`, `readdir`, `stat`, `lstat`, `mkdir`, `rm`, `rename`, `copyFile`, `symlink`, `readlink`, `exists`.

Note: `fs.unlink` and `fs.rmdir` reuse the `rm` op internally, so their policy operation is `"rm"`.

## Use a remote OPA server

Replace the filesystem evaluator with a remote URL. Add a local `evaluator` decision for the exact OPA endpoint before sending each request. Keep the service entry for the server.

```json
{
  "evaluator": {"url":"inline:rego:package mcp.evaluator\nallow if { input.operation == \"evaluate\"; input.url == \"http://opa.internal:8181/v1/data/mcp/filesystem\" }"},
  "filesystem": {
    "policies": [
      {"url": "http://opa.internal:8181", "policy_path": "mcp/filesystem"}
    ]
  }
}
```

The server POSTs to `http://opa.internal:8181/v1/data/mcp/filesystem` with an `{"input": ...}` body and expects `{"result": {"allow": true|false}}`.

## Chain multiple evaluators

Set `"mode": "all"` (the default) to require every evaluator to return `true`, or `"mode": "any"` to allow if at least one returns `true`:

```json
{
  "filesystem": {
    "mode": "all",
    "policies": [
      {"url": "file:///etc/mcp-v8/fs-path-check.rego"},
      {"url": "http://opa.internal:8181", "policy_path": "mcp/filesystem"}
    ]
  }
}
```

## Common read/write/list operations

### Read a text file

```js
const text = await fs.readFile("/var/mcp-workspace/config.json", "utf8");
const config = JSON.parse(text);
```

### Read a binary file

```js
const bytes = await fs.readFile("/var/mcp-workspace/image.png");
// bytes is a Uint8Array (the Node-style default when no encoding is given)
```

### Write a text file (overwrites)

```js
await fs.writeFile("/var/mcp-workspace/output.txt", "result: ok\n");
```

### Write binary data

```js
const data = new Uint8Array([0x48, 0x69]);
await fs.writeFile("/var/mcp-workspace/blob.bin", data);
```

### Append to a file

```js
await fs.appendFile("/var/mcp-workspace/log.txt", new Date().toISOString() + "\n");
```

The file is created if it does not exist.

### List a directory

```js
const names = await fs.readdir("/var/mcp-workspace");
// returns string[] of filenames (not full paths)
```

### Get file metadata

```js
const info = await fs.stat("/var/mcp-workspace/config.json");
// Node fs.Stats-like: info.isFile(), info.isDirectory(), info.isSymbolicLink(),
// plus info.size, info.mode, info.mtimeMs, info.mtime (Date), ...
```

### Create a directory

```js
await fs.mkdir("/var/mcp-workspace/reports", { recursive: true });
```

### Check existence

```js
const exists = await fs.exists("/var/mcp-workspace/config.json");
```

### Remove a file

```js
await fs.unlink("/var/mcp-workspace/temp.txt");
// or equivalently:
await fs.rm("/var/mcp-workspace/temp.txt");
```

### Remove a directory tree

```js
await fs.rm("/var/mcp-workspace/old-reports", { recursive: true });
```

### Rename or move

```js
await fs.rename("/var/mcp-workspace/draft.txt", "/var/mcp-workspace/final.txt");
```

### Copy a file

```js
await fs.copyFile("/var/mcp-workspace/template.txt", "/var/mcp-workspace/output.txt");
```

## See also

- [Concepts: Filesystem access](../concepts/filesystem.md)
- [How-to: Security policies](../how-to/policies.md)
- [Reference: CLI flags](../reference/cli-flags.md)
