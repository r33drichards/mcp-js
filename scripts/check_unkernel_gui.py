"""Check the screenshot that the tutorial delivers to an MCP client."""

import base64
import json
from pathlib import Path
import struct
import sys
from urllib.request import Request, urlopen


def post(endpoint, headers, method, params=None, request_id=None):
    message = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        message["params"] = params
    if request_id is not None:
        message["id"] = request_id

    request = Request(endpoint, data=json.dumps(message).encode(), headers=headers)
    with urlopen(request, timeout=15) as response:
        if request_id is None:
            return response.headers, None
        if response.headers.get_content_type() == "text/event-stream":
            for line in response:
                if line.startswith(b"data:") and line[5:].strip():
                    reply = json.loads(line[5:])
                    if reply.get("id") == request_id:
                        return response.headers, reply["result"]
            raise AssertionError(f"No MCP response for {method}")
        return response.headers, json.load(response)["result"]


def check_screenshot(api, execution_id, downloaded_png):
    endpoint = api.removesuffix("/api") + "/mcp"
    headers = {
        "Accept": "application/json, text/event-stream",
        "Content-Type": "application/json",
    }
    initial_headers, server = post(
        endpoint,
        headers,
        "initialize",
        {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "unkernel-guide", "version": "1.0"},
        },
        request_id=1,
    )
    headers["MCP-Protocol-Version"] = server["protocolVersion"]
    if session_id := initial_headers.get("Mcp-Session-Id"):
        headers["Mcp-Session-Id"] = session_id
    post(endpoint, headers, "notifications/initialized")

    _, listed = post(
        endpoint, headers, "tools/call", {"name": "list_artifacts", "arguments": {}}, request_id=2
    )
    assert not listed.get("isError"), listed
    metadata = json.loads(listed["content"][0]["text"])["artifacts"]
    assert any(
        item["key"] == "guest-screen"
        and item["execution_id"] == execution_id
        and item["mime_type"] == "image/png"
        for item in metadata
    ), metadata

    _, result = post(
        endpoint,
        headers,
        "tools/call",
        {"name": "get_artifact", "arguments": {"key": "guest-screen"}},
        request_id=3,
    )
    images = [block for block in result["content"] if block["type"] == "image"]
    assert not result.get("isError") and len(images) == 1, "Expected one MCP image"
    assert images[0]["mimeType"] == "image/png"
    png = base64.b64decode(images[0]["data"], validate=True)
    assert png == Path(downloaded_png).read_bytes(), "MCP and REST returned different screenshots"
    assert png.startswith(b"\x89PNG\r\n\x1a\n") and png[12:16] == b"IHDR"
    assert struct.unpack(">II", png[16:24]) == (640, 480), "Unexpected screenshot size"
    print("Guest screenshot returned as a 640x480 PNG in an MCP image content block")


if __name__ == "__main__":
    check_screenshot(*sys.argv[1:])
