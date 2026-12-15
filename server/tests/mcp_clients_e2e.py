# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "fastmcp-slim[client]==4.2.9",
#   "fastmcp-events==4.2.9",
#   "fastmcp-tasks==4.2.9",
#   "mcp==2.3.0",
# ]
# ///
"""Exercise the installed MCP clients against a real mcp-js subprocess."""

import asyncio
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

from fastmcp import Client
from fastmcp.client.transports import StdioTransport
from fastmcp.skills import SkillsClientExtension
from fastmcp_events import EventsClientExtension
from mcp import MCPError
from mcp_types import PromptReference

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
ROOT = HERE.parents[1]
BINARY = Path(os.environ.get("SERVER_BIN", ROOT / "target/debug/server")).resolve()
CLI = HERE / "mcp_clients/node_modules/.bin"

# Keep service permissions separate from the per-request proxy hook. Both
# content sources deliberately advertise the same names and a denied resource.
SERVICE = (
    (ROOT / "policies/service.rego").read_text()
    + """
allow if {
    input.caller == "service"
    input.metadata.server in {"east", "west", "tools", "jobs"}
    input.operation in {"mcp.connect", "mcp.discover", "mcp.send", "mcp.receive",
                        "mcp.proxy", "mcp.call", "mcp.stub"}
}
allow if {
    input.caller == "service"
    input.operation == "mcp.listStubs"
}
"""
)
PROXY = """inline:js:function pre(i) {
    return {allow: i.uri !== "memo:denied" && i.arguments?.query !== "veto"}
}"""


class ClientTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="mcp-clients-")))
        self.env = {"HOME": str(self.root), "PATH": os.environ["PATH"]}

    def args(self, *, jobs=False, host_dir=None):
        def source(alias, script, *args):
            return {
                "name": alias,
                "transport": "stdio",
                "command": sys.executable,
                "args": [str(FIXTURES / script), *args, str(self.root / alias)],
            }

        if jobs:
            sources = [source("jobs", "proxy_extensions.py")]
        else:
            sources = [source(alias, "mcp_proxy.py", alias) for alias in ("east", "west")]
            sources.append(source("tools", "direct_tools.py", "tools"))
        tools = """inline:js:function pre(i) {
                    return {allow: i.tool === "search" || i.tool === "finish"}
                }"""
        policies = {
            "service": {"policies": [{"url": "inline:rego:" + SERVICE}]},
            "mcp_proxy": {"pre": [{"url": PROXY}]},
            "mcp_tools": {"pre": [{"url": tools}]},
        }
        settings = {"mcp_servers": sources, "policies": policies}
        if host_dir is not None:
            settings["skills"] = {"host_dir": str(host_dir)}
            policies["service"]["policies"][0]["url"] += f"""
allow if {{
    input.caller == "service"
    input.operation in {{"skills.readdir", "skills.read"}}
    startswith(input.metadata.path, {json.dumps(str(self.root) + "/")})
}}
"""
            local = """inline:rego:package mcp.skills
default allow = false
allow if {
    input.principal.transport == "stdio"
    input.source == "host"
    input.operation in {"discover", "read"}
    input.uri != "skill://host/private/SKILL.md"
}
"""
            policies["skills"] = {"policies": [{"url": local}]}
        config = self.root / "config.json"
        config.write_text(json.dumps(settings))
        return [
            "--config",
            str(config),
            "--heap-store",
            "none",
            "--session-db-path",
            str(self.root / "sessions"),
        ]

    def journal(self, alias):
        return [json.loads(line) for line in (self.root / alias).read_text().splitlines()]

    def stdio(self, **kwargs):
        return StdioTransport(
            str(BINARY),
            self.args(**kwargs),
            env=self.env,
            cwd=str(self.root),
            keep_alive=False,
            log_file=self.root / "server.log",
        )

    def http(self):
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        log = self.enterContext((self.root / "server.log").open("wb"))
        server = subprocess.Popen(
            [BINARY, *self.args(), "--bind-host", "127.0.0.1", "--http-port", str(port)],
            cwd=self.root,
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=log,
        )
        self.addCleanup(self.stop, server)
        deadline = time.monotonic() + 30
        while server.poll() is None and time.monotonic() < deadline:
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    return f"http://127.0.0.1:{port}/mcp"
            except OSError:
                time.sleep(0.05)
        self.fail("HTTP startup failed\n" + (self.root / "server.log").read_text()[-2000:])

    @staticmethod
    def stop(server):
        server.terminate()
        try:
            server.wait(timeout=5)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()

    def cli(self, name, *args, status=0):
        result = subprocess.run(
            [CLI / name, *args],
            env=self.env,
            cwd=self.root,
            text=True,
            capture_output=True,
            check=False,  # Some cases assert a client error and its JSON payload.
            timeout=30,
        )
        self.assertEqual(result.returncode, status, result.stderr + result.stdout)
        return json.loads(result.stdout)

    async def round_trip(self, transport):
        async with (
            asyncio.timeout(60),
            Client(
                transport,
                mode="auto",
                extensions=[SkillsClientExtension()],
                timeout=10,
                init_timeout=30,
            ) as client,
        ):
            self.assertEqual(client.protocol_version, "2026-07-28")
            # Start with an opaque URI before discovery of any resource names.
            (memo,) = await client.read_resource("west+memo:insights")
            self.assertEqual((str(memo.uri), memo.text), ("west+memo:insights", "west"))
            resources = {str(r.uri) for r in await client.list_resources()}
            self.assertIn("docs://readme", resources)
            for alias in ("east", "west"):
                uri = f"{alias}+docs://readme"
                self.assertIn(uri, resources)
                self.assertIn(f"{alias}+memo:insights", resources)
                self.assertNotIn(f"{alias}+memo:denied", resources)
                (doc,) = await client.read_resource(uri)
                self.assertEqual(doc.text, alias)
            with self.assertRaises(MCPError) as refused:
                await client.read_resource("east+memo:denied")
            self.assertEqual(refused.exception.error.code, -32001)
            templates = {t.uri_template for t in await client.list_resource_templates()}
            self.assertIn("east+wiki://pages/{id}{?lang}", templates)
            uri = "east+wiki://pages/a%2Fb?lang=en%20GB"
            page, image = await client.read_resource(uri)
            self.assertEqual(str(page.uri), uri)
            self.assertEqual((str(image.uri), image.blob), ("east+memo:binary", "AP8="))

            prompts = {p.name for p in await client.list_prompts()}
            self.assertTrue({"east__review", "west__review", "west__next"} <= prompts)
            prompt = await client.get_prompt("west__review", {"repo": "mcp-js"})
            link, embedded = prompt.messages
            self.assertEqual(str(link.content.uri), "west+docs://readme")
            self.assertEqual(str(embedded.content.resource.uri), "west+memo:insights")
            result = await client.complete(
                PromptReference(name="west__review"),
                {"name": "branch", "value": "m"},
                {"repo": "mcp-js"},
            )
            self.assertEqual(result.values, ["west-main", "west-more"])

            tools = {tool.name for tool in await client.list_tools()}
            self.assertTrue({"tools__search", "runjs__tools__search"} <= tools)
            self.assertNotIn("tools__view", tools)
            search = await client.call_tool("tools__search", {"query": "from FastMCP"})
            self.assertEqual(search.structured_content, {"source": "tools"})
            self.assertEqual(search.content[0].text, "from FastMCP")
            link = search.content[2].uri
            self.assertEqual(str(link), "tools+docs://readme")
            (linked,) = await client.read_resource(link)
            self.assertEqual(linked.text, "tools")

            entries = {s.uri: s for s in await client.list_skills()}
            for alias in ("east", "west"):
                uri = f"skill://{alias}/review/SKILL.md"
                self.assertEqual(await client.get_skill(uri), entries[uri])
                # FastMCP verifies the frontmatter, file sizes and digests.
                skill = await client.read_skill(uri)
                self.assertIn(alias.encode(), skill.files["references/checklist.md"])

        # Check what actually reached each source after the client translated
        # its typed models and the proxy removed the source qualifiers.
        for alias in ("east", "west"):
            requests = self.journal(alias)
            reads = [r["params"]["uri"] for r in requests if r["method"] == "resources/read"]
            self.assertNotIn("memo:denied", reads)
            self.assertIn("skill://review/references/checklist.md", reads)
            prompts = [r["params"]["name"] for r in requests if r["method"] == "prompts/get"]
            self.assertEqual(prompts, ["review"] if alias == "west" else [])

    def test_fastmcp_stdio(self):
        asyncio.run(self.round_trip(self.stdio()))

    def test_fastmcp_streamable_http(self):
        asyncio.run(self.round_trip(self.http()))

    def test_fastmcp_local_and_proxied_skills(self):
        # Cross the host's 32-item page boundary and both remote cursors.
        host = self.root / "skills"
        names = ["review", *(f"guide-{i}" for i in range(32))]
        for name in [*names, "private"]:
            directory = host / name
            directory.mkdir(parents=True)
            (directory / "SKILL.md").write_text(
                f"---\nname: {name}\ndescription: Local guide\n---\nRead the guide.\n"
            )
        references = host / "review/references"
        references.mkdir()
        (references / "checklist.md").write_text("Checklist for host\n")

        async def run():
            async with (
                asyncio.timeout(60),
                Client(
                    self.stdio(host_dir=host),
                    extensions=[SkillsClientExtension()],
                    timeout=15,
                    init_timeout=30,
                ) as client,
            ):
                local = {f"skill://host/{name}/SKILL.md" for name in names}
                remote = {
                    f"skill://{alias}/{name}/SKILL.md"
                    for alias in ("east", "west")
                    for name in ("review", "dynamic")
                }
                listed = await client.list_skills()
                self.assertCountEqual([s.uri for s in listed], local | remote)
                resources = [str(r.uri) for r in await client.list_resources()]
                self.assertEqual(len(resources), len(set(resources)))
                self.assertTrue(local | {"docs://readme", "east+memo:insights"} <= set(resources))
                denied = "skill://host/private/SKILL.md"
                self.assertNotIn(denied, resources)
                with self.assertRaises(MCPError) as refused:
                    await client.read_resource(denied)
                self.assertEqual(refused.exception.error.code, -32602)

                # Each namespace has a review skill with a distinct checklist.
                for alias in ("host", "east", "west"):
                    uri = f"skill://{alias}/review/SKILL.md"
                    self.assertIn(await client.get_skill(uri), listed)
                    skill = await client.read_skill(uri)
                    self.assertIn(alias.encode(), skill.files["references/checklist.md"])

        asyncio.run(run())
        for alias in ("east", "west"):
            requests = self.journal(alias)
            self.assertEqual(sum(r["method"] == "skills/list" for r in requests), 2)
            reads = [r["params"]["uri"] for r in requests if r["method"] == "resources/read"]
            self.assertCountEqual(
                reads, ["skill://review/SKILL.md", "skill://review/references/checklist.md"]
            )

    def test_fastmcp_tasks_and_events(self):
        from fixtures.proxy_extensions import check_extensions

        async def run():
            async with (
                asyncio.timeout(60),
                Client(
                    self.stdio(jobs=True),
                    extensions=[EventsClientExtension()],
                    timeout=15,
                    init_timeout=30,
                ) as client,
            ):
                await check_extensions(client)

        asyncio.run(run())
        self.assertEqual(self.journal("jobs"), [{"number": 42}])

    def test_inspector_verifies_both_manifests(self):
        url = self.http()
        for alias in ("east", "west"):
            with self.subTest(alias=alias):
                root = f"skill://{alias}/review/"
                report = self.cli(
                    "mcp-inspector",
                    "--cli",
                    "--quiet",
                    "--stored-auth-only",
                    "--protocol-era",
                    "modern",
                    "--transport",
                    "http",
                    "--server-url",
                    url,
                    "--method",
                    "skills/get",
                    "--uri",
                    root + "SKILL.md",
                    "--verify",
                )
                self.assertTrue(report["ok"], report)
                self.assertEqual(
                    {f["uri"]: f["status"] for f in report["files"]},
                    {
                        root + "SKILL.md": "verified",
                        root + "references/checklist.md": "verified",
                    },
                )

    def test_inspector_legacy_stdio(self):
        prompt = self.cli(
            "mcp-inspector",
            "--cli",
            "--quiet",
            "--stored-auth-only",
            "--protocol-era",
            "legacy",
            "--method",
            "prompts/get",
            "--prompt-name",
            "east__review",
            "--prompt-args",
            "repo=mcp-js",
            "--",
            BINARY,
            *self.args(),
        )
        self.assertEqual(prompt["messages"][0]["content"]["uri"], "east+docs://readme")
        requests = [r["params"] for r in self.journal("east") if r["method"] == "prompts/get"]
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["arguments"], {"repo": "mcp-js"})

    def test_mcporter_tools(self):
        config = self.root / "mcporter.json"
        config.write_text(
            json.dumps(
                {
                    "imports": [],
                    "mcpServers": {
                        "proxy": {"url": self.http(), "protocolVersion": "2026-07-28"},
                    },
                }
            )
        )
        args = ("mcporter", "--config", config)
        catalog = self.cli(
            *args, "list", "proxy", "--json", "--schema", "--exit-code", "--no-oauth"
        )
        names = [tool["name"] for tool in catalog["tools"]]
        self.assertIn("tools__search", names)
        self.assertIn("runjs__tools__search", names)
        self.assertEqual(len(names), len(set(names)))
        for prefix in ("tools__", "runjs__tools__"):
            for unavailable in ("view", "broken", "duplicate"):
                self.assertNotIn(prefix + unavailable, names)

        def call(query, status):
            return self.cli(
                *args,
                "call",
                "proxy.tools__search",
                "--args",
                json.dumps({"query": query}),
                "--output",
                "json",
                "--no-oauth",
                status=status,
            )

        self.assertEqual(call("hello", 0), {"source": "tools"})
        error = call("error", 1)
        self.assertTrue(error["isError"])
        self.assertEqual(error["content"][0]["text"], "bad input")
        self.assertEqual(call("veto", 1)["error"], "MCP proxy access denied")
        self.assertEqual(call(25, 1)["error"], "Invalid MCP proxy request")
        self.assertEqual(
            [(c["name"], c["arguments"]) for c in self.journal("tools")],
            [("search", {"query": "hello"}), ("search", {"query": "error"})],
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
