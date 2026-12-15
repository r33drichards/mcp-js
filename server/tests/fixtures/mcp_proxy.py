"""Recording MCP source. Run with ALIAS JOURNAL [--http] on loopback or stdio."""

import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import sys

alias = sys.argv[1]
journal = Path(sys.argv[2])
version = "2026-07-28"
entry = "skill://review/SKILL.md"
checklist = "skill://review/references/checklist.md"
files = {
    entry: "---\nname: review\ndescription: Review changes\n---\nRead the checklist.\n",
    checklist: f"# Checklist for {alias}\n- Check documentation.\n",
}
cursor = "" if alias == "east" else "opaque-west"


def skill(uri):
    name = uri.split("/")[-2]
    manifest = "dynamic"
    if uri == entry:
        manifest = [
            {"uri": path, "digest": "sha256:" + hashlib.sha256(body.encode()).hexdigest(),
             "size": len(body.encode())}
            for path, body in files.items()
        ]
    elif name == "broken":
        manifest = []  # missing SKILL.md
    return {"uri": uri, "frontmatter": {"name": name, "description": "Review changes"},
            "resources": manifest}


def catalog(method, page_two):
    if method == "resources/list":
        if page_two:
            return {"resources": [{"name": "Memo", "uri": "memo:insights"}]}
        return {"resources": [
            {"name": "README", "uri": "docs://readme", "mimeType": "text/plain",
             "size": len(alias), "annotations": {"priority": 0.8}},
            {"name": "Denied", "uri": "memo:denied"},
        ]}
    if method == "resources/templates/list":
        template = "file:///{path}" if page_two else "wiki://pages/{id}{?lang}"
        return {"resourceTemplates": [{"name": "Page", "uriTemplate": template}]}
    if method == "skills/list":
        return {"skills": [skill("skill://dynamic/SKILL.md" if page_two else entry)]}
    if method == "prompts/list":
        return {"prompts": [{"name": "next" if page_two else "review",
                             "arguments": [{"name": "repo"}, {"name": "branch"}]}]}
    raise KeyError(method)


def interactive(params):
    if "requestState" in params:
        if params["requestState"] != "source-state/one" or "inputResponses" in params:
            raise ValueError("expected only source state")
        return {"contents": [{"uri": params["uri"], "text": "resumed"}]}
    if "inputResponses" in params:
        answers = params["inputResponses"]
        if answers != {"choice": {"action": "accept", "content": {"language": "en"}},
                       "open": {"action": "decline"}}:
            raise ValueError("invalid form answers")
        return {"resultType": "input_required", "requestState": "source-state/one"}
    # The first round deliberately omits source requestState.
    return {"resultType": "input_required", "inputRequests": {
        "choice": {"method": "elicitation/create", "params": {
            "mode": "form", "message": "Choose a language",
            "requestedSchema": {"type": "object", "required": ["language"],
                                "properties": {"language": {"type": "string"}}},
        }},
        "open": {"method": "elicitation/create", "params": {
            "mode": "url", "url": "https://fixture.example/confirm",
            "message": "Confirm", "elicitationId": "page",
        }},
    }}


def compatibility(params):
    uri = params["uri"]
    if "inputResponses" in params and uri != "memo:sample-twice":
        return {"contents": [{"uri": uri, "text": "complete"}]}
    sample = {
        "messages": [{"role": "user", "content": {"type": "text", "text": "Hello"}}],
        "maxTokens": 2049 if uri == "memo:sample-oversized" else 100,
        "modelPreferences": {"hints": [{"name": "model-a"}]},
    }
    if uri == "memo:sample-context":
        sample["includeContext"] = "allServers"
    requests = {"draft": {"method": "sampling/createMessage", "params": sample}}
    if uri == "memo:sample":
        requests["paths"] = {"method": "roots/list"}
    return {"resultType": "input_required", "inputRequests": requests}


