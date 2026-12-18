#!/usr/bin/env python3
"""Serve a built MkDocs site and verify key pages render in headless Chrome."""

from __future__ import annotations

import argparse
import http.server
import os
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from html.parser import HTMLParser
from pathlib import Path


class PageText(HTMLParser):
    """Collect text across syntax-highlighting spans, excluding script/style data."""

    def __init__(self) -> None:
        super().__init__()
        self.parts: list[str] = []
        self.hidden = 0

    def handle_starttag(self, tag: str, attrs) -> None:
        if tag in {"script", "style"}:
            self.hidden += 1

    def handle_endtag(self, tag: str) -> None:
        if tag in {"script", "style"}:
            self.hidden -= 1

    def handle_data(self, data: str) -> None:
        if not self.hidden:
            self.parts.append(data)


class ReusableTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    # Serve requests concurrently: Chrome fetches page resources in parallel,
    # and a single-threaded server deadlocks the page load (and therefore
    # --dump-dom under --virtual-time-budget) when one large response — e.g.
    # the landing-page video — occupies the only server thread.
    allow_reuse_address = True
    daemon_threads = True


def find_chrome(explicit: str | None) -> str:
    candidates = [explicit, os.environ.get("CHROME_BIN"), "google-chrome", "chromium", "chromium-browser"]
    for candidate in candidates:
        if not candidate:
            continue
        resolved = shutil.which(candidate) if os.path.sep not in candidate else candidate
        if resolved and Path(resolved).exists():
            return resolved
    raise SystemExit("Could not find a Chrome/Chromium binary. Set --chrome or CHROME_BIN.")


def wait_for_server(port: int, timeout: float = 10.0) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            subprocess.run(
                ["curl", "-sf", f"http://127.0.0.1:{port}/"],
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            return
        except subprocess.CalledProcessError:
            time.sleep(0.2)
    raise SystemExit(f"Docs server on port {port} did not become ready in time.")


def dump_dom(chrome: str, url: str, profile_dir: Path) -> str:
    command = [
        chrome,
        "--headless",
        "--disable-gpu",
        "--disable-dev-shm-usage",
        "--no-sandbox",
        f"--user-data-dir={profile_dir}",
        "--virtual-time-budget=5000",
        "--dump-dom",
        url,
    ]
    result = subprocess.run(
        command,
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    return result.stdout


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("site_dir", help="Path to the built MkDocs site directory")
    parser.add_argument("--chrome", help="Path to the Chrome/Chromium binary")
    args = parser.parse_args()

    site_dir = Path(args.site_dir).resolve()
    if not site_dir.is_dir():
        raise SystemExit(f"Site directory does not exist: {site_dir}")

    chrome = find_chrome(args.chrome)

    checks = [
        ("/", ["mcp-v8", "Install", "Releases", "https://github.com/r33drichards/mcp-js/releases"]),
        ("/install/overview/", ["Install", "mcp-js-wasix", "WebAssembly server"]),
        ("/install/embedded-libraries/", ["mcp-js-node", "mcp_js", "libmcp_v8_uniffi.a", "Explanation"]),
        ("/tutorials/node-package/", ["wiki_search", "v8SandboxEnabled"]),
        ("/tutorials/python-sdk/", ["v8_sandbox_enabled", "Total: 42"]),
        (
            "/tutorials/wasm-server/",
            ["mcp-js-wasix.zip.sha256", "east__search", "Tea 12", "mcp.callTool", "list_executions", "get_execution_output", "completed 42"],
        ),
        (
            "/how-to/wasm-server/",
            ["wasmer deploy", "MCP_JS_TOKEN", "/api/exec", "MCP_JS_EXECUTIONS", "MCP_JS_ARTIFACTS",
             "get_artifact", "list_artifacts", "MCP_JS_INIT_SCRIPT", "MCP_JS_PRE_RUN_SCRIPT"],
        ),
        ("/how-to/wasix-mcp/", ["MCP_JS_SERVERS", "mcp_proxy", "input.arguments.q"]),
        ("/how-to/wasix-network/", ["MCP_JS_IMPORTS", "Remote module origin denied"]),
        ("/concepts/wasm-server/", ["QuickJS", "16 exchanges", "notifications/initialized", "What an artifact key keeps"]),
        (
            "/reference/wasm-server/",
            ["MCP_JS_JWKS", "mcp_call_tool", "McpToolError", "/api/executions/", "/api/artifacts/",
             "artifact.get(key)", "URLPattern", "crypto.subtle", "node:stream/consumers"],
        ),
        ("/tutorials/static-uniffi/", ["serverFFI.modulemap", "swiftc", "libmcp_v8_uniffi.a"]),
        ("/reference/embedded-runtime/", ["1 MiB transfer", "glibc", "musl", "ArrayBuffer", "Peak RSS"]),
        (
            "/install/github-release-packages/",
            ["mcp-js-wasi.zip.sha256", "mcp-js-wasix.zip.sha256", "npm install", "linux-x64-musl.tar.gz", "mcp-js-client"],
        ),
        (
            "/tutorials/first-skill/",
            [
                "install.sh",
                "--skills-config",
                '"mcp-v8", "--config"',
                "javascript-workflow",
                "skills/list",
                "hashlib.sha256",
            ],
        ),
        ("/how-to/skills/", ["register_skill", "edit_skill", "expectedRevision"]),
        ("/concepts/skills/", ["skill://agent/notebook", "weekly", "reflog"]),
        ("/reference/skills/", ["directoryRead", "skills/get", "16 MiB"]),
        ("/how-to/metadata-backends/", ["SQLite", "DynamoDB", "400 KiB"]),
        ("/how-to/native-javascript-sdk/", ["ToolRuntimeBuilder", "engine.dispose", "glibc 2.39"]),
        ("/how-to/development-validation/", ["Crane", "fs-grep.mjs"]),
        ("/concepts/runtime-storage/", ["runtime_refs:v1:", "unknown", "S3"]),
        ("/reference/release-upgrade/", ["152.2.0", "348"]),
        ("/reference/scheduler-http-status/", ["merged into", "production-readiness"]),
        ("/reference/http-api/", ["HTTP API"]),
        ("/reference/mcp-tools/", ["MCP Tools"]),
        ("/tutorials/lambda-dynamodb/", ["Deploy mcp-js on Lambda", "Prove recovery", "wait: true"]),
    ]

    handler = lambda *a, **kw: http.server.SimpleHTTPRequestHandler(*a, directory=str(site_dir), **kw)
    with ReusableTCPServer(("127.0.0.1", 8000), handler) as httpd, tempfile.TemporaryDirectory() as tmpdir:
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        wait_for_server(8000)

        failures: list[str] = []
        for index, (path, expected_strings) in enumerate(checks):
            print(f"Checking {path}", flush=True)
            profile_dir = Path(tmpdir) / f"chromium-profile-{index}"
            profile_dir.mkdir()
            dom = dump_dom(chrome, f"http://127.0.0.1:8000{path}", profile_dir)
            page_text = PageText()
            page_text.feed(dom)
            text = "".join(page_text.parts)
            for expected in expected_strings:
                # Keep raw HTML checks for link targets, while also accepting
                # text split across markup (e.g. highlighted engine.dispose).
                if expected not in dom and expected not in text:
                    failures.append(f"{path}: missing {expected!r}")

        httpd.shutdown()
        thread.join(timeout=5)

    if failures:
        for failure in failures:
            print(failure, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
