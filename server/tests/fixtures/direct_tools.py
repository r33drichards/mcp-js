"""Recording stdio source for tools with overlapping names and schemas."""

import json
from pathlib import Path
import sys

alias, journal = sys.argv[1:3]
schema = {
    "type": "object",
    "properties": {"query": {"type": "string", "x-mcp-header": "Query"}},
    "required": ["query"],
    "additionalProperties": False,
}
descriptor = {
    "name": "search",
    "title": "Search",
    "description": "Search the selected source",
    "inputSchema": schema,
    "outputSchema": {
        "type": "object",
        "properties": {"source": {"type": "string"}},
        "required": ["source"],
    },
    "annotations": {"readOnlyHint": True},
    "_meta": {"example/label": "safe", "ui": {"resourceUri": "ui://dashboard"}},
}


def respond(method, params):
    if method == "server/discover":
        return {
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}, "resources": {}},
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": alias, "version": "1"}},
            "ttlMs": 0,
            "cacheScope": "private",
        }
    if method == "tools/list":
        return {
            "tools": [
                descriptor,
                {**descriptor, "name": "view", "_meta": {"ui": {"visibility": ["app"]}}},
                {**descriptor, "name": "private", "_meta": {"ui": {"visibility": ["model"]}}},
                {**descriptor, "name": "legacy", "_meta": {"ui/resourceUri": "ui://legacy"}},
                {**descriptor, "name": "conflict", "_meta": {
                    "ui": {"resourceUri": "ui://conflict"}, "ui/resourceUri": "ui://dashboard"
                }},
                {**descriptor, "name": "broken", "inputSchema": {"type": "bad-type"}},
                {**descriptor, "name": "duplicate"},
                {**descriptor, "name": "duplicate"},
                {**descriptor, "name": "blocked"},
            ],
            "ttlMs": 0,
            "cacheScope": "private",
        }
    if method == "resources/list":
        # Views may be preloaded even when the source does not list them.
        return {"resources": [], "ttlMs": 0, "cacheScope": "private"}
    if method == "resources/templates/list":
        return {"resourceTemplates": [], "ttlMs": 0, "cacheScope": "private"}
    if method == "resources/read":
        uri = params["uri"]
        page = {"uri": uri}
        if uri == "docs://readme":
            page.update({"mimeType": "text/plain", "text": alias})
        elif uri in ("ui://dashboard", "ui://legacy"):
            ui = {"csp": {"connectDomains": ["https://api.example.org"]}}
            if uri == "ui://legacy":
                ui["permissions"] = {"camera": {}}
            page.update({
                "mimeType": "text/html;profile=mcp-app", "text": f"<main>{alias}</main>\n",
                "_meta": {"ui": ui},
            })
            if sys.argv[3:] == ["interactive"]:
                page["text"] += Path(__file__).with_name("mcp_app.html").read_text()
        else:
            raise ValueError()
        return {"contents": [page], "ttlMs": 0, "cacheScope": "private"}
    if method != "tools/call":
        raise ValueError()
    with Path(journal).open("a", encoding="utf-8") as log:
        print(json.dumps(params), file=log)
    query = params["arguments"]["query"]
    if query == "disconnect":
        sys.exit(0)
    if query == "protocol":
        raise ValueError()
    if query == "error":
        return {"isError": True, "content": [{"type": "text", "text": "bad input"}]}
    return {
        "isError": False,
        "structuredContent": {"source": 42 if query == "bad-output" else alias},
        "content": [
            {"type": "text", "text": query},
            {"type": "image", "mimeType": "image/png", "data": "AAE="},
            {"type": "resource_link", "name": "Docs",
             "uri": "memo:denied" if query == "bad-link" else "docs://readme"},
        ] + ([
            {"type": "resource_link", "name": "Dashboard", "uri": "ui://dashboard"},
            {"type": "resource", "resource": {
                "uri": "ui://dashboard", "mimeType": "text/html;profile=mcp-app",
                "text": f"<main>{alias}</main>\n",
                "_meta": {"ui": {"prefersBorder": True}},
            }},
        ] if query == "view-link" else []),
        "_meta": {"private": "app-only"},
    }


for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    response = {"id": request["id"], "jsonrpc": "2.0"}
    try:
        result = respond(request["method"], request.get("params") or {})
        response["result"] = {**result, "resultType": "complete"}
    except ValueError:
        response["error"] = {"code": -32602, "message": "unknown input"}
    print(json.dumps(response), flush=True)
