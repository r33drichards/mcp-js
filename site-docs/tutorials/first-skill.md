# Read and verify your first MCP skill

Use a small Python client to find a JavaScript workflow and verify its
instructions and reference file against the server's manifest. The client
stops at inspection. It never calls `run_js`.

You'll need Linux (x86_64 or ARM64) or macOS (Apple Silicon), `curl` and
Python 3.8 or later. Use one terminal throughout. The client uses only the
Python standard library.

## 1. Install mcp-v8

Use a [release with Skills support](https://github.com/r33drichards/mcp-js/releases).
Versions through `v0.23.6` predate Skills.

If you already have a compatible `mcp-v8` on your `PATH`, skip the installation
command. Otherwise, use the [server installer](../install/overview.md#prebuilt-binary-install-scripts)
to install the latest release in `/usr/local/bin`. It may ask for `sudo`.

```sh
curl -fsSL https://raw.githubusercontent.com/r33drichards/mcp-js/ae070840b629dfd893139e55c5c676220830b858/install.sh | bash
```

Check that your installed server supports Skills.

```sh
mcp-v8 --help | grep -- '--skills-config'
```

Look for `--skills-config <PATH_OR_JSON>`. If nothing prints, stop here
until you have a release that includes this flag.

## 2. Download the example

Create a fresh directory and download the read-only configuration and both
files in the skill bundle. Keep the paths below so the server can find
`examples/skills` when it starts.

```sh
mkdir mcp-skill-demo
cd mcp-skill-demo
base=https://raw.githubusercontent.com/r33drichards/mcp-js/6ddc47f5f5314ab92110200ce85e10063382af56
for file in examples/skills-over-mcp/read-only.toml \
            examples/skills/javascript-workflow/SKILL.md \
            examples/skills/javascript-workflow/references/execution.md
do
  curl -fsSL --create-dirs "$base/$file" -o "$file"
done
cat examples/skills/javascript-workflow/SKILL.md
```

Look for `name: javascript-workflow` in the YAML at the top. It matches the
directory name. The instructions refer to `references/execution.md`. We'll
use MCP to fetch both files.

## 3. Start the server from Python

From `mcp-skill-demo`, run `python3 -q`. Paste the following blocks into
the same Python prompt in order. The first block starts the installed
`mcp-v8` server and connects to it over stdio. Leave `PORT` and `MCP_V8_*`
overrides unset so the server uses the downloaded configuration.

```python
import hashlib
import itertools
import json
import subprocess

server = subprocess.Popen(
    ["mcp-v8", "--config", "examples/skills-over-mcp/read-only.toml"],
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

## 4. Find the entry point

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

## 5. Check the bytes before reading the instructions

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

Look for both confirmations followed by the same `SKILL.md` you saw in step 2.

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
