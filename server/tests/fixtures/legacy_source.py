"""Recording initialized peer with connection-scoped watches and severity."""
import json
import os
import sys

watched = set()
level = None
version = 0


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def notify(method, params):
    send({"method": "notifications/" + method, "params": params})


for line in sys.stdin:
    req = json.loads(line)
    method, params = req["method"], req.get("params", {})
    with open(sys.argv[1], "a", encoding="utf8") as journal:
        journal.write(json.dumps([os.getpid(), method, params.get("uri")]) + "\n")
    if "id" not in req:
        continue
    result = {}
    if method == "initialize":
        result = {"protocolVersion": "2025-11-25",
                  "serverInfo": {"name": "old", "version": "1"},
                  "capabilities": {"resources": {"subscribe": True, "listChanged": True},
                                   "logging": {}}}
    elif method == "resources/subscribe":
        if params["uri"] == "memo:rejected":
            send({"id": req["id"], "error": {"code": -32602, "message": "Rejected"}})
            continue
        watched.add(params["uri"])
        notify("resources/updated", {"uri": params["uri"]})
    elif method == "resources/unsubscribe":
        watched.remove(params["uri"])
    elif method == "resources/list":
        result = {"resources": [{"uri": "memo:one", "name": f"Version {version}"}]}
    elif method == "resources/templates/list":
        result = {"resourceTemplates": []}
    elif method == "logging/setLevel":
        level = params["level"]
    elif method == "resources/read":
        uri = params["uri"]
        assert "io.modelcontextprotocol/logLevel" not in params.get("_meta", {})
        if uri == "memo:update":
            version += 1
            for resource in watched:
                notify("resources/updated", {"uri": resource})
            notify("resources/list_changed", {})
        if level:
            for severity in ("info", "error"):
                notify("message", {"logger": "secret", "level": severity, "data": "private"})
        result = {"contents": [{"uri": uri, "text": level or "quiet"}]}
    elif method != "ping":
        send({"id": req["id"], "error": {"code": -32601, "message": "Unknown"}})
        continue
    send({"id": req["id"], "result": result})