def result(method, params):
    # No tools capability. Any tools/list is a bug, even if the caller recovers.
    if method == "server/discover":
        if alias == "legacy":
            raise KeyError(method)
        return {
            "supportedVersions": [version],
            "capabilities": {
                "resources": {}, "prompts": {}, "completions": {},
                "extensions": {
                    "io.modelcontextprotocol/skills": {"directoryRead": alias == "east"},
                    "example.com/private": {},
                },
            },
            "instructions": "Remote instructions",
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": alias, "version": "1"}},
        }
    if method == "initialize":
        return {"protocolVersion": "2025-11-25", "capabilities": {"resources": {}},
                "serverInfo": {"name": alias, "version": "1"}}
    if method == "ping":
        return {}
    if method.endswith("/list"):
        if "cursor" in params and params["cursor"] != cursor:
            raise ValueError("wrong cursor")
        page = catalog(method, "cursor" in params)
        if "cursor" not in params:
            page["nextCursor"] = cursor
        return page
    if method == "resources/directory/read":
        if params["uri"] != "skill://review/references":
            raise ValueError("bad directory")
        if "cursor" in params:
            if params["cursor"] != "more-children":
                raise ValueError("bad directory cursor")
            return {"resources": [
                {"name": "private.md", "uri": "skill://review/references/private.md"},
                {"name": "index.md", "uri": "skill://review/references/index.md"},
            ]}
        return {"nextCursor": "more-children", "resources": [
            {"name": "checklist.md", "uri": checklist},
            {"name": "not-child", "uri": "skill://review/references/nested/doc.md"},
        ]}
    if method == "resources/read":
        uri = params["uri"]
        if uri == "memo:missing":
            raise ValueError("missing resource")
        if uri == "memo:choose":
            return interactive(params)
        if uri.startswith("memo:sample"):
            return compatibility(params)
        if uri == "memo:interactive":
            return {"resultType": "input_required", "requestState": "private"}
        contents = [{"uri": uri, "text": files.get(uri, alias), "mimeType": "text/plain"}]
        if uri.startswith("wiki:"):
            contents.append({"uri": "memo:binary", "blob": "AP8=", "mimeType": "image/png"})
        if uri == "memo:mixed":
            contents.append({"uri": "memo:denied", "text": "hidden"})
        return {"contents": contents}
    if method == "skills/get":
        return {"skill": skill(params["uri"])}
    if method == "prompts/get":
        uri = "memo:denied" if params["name"] == "unsafe" else "memo:insights"
        return {"description": alias, "messages": [
            {"role": "user", "content": {"type": "resource_link", "name": "README",
                                         "uri": "docs://readme"}},
            {"role": "assistant", "content": {"type": "resource",
                                              "resource": {"uri": uri, "text": alias}}},
        ]}
    if method == "completion/complete":
        return {"completion": {"values": [alias + "-main", alias + "-more"],
                               "total": 3, "hasMore": True}}
    raise KeyError(method)


def handle(request, headers=None):
    method = request["method"]
    params = request.get("params") or {}
    record = {"method": method, "params": params, "id": request.get("id")}
    if headers:
        record.update(http_method=headers.get("Mcp-Method"), http_name=headers.get("Mcp-Name"),
                      version=headers.get("MCP-Protocol-Version"), auth="Authorization" in headers)
    with journal.open("a", encoding="utf-8") as log:
        print(json.dumps(record), file=log)
    if params.get("uri") == "memo:progress":
        token = params["_meta"]["progressToken"]
        # The second update is a regression and must never be forwarded.
        for value in (2, 1):
            print(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress",
                              "params": {"progressToken": token, "progress": value,
                                         "message": "Reading", "total": 3}}), flush=True)
    if "id" not in request or params.get("uri") == "memo:hold":
        return None
    reply = {"jsonrpc": "2.0", "id": request["id"]}
    try:
        body = result(method, params)
        if alias != "legacy":
            body.setdefault("resultType", "complete")
            if method not in ("prompts/get", "completion/complete") and body["resultType"] == "complete":
                body.update(ttlMs=60000, cacheScope="public")
        reply["result"] = body
    except KeyError:
        reply["error"] = {"code": -32601, "message": "unknown method"}
    except ValueError as error:
        reply["error"] = {"code": -32602, "message": str(error)}
    return reply


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        response = handle(request, self.headers)
        body = json.dumps(response).encode() if response else b""
        self.send_response(200 if response else 202)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


if "--http" in sys.argv:
    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        print(server.server_port, flush=True)
        server.serve_forever()
else:
    # Guarantee that the sibling read completes only after the held read
    # reached this source. Either request may arrive first.
    sibling = None
    held = False
    for line in sys.stdin:
        request = json.loads(line)
        uri = (request.get("params") or {}).get("uri")
        response = handle(request)
        if uri == "memo:hold":
            held = True
            response = sibling
        if uri == "memo:sibling" and not held:
            sibling = response
            continue
        if response:
            print(json.dumps(response), flush=True)
