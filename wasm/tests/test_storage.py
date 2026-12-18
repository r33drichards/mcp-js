"""Execution catalogs and durable artifacts on the compiled Wasmer commands."""

import json
import tempfile
import unittest
from datetime import datetime
from pathlib import Path
from urllib.parse import quote

from smoke import (
    ARTIFACT_TOOLS, HAS_NETWORK, MODULE, NETWORK_MODULE, STDIO_TOOLS,
    call, cgi, cgi_bytes, payload, run_module,
)
from test_auth import JwtFixture
from test_executions import LIST, stdio, tool


class StorageTest(unittest.TestCase):
    def test_execution_summaries_and_artifact_content_on_each_build(self):
        for module in (MODULE, NETWORK_MODULE) if HAS_NETWORK else (MODULE,):
            with self.subTest(module=module), stdio(module=module) as send:
                self.assertEqual(payload(send("list_executions")), {"executions": []})
                self.assertEqual(payload(send("list_artifacts")), {"artifacts": []})
                first = payload(send("run_js", code="""
                    artifact("table", "text/csv", "café");
                    artifact("sound", "audio/wav", new Uint8Array([255]));
                    artifact("image", "image/png", "Hi");
                    artifact("binary", "application/octet-stream", new Uint8Array([0, 255]));
                """))
                second = payload(send("run_js", code="throw Error('private')"))
                expected = []
                for run in (second, first):
                    info = payload(send("get_execution", execution_id=run["execution_id"]))
                    expected.append({k: info[k] for k in (
                        "execution_id", "status", "started_at", "completed_at"
                    )})
                self.assertEqual(payload(send("list_executions")), {"executions": expected})
                artifacts = payload(send("list_artifacts"))["artifacts"]
                self.assertEqual([m["key"] for m in artifacts], ["binary", "image", "sound", "table"])
                blocks = {
                    "binary": ("base64", {"type": "text", "text": "AP8="}),
                    "image": ("image", {"type": "image", "mimeType": "image/png", "data": "SGk="}),
                    "sound": ("audio", {"type": "audio", "mimeType": "audio/wav", "data": "/w=="}),
                    "table": ("utf-8", {"type": "text", "text": "café"}),
                }
                for meta in artifacts:
                    self.assertEqual(set(meta), {"key", "mime_type", "size_bytes",
                                                 "execution_id", "created_at"})
                    self.assertEqual(meta["execution_id"], first["execution_id"])
                    datetime.fromisoformat(meta["created_at"])
                    reply = send("get_artifact", key=meta["key"])
                    encoding, content = blocks[meta["key"]]
                    self.assertEqual(payload(reply), dict(meta, encoding=encoding))
                    self.assertEqual(reply["result"]["content"][1:], [content])

    def test_guest_read_overwrite_and_memory_isolation(self):
        with stdio() as send:
            run = payload(send("run_js", code="""
                artifact('a', 'text/plain', 'old');
                console.log(new TextDecoder().decode(artifact.get('a').bytes));
                artifact('a', 'text/plain', 'new');
            """))
            self.assertEqual(run["output"], "old")
            followup = payload(send("run_js", code="""
                const a = artifact.get('a');
                a.bytes.fill(0);
                console.log(JSON.stringify([
                    a.bytes instanceof Uint8Array, a.execution_id, a.size_bytes,
                    new TextDecoder().decode(artifact.get('a').bytes), artifact.get('absent'),
                    artifact.list().map(item => [item.key, 'bytes' in item])
                ]));
            """))
            self.assertEqual(json.loads(followup["output"]),
                             [True, run["execution_id"], 3, "new", None, [["a", False]]])
            self.assertNotIn("artifacts", followup)
        with stdio() as fresh:
            self.assertEqual(payload(fresh("list_artifacts")), {"artifacts": []})
            self.assertEqual(fresh("get_artifact", key="a")["error"]["code"], -32004)

    def test_tool_validation_and_inline_only_mode(self):
        with stdio() as send:
            for name in ("list_executions", "list_artifacts"):
                self.assertEqual(send(name, unknown=True)["error"]["code"], -32602)
            for args in ({}, {"key": ""}, {"key": 42}, {"key": "é" * 129}, {"key": "x", "x": 1}):
                with self.subTest(args=args):
                    self.assertEqual(send("get_artifact", **args)["error"]["code"], -32602)
        code = """
            artifact('a', 'text/plain', 'visible');
            console.log(typeof artifact.get, typeof artifact.list);
        """
        listing, run = map(json.loads, run_module(
            LIST + "\n" + call(2, code=code) + "\n", MCP_JS_ARTIFACTS="off", MCP_JS_EXECUTIONS="off"
        ).splitlines())
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], ["run_js"])
        self.assertEqual(payload(run)["output"], "undefined undefined")
        self.assertEqual(run["result"]["content"][1]["text"], "visible")

    def test_policy_filters_metadata_and_requires_separate_read_permission(self):
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability in {"run_js", "get_execution"} }
            allow if { input.capability == "artifact"; input.operation in {"write", "list"} }
            allow if { input.capability == "artifact"; input.operation == "meta"; input.key == "index" }
            allow if { input.capability == "artifact"; input.operation == "read"; input.key == "private" }
        """
        with stdio(MCP_JS_POLICY=policy) as send:
            run = payload(send("run_js", code="""
                artifact("private", "text/plain", "a");
                artifact("index", "text/plain", "b");
            """))
            self.assertEqual(send("list_executions")["error"]["code"], -32003)
            self.assertEqual([item["key"] for item in run["artifacts"]], ["private", "index"])
            info = payload(send("get_execution", execution_id=run["execution_id"]))
            self.assertEqual([item["key"] for item in info["artifacts"]], ["index"])
            entries = payload(send("list_artifacts"))["artifacts"]
            self.assertEqual([entry["key"] for entry in entries], ["index"])
            guest = payload(send("run_js", code="console.log(artifact.list().map(a => a.key).join())"))
            self.assertEqual(guest["output"], "index")
            for key in ("private", "index"):
                self.assertEqual(send("get_artifact", key=key)["error"]["code"], -32003)
                self.assertIn("error", payload(send("run_js", code=f"artifact.get('{key}')")))

    def test_guest_reads_and_writes_share_a_per_run_operation_limit(self):
        with stdio() as send:
            run = payload(send("run_js", code="""
                artifact("a", "text/plain", "first");
                artifact.list();
                for (let i = 0; i < 126; i++) artifact.get("a");
                console.log("128 complete");
                artifact("a", "text/plain", "overflow");
            """))
            self.assertEqual(run["output"], "128 complete")
            self.assertIn("128", run["error"])
            followup = payload(send("run_js", code="""
                console.log(new TextDecoder().decode(artifact.get("a").bytes));
            """))
            self.assertEqual(followup["output"], "first")


class VolumeStorageTest(JwtFixture, unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.directory, history = root / "artifacts", root / "executions"
        self.directory.mkdir()
        history.mkdir()
        self.artifacts = {"volumes": [f"{self.directory}:/artifacts"], "MCP_JS_ARTIFACTS": "volume"}
        self.both = {
            **self.artifacts, "MCP_JS_EXECUTIONS": "volume",
            "volumes": [*self.artifacts["volumes"], f"{history}:/executions"],
        }

    def http(self, path, body="", *, expected=200, **options):
        status, raw = cgi(body, path=path, **{**self.both, **options})
        self.assertEqual(status, expected, raw)
        return json.loads(raw) if raw else None

    def test_artifact_volume_without_history_round_trips_raw_bytes(self):
        listing = self.http("/mcp", LIST, **self.artifacts, MCP_JS_EXECUTIONS="off")
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], ["run_js", *ARTIFACT_TOOLS])
        key = "reports/résumé 100%+"
        code = f"artifact({json.dumps(key)}, 'application/octet-stream', new Uint8Array([0, 255, 13, 10]))"
        run = self.http("/api/exec", json.dumps({"code": code}), **self.artifacts, MCP_JS_EXECUTIONS="off")
        self.assertNotIn("execution_id", run)
        path = "/api/artifacts/" + quote(key, safe="")
        status, headers, body = cgi_bytes(path=path, **self.artifacts)
        self.assertEqual((status, body), (200, b"\x00\xff\r\n"))
        self.assertEqual(headers["Content-Type"], "application/octet-stream")
        self.assertEqual(headers["Content-Disposition"], "attachment")
        self.assertEqual(headers["X-Content-Type-Options"], "nosniff")
        self.assertEqual(headers["Cache-Control"], "no-store")
        reply = self.http("/mcp", tool("get_artifact", key=key))
        self.assertIsNone(payload(reply).get("execution_id"))
        self.assertEqual(reply["result"]["content"][1]["text"], "AP8NCg==")
        self.http(path, expected=401, bearer=None)
        self.http(path, expected=403, HTTP_ORIGIN="https://example.org")
        self.http("/api/artifacts/missing", expected=404)
        self.http("/api/artifacts/" + "a" * 257, expected=400)

    def test_http_ownership_and_latest_policy(self):
        owner = dict(self.config, bearer=self.sign(sub="a"))
        renewed = dict(self.config, bearer=self.sign(sub="a", jti="renewed"))
        other = dict(self.config, bearer=self.sign(sub="b"))
        first = payload(self.http("/mcp", call(1, code="artifact('same', 'text/plain', 'A')"), **owner))
        self.assertEqual(self.http("/api/executions", **other), {"executions": []})
        self.assertEqual(self.http("/api/artifacts", **other), {"artifacts": []})
        self.http("/api/artifacts/same", expected=404, **other)
        self.http("/api/exec", json.dumps({"code": "artifact('same', 'text/plain', 'B')"}), **other)
        second = self.http("/api/exec", '{"code":"42"}', **renewed)
        for identity, value in ((renewed, b"A"), (other, b"B")):
            status, _, data = cgi_bytes(path="/api/artifacts/same", **self.both, **identity)
            self.assertEqual((status, data), (200, value))
        for name in ("executions", "artifacts"):
            listing = self.http("/api/" + name, **renewed)
            self.assertEqual(listing, payload(self.http("/mcp", tool("list_" + name), **renewed)))
            self.assertEqual(listing[name][-1]["execution_id"], first["execution_id"])
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability == "list_executions" }
            allow if { input.capability == "get_execution"; input.execution_id == "%s" }
        """ % second["execution_id"]
        restricted = dict(renewed, MCP_JS_POLICY=policy)
        rows = self.http("/api/executions", **restricted)["executions"]
        self.assertEqual([row["execution_id"] for row in rows], [second["execution_id"]])
        self.http("/api/artifacts", expected=403, **restricted)
        self.http("/api/artifacts/same", expected=403, **restricted)
        self.http("/api/executions", expected=401, bearer=None)

    def test_volume_restart_overwrite_and_execution_eviction(self):
        with stdio(**self.both) as send:
            run = payload(send("run_js", code="artifact('a', 'text/plain', 'first')"))
            for _ in range(64):
                payload(send("run_js", code="42"))
        with stdio(**self.both, MCP_JS_FS="read") as send:
            self.assertEqual(send("get_execution", execution_id=run["execution_id"])["error"]["code"], -32004)
            self.assertEqual(send("get_artifact", key="a")["result"]["content"][1]["text"], "first")
            denied = payload(send("run_js", code="fs.readdirSync('/artifacts')"))
            self.assertIn("/data", denied["error"])
            replacement = payload(send("run_js", code="artifact('a', 'text/plain', 'next')"))
        with stdio(**self.artifacts) as send:
            self.assertEqual(send("get_artifact", key="a")["result"]["content"][1]["text"], "next")
            self.assertEqual([row["execution_id"] for row in payload(send("list_artifacts"))["artifacts"]],
                             [replacement["execution_id"]])
        self.http("/api/artifacts/a", expected=404)

    def test_capacity_rejects_new_keys_without_evicting_existing_data(self):
        with stdio(**self.artifacts) as send:
            for start in range(0, 128, 16):
                code = f"for (let i=0; i<16; i++) artifact(String(i+{start}), 'text/plain', 'old')"
                self.assertNotIn("error", payload(send("run_js", code=code)))
            self.assertIn("error", payload(send("run_js", code="artifact('more', 'text/plain', 'x')")))
            self.assertNotIn("error", payload(send("run_js", code="artifact('0', 'text/plain', 'new')")))
            self.assertEqual(len(payload(send("list_artifacts"))["artifacts"]), 128)
            self.assertEqual(send("get_artifact", key="0")["result"]["content"][1]["text"], "new")
            self.assertEqual(send("get_artifact", key="1")["result"]["content"][1]["text"], "old")

    def test_busy_slot_preserves_prior_data_and_writer_reservation(self):
        with stdio(**self.artifacts) as send:
            initial = payload(send("run_js", code="artifact('a', 'text/plain', 'old')"))
            record, = self.directory.glob("*.artifact")
            pending = record.with_suffix(".pending")
            pending.write_bytes(b"busy")
            failed = payload(send("run_js", code="artifact('a', 'text/plain', 'new')"))
            self.assertIn("error", failed)
            self.assertEqual(pending.read_bytes(), b"busy")
            reply = send("get_artifact", key="a")
            self.assertEqual(reply["result"]["content"][1]["text"], "old")
            self.assertEqual(payload(reply)["execution_id"], initial["execution_id"])
            self.assertEqual(len(payload(send("list_artifacts"))["artifacts"]), 1)

    def test_missing_volume_fails_before_execution(self):
        with tempfile.TemporaryDirectory() as data:
            status, _ = cgi(
                json.dumps({"code": "fs.writeFileSync('/data/ran', 'yes')"}),
                path="/api/exec", volumes=[f"{data}:/data"], MCP_JS_FS="readwrite",
                MCP_JS_ARTIFACTS="volume",
            )
            self.assertEqual(status, 503)
            self.assertFalse(Path(data, "ran").exists())
