"""Interactive source for independently suspended run_js Promises."""
import json
from pathlib import Path
import sys

alias, journal = sys.argv[1:3]


def send(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)


def dispatch(method, params):
    if method == "server/discover":
        capabilities = {"tools": {}} if alias == "hand" else {"resources": {}, "prompts": {}}
        return {"supportedVersions": ["2026-07-28"], "capabilities": capabilities,
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": alias, "version": "1"}}}
    if method == "tools/list":
        return {"tools": [{"name": "choose", "inputSchema": {"type": "object"}}]}
    if method not in ("resources/read", "prompts/get", "tools/call"):
        raise ValueError("unknown operation")
    if "inputResponses" in params:
        if "requestState" in params or params["inputResponses"] != {
            "choice": {"action": "accept", "content": {"language": alias}},
            "open": {"action": "decline"},
        }:
            raise ValueError("wrong answers")
        return {"resultType": "input_required", "requestState": "private-" + alias}
    if "requestState" in params:
        if params["requestState"] != "private-" + alias:
            raise ValueError("wrong continuation")
        block = {"type": "text", "text": alias}
        if method == "tools/call":
            return {"content": [block]}
        if method == "prompts/get":
            return {"messages": [{"role": "user", "content": block}]}
        return {"contents": [{"uri": params["uri"], "text": alias}]}
    token = params.get("_meta", {}).get("progressToken")
    if token is not None:
        for value in (2, 1):
            send({"method": "notifications/progress", "params": {
                "progressToken": token, "progress": value, "total": 4, "message": alias,
            }})
    return {"resultType": "input_required", "inputRequests": {
        "choice": {"method": "elicitation/create", "params": {
            "mode": "form", "message": "Choose a language",
            "requestedSchema": {"type": "object", "required": ["language"],
                                "properties": {"language": {"type": "string"}}},
        }},
        "open": {"method": "elicitation/create", "params": {
            "mode": "url", "url": "https://example.test/approve",
            "message": "Confirm", "elicitationId": "page",
        }},
    }}


for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    with Path(journal).open("a", encoding="utf-8") as log:
        print(json.dumps(request), file=log)
    try:
        body = dispatch(request["method"], request.get("params") or {})
        body.setdefault("resultType", "complete")
        if request["method"] in ("server/discover", "tools/list", "resources/read") and body["resultType"] == "complete":
            body.update(ttlMs=60000, cacheScope="public")
        send({"id": request["id"], "result": body})
    except ValueError as error:
        send({"id": request["id"], "error": {"code": -32602, "message": str(error)}})
