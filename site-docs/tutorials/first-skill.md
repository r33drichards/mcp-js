# Read and verify your first MCP skill

You will build a small Python client that finds a JavaScript workflow, reads
its instructions and its reference file, and checks both against the server's
manifest. The client stops at inspection. It never calls `run_js`.

Use a Linux or macOS checkout containing `examples/skills-over-mcp/`, a Rust
toolchain that can build the server, and Python 3.8 or later. Run the commands
from the repository root in one terminal. The example uses stdio and the
Python standard library.

## 1. Build the server and inspect the bundle

```sh
cargo build --locked -p server --bin server
cat examples/skills/javascript-workflow/SKILL.md
```

Look for `name: javascript-workflow` in the YAML at the top. It matches the
directory name. The instructions refer to `references/execution.md`. We'll
use MCP to fetch both files.

## 2. Start a local client

Run `python3 -q` and paste the following blocks at the Python prompt, in
order. Keep the same interpreter open throughout. The read-only configuration
lets the server capture `examples/skills` at startup. Leave `PORT` and
`MCP_V8_*` overrides unset so the server uses this configuration and stdio.

```python
import hashlib
import itertools
import json
import subprocess

server = subprocess.Popen(
    ["target/debug/server", "--config", "examples/skills-over-mcp/read-only.toml"],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8",
)
ids = itertools.count(1)
meta = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientInfo": {"name": "skill-reader", "version": "1"},
    "io.modelcontextprotocol/clientCapabilities": {},
}
```

The server may print startup messages to stderr. Its stdout carries one
JSON-RPC response per line for this client. Define a helper that sends a
request with the required metadata and waits for its result.

```python
def call(method, **params):
    params["_meta"] = meta
    request = {"jsonrpc": "2.0", "id": next(ids), "method": method, "params": params}
    print(json.dumps(request), file=server.stdin, flush=True)
    response = json.loads(server.stdout.readline())
    if "error" in response:
        raise RuntimeError(response["error"])
    return response["result"]

capabilities = call("server/discover")["capabilities"]
print(capabilities["extensions"]["io.modelcontextprotocol/skills"])
```

You should see `{'directoryRead': True}`. This server can also list the
children of a skill directory.

## 3. Find the entry point

```python
listing = call("skills/list")
uri = listing["skills"][0]["uri"]
print(uri)
skill = call("skills/get", uri=uri)["skill"]
print(skill["frontmatter"]["description"])
```

The example has one skill. Expect these two lines.

```text
skill://host/javascript-workflow/SKILL.md
Run JavaScript tasks with mcp-v8 and inspect their results.
```

The `host` part tells you which source supplied this entry. Save the full URI.
You can use it with `skills/get` on a later request without listing first.

## 4. Check the bytes before reading the instructions

The manifest in `skill["resources"]` lists each file's URI, byte count and
SHA-256 digest. Both files in this example are UTF-8 text. Encode them before
counting or hashing so the check uses bytes.

```python
verified = {}
for item in skill["resources"]:
    file_uri = item["uri"]
    content = call("resources/read", uri=file_uri)["contents"][0]
    data = content["text"].encode("utf-8")
    digest = "sha256:" + hashlib.sha256(data).hexdigest()
    if content["uri"] != file_uri or len(data) != item["size"] or digest != item["digest"]:
        raise ValueError(f"Discard this bundle and refresh the manifest for {uri}")
    verified[file_uri] = content["text"]
    print("verified", file_uri)

print(verified[uri])
```

Look for both confirmations followed by the same `SKILL.md` you saw in step 1.

```text
verified skill://host/javascript-workflow/SKILL.md
verified skill://host/javascript-workflow/references/execution.md
```

Now read the reference from the verified copy and close the server.

```python
print(verified["skill://host/javascript-workflow/references/execution.md"])
server.stdin.close()
print(server.wait(timeout=10))
```

The reference describes how to call `run_js` and inspect the result. The
final `0` means the server exited cleanly. Enter `exit()` to close Python.

You have verified that the two files match one manifest. Deciding whether
to follow the instructions is a separate step. Read about
[trust and file identity](../concepts/skills.md) or
[serve your own bundle](../how-to/skills.md).
