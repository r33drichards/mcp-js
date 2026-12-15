"""Legacy stdio source. Every isolated process uses the same callback IDs."""

import json
import os
from pathlib import Path
import sys

log = Path(sys.argv[1])
caps = {}
parent = None
changed = False
draft = None


def send(**fields):
    print(json.dumps({"jsonrpc": "2.0", **fields}), flush=True)


for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    params = message.get("params", {})
    with log.open("a") as journal:
        journal.write(json.dumps([os.getpid(), message]) + "\n")
    if method == "server/discover":
        send(id=message["id"], error={"code": -32601, "message": "Use initialize"})
    elif method == "initialize":
        caps = params["capabilities"]
        send(id=message["id"], result={
            "protocolVersion": "2025-11-25",
            "capabilities": {"resources": {}},
            "serverInfo": {"name": "old", "version": "1"},
        })
    elif method == "ping":
        send(id=message["id"], result={})
    elif method == "resources/read":
        parent = message["id"]
        uri = params["uri"]
        assert "requestState" not in params and "inputResponses" not in params
        if uri == "memo:legacy":
            assert caps["roots"]["listChanged"] and "sampling" in caps
            send(id=99, method="roots/list")
        else:
            assert "elicitation" in caps
            send(id=99, method="elicitation/create", params={
                "mode": "form", "message": uri,
                "requestedSchema": {"type": "object", "required": ["value"],
                                    "properties": {"value": {"type": "string"}}},
            })
    elif method == "notifications/roots/list_changed":
        changed = True
    elif method is None and message["id"] == 99:
        if uri == "memo:legacy":
            assert message["result"]["roots"] == [{"uri": "file:///project"}]
            send(id=100, method="sampling/createMessage", params={
                "messages": [{"role": "user", "content": {"type": "text", "text": "Draft"}}],
                "modelPreferences": {"hints": [{"name": "local-model"}]},
                "maxTokens": 64,
            })
        else:
            value = message["result"]["content"]["value"]
            send(id=parent, result={"contents": [{"uri": uri, "text": value}]})
    elif method is None and message["id"] == 100:
        assert message["result"]["model"] == "local-model"
        draft = message["result"]["content"]["text"]
    if changed and draft is not None:
        send(id=parent, result={"contents": [{"uri": uri, "text": draft}]})
        draft = None
