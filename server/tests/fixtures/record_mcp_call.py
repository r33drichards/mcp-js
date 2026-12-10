"""A local MCP fixture that records each call and loses its first reply."""
import json
from pathlib import Path
import sys

journal = Path(sys.argv[1])
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "recorder", "version": "1"},
        }
    elif method == "tools/list":
        result = {"tools": [{"name": "record", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        first_call = not journal.exists()
        value = request["params"]["arguments"]["value"]
        with journal.open("a", encoding="utf-8") as output:
            print(value, file=output)
        if first_call:
            break
        result = {"content": [{"type": "text", "text": value}]}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
