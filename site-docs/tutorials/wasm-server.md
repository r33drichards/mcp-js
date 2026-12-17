# Call your first downstream MCP tool with Wasmer

You'll run a small stock service and use a WebAssembly build of mcp-js
to answer two questions. How much tea is in stock? How many units of tea
and coffee are there in total?

For the first answer, your Python MCP client will call a forwarded tool.
For the second, it will send a TypeScript program to `run_js` that calls
the same tool twice. You'll use the returned execution ID to read back
the answer. Both programs run locally. You won't need an Edge account
or an API key.

## 1. Prepare the WASIX package

Use a Unix shell, Python 3.11 or later, `unzip` and the
[Wasmer CLI](https://docs.wasmer.io/install) (tested with 7.6.0).
You'll use **WASIX** because the server needs a socket to reach the
stock service.

Open [GitHub Releases](https://github.com/r33drichards/mcp-js/releases)
and choose a release that lists `mcp-js-wasix.zip` and
`mcp-js-wasix.zip.sha256` under **Assets**. Download both files into
an empty directory. You can do this without signing in.

In that directory, run `sha256sum -c mcp-js-wasix.zip.sha256` on Linux
or `shasum -a 256 -c mcp-js-wasix.zip.sha256` on macOS. Once you see
`mcp-js-wasix.zip: OK`, unpack the server and install the Python MCP SDK.

```sh
unzip mcp-js-wasix.zip
wasmer package build --check ./wasm
python3 -m venv .venv
.venv/bin/python -m pip install 'mcp==1.30.0'
```

If no release has the ZIP yet, [build from source](../how-to/wasm-server.md#build-from-source)
and copy the resulting `target/packages/wasix/wasm` directory here.
Start the commands above at `wasmer package build`. Keep both terminals
in the directory that contains `wasm/` and `.venv/`.

## 2. Start the stock service

Save this as `stock.py`. It offers one tool called `search` over
Streamable HTTP. The tool takes a product name and returns a count.

```python
from mcp.server.fastmcp import FastMCP

stock = FastMCP("Stock", host="127.0.0.1", port=18999, json_response=True)

@stock.tool()
def search(q: str) -> str:
    """Look up the number of units in stock."""
    return str({"tea": 12, "coffee": 30}[q])

stock.run(transport="streamable-http")
```

In the first terminal, run the server and leave it running.

```sh
.venv/bin/python stock.py
```

Look for a startup message showing `http://127.0.0.1:18999`.
The MCP endpoint is at `/mcp` on that address.

## 3. Discover the tool and check the tea count

In the second terminal, save this program as `total.ts`. For now, it
prints the first configured server, the first tool and the type of
the global `fetch` function.

```ts
const [server] = mcp.servers
const [tool] = mcp.listTools(server)
console.log(server, tool.name, typeof fetch)
```

Save the following as `client.py`. The client starts Wasmer over stdio.
It gives the stock service the alias `east`, passes in the policy bundled
with the package and limits outbound connections to the stock service.

```python
import asyncio
import json
from pathlib import Path
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

sources = [{"name": "east", "transport": "http", "url": "http://127.0.0.1:18999/mcp"}]
policy = Path("wasm/managed.rego").read_text()
server = StdioServerParameters(
    command="wasmer",
    args=[
        "run", "--net=ipv4:allow=127.0.0.1:18999/out",
        "--env", "MCP_JS_SERVERS=" + json.dumps(sources),
        "--env", "MCP_JS_POLICY=" + policy,
        "-e", "stdio", "./wasm",
    ],
)

async def call_json(client, name, arguments):
    reply = await client.call_tool(name, arguments)
    return json.loads(reply.content[0].text)

async def check():
    async with stdio_client(server) as streams, ClientSession(*streams) as client:
        await client.initialize()
        tools = await client.list_tools()
        print([tool.name for tool in tools.tools])
        tea = await client.call_tool("east__search", {"q": "tea"})
        print("Tea", tea.content[0].text)
        code = Path("total.ts").read_text()
        run = await call_json(client, "run_js", {"code": code})
        if run.get("error"):
            raise RuntimeError(run["error"])
        history = await call_json(client, "list_executions", {})
        assert [entry["execution_id"] for entry in history["executions"]] == [run["execution_id"]]
        lookup = {"execution_id": run["execution_id"]}
        info = await call_json(client, "get_execution", lookup)
        page = await call_json(client, "get_execution_output", lookup)
        assert page["data"] == run["output"]
        print(info["status"], page["data"])

asyncio.run(check())
```

Run the client.

```sh
.venv/bin/python client.py
```

You should see three lines.

```text
['run_js', 'get_execution', 'get_execution_output', 'list_executions', 'get_artifact', 'list_artifacts', 'east__search']
Tea 12
completed east search undefined
```

The first line lists the tools your client sees. The prefix in
`east__search` identifies the server that owns `search`. The client
called that tool directly and got **12** units of tea. The client also
checked that `list_executions` returned just one run. The direct call
didn't run any local JavaScript, so only `run_js` created an execution.

On the last line, `completed` is the status from `get_execution`. The
rest is the console output from `total.ts`. The client read it back with
`get_execution_output` and checked that it matched the one line returned
by `run_js`. Both lookups use the same execution ID.

Inside JavaScript the server and tool have separate names, `east` and
`search`. The value `undefined` means the script has no general-purpose
`fetch` function. It can still use the MCP tools granted by
`wasm/managed.rego`.

## 4. Add up the inventory in TypeScript

Replace the contents of `total.ts` with this program. The tool returns
text, so convert each count to a number before adding it.

```ts
let total: number = 0
for (const q of ["tea", "coffee"]) {
  const item = await mcp.callTool("east", "search", { q })
  total += Number(item.content[0].text)
}
console.log(total)
```

Run the same client again.

```sh
.venv/bin/python client.py
```

The first two lines stay the same. The last line now shows the sum
of 12 units of tea and 30 units of coffee.

```text
completed 42
```

Each client run closes its Wasmer process automatically, clearing the
in-memory history. That's why the client looks up the ID before leaving
the `async with` block. Press **Ctrl+C** in the first terminal to stop
the stock service.

You've used the same downstream tool from an MCP client and from
TypeScript. Next, [connect your own server](../how-to/wasix-mcp.md),
[save and retrieve an artifact](../how-to/wasm-server.md#keep-artifacts-across-requests)
or explore [how calls and permissions work](../concepts/wasm-server.md).
