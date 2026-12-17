"""Execution lookup by ID against the compiled Wasm packages."""

import json
import select
import subprocess
import tempfile
import unittest
from contextlib import contextmanager
from datetime import datetime
from pathlib import Path
from uuid import uuid4

from smoke import (
    ARTIFACT_TOOLS, HAS_NETWORK, HISTORY_TOOLS, MODULE, NETWORK_MODULE, TOKEN,
    call, cgi, module_command, payload, request, run_module,
)
from test_auth import ISSUER, JwtFixture


STATUS = "get_execution"
OUTPUT = "get_execution_output"
LIST = request(1, "tools/list", {})


def tool(name, **arguments):
    return request(1, "tools/call", {"name": name, "arguments": arguments})


@contextmanager
def stdio(**options):
    """Keep stdin open so calls can use the IDs issued by this process."""
    with subprocess.Popen(module_command(**options), stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, encoding="utf-8") as process:
        def send(name, **arguments):
            print(tool(name, **arguments), file=process.stdin, flush=True)
            if not select.select([process.stdout], [], [], 30)[0]:
                process.kill()
                raise TimeoutError(name)
            return json.loads(process.stdout.readline())

        yield send


class ExecutionTest(unittest.TestCase):
    def test_status_and_paging_on_each_build(self):
        for module in (MODULE, NETWORK_MODULE) if HAS_NETWORK else (MODULE,):
            with self.subTest(module=module), stdio(module=module) as send:
                reply = send("run_js", code="""
                    globalThis.secret = 42;
                    console.log("café");
                    console.log("🫖");
                    console.log("end");
                    artifact("table", "text/plain", "private payload");
                """)
                run = payload(reply)
                self.assertEqual(run["output"], "café\n🫖\nend")
                self.assertEqual(reply["result"]["content"][1]["text"], "private payload")
                execution = {"execution_id": run["execution_id"]}
                other = payload(send("run_js", code="console.log(typeof secret)"))
                self.assertNotEqual(run["execution_id"], other["execution_id"])
                self.assertEqual(other["output"], "undefined")

                info = payload(send(STATUS, **execution))
                self.assertEqual(info["execution_id"], run["execution_id"])
                self.assertEqual(info["status"], "completed")
                self.assertIsNone(info["error"])
                self.assertIsNone(info["result"])
                self.assertIsNone(info["heap"])
                self.assertIsNone(info["fs"])
                self.assertLessEqual(datetime.fromisoformat(info["started_at"]),
                                     datetime.fromisoformat(info["completed_at"]))
                self.assertEqual(info["artifacts"], run["artifacts"])
                self.assertNotIn("private payload", json.dumps(info))

                first = payload(send(OUTPUT, **execution, line_limit=2))
                self.assertEqual(first, {
                    **execution, "data": "café\n🫖", "status": "completed",
                    "start_line": 1, "end_line": 2, "next_line_offset": 3, "total_lines": 3,
                    "start_byte": 0, "end_byte": 11, "next_byte_offset": 11, "total_bytes": 15,
                    "has_more": True,
                })
                tail = payload(send(OUTPUT, **execution, line_offset=first["next_line_offset"]))
                self.assertEqual(tail["data"], "end")
                self.assertFalse(tail["has_more"])
                page = payload(send(OUTPUT, **execution, line_offset=3, byte_offset=6, byte_limit=5))
                self.assertEqual(page["data"], "🫖\n")
                self.assertEqual(page["next_byte_offset"], 11)
                self.assertTrue(page["has_more"])
                tail = payload(send(OUTPUT, **execution, byte_offset=page["next_byte_offset"]))
                self.assertEqual(tail["data"], "end\n")
                self.assertFalse(tail["has_more"])

    def test_page_limits_and_console_separators(self):
        with stdio() as send:
            run = payload(send("run_js", code=r"console.log('x\n'.repeat(10000))"))
            args = {"execution_id": run["execution_id"]}
            default = payload(send(OUTPUT, **args))
            self.assertEqual(default["next_line_offset"], 101)
            bounded = payload(send(OUTPUT, **args, line_limit=2**63))
            self.assertEqual(bounded["end_line"], 10000)
            self.assertTrue(bounded["has_more"])
            tail = payload(send(OUTPUT, **args, line_offset=bounded["next_line_offset"]))
            self.assertEqual((tail["start_line"], tail["data"], tail["has_more"]), (10001, "", False))
            first = payload(send(OUTPUT, **args, byte_offset=0))
            self.assertEqual(first["next_byte_offset"], 4096)
            raw = payload(send(OUTPUT, **args, byte_offset=0, byte_limit=2**63))
            self.assertEqual(raw["data"], run["output"] + "\n")

    def test_failed_runs_retain_partial_output(self):
        with stdio() as send:
            for script, status in (
                ("throw new Error('boom')", "failed"),
                ("console.log('x'.repeat(300000))", "failed"),
                ("while (true) {}", "timed_out"),
            ):
                with self.subTest(script=script):
                    run = payload(send("run_js", code="console.log('before'); " + script,
                                       execution_timeout_secs=1))
                    info = payload(send(STATUS, execution_id=run["execution_id"]))
                    page = payload(send(OUTPUT, execution_id=run["execution_id"]))
                    self.assertEqual(info["status"], status)
                    self.assertEqual(info["error"], run["error"])
                    self.assertEqual(page["status"], status)
                    self.assertEqual(page["data"], "before")

    def test_empty_output_and_eviction(self):
        with stdio() as send:
            ids = [payload(send("run_js", code="42"))["execution_id"] for _ in range(65)]
            self.assertEqual(len(set(ids)), 65)
            summaries = payload(send("list_executions"))["executions"]
            self.assertEqual([row["execution_id"] for row in summaries], ids[:0:-1])
            for name in (STATUS, OUTPUT):
                self.assertEqual(send(name, execution_id=ids[0])["error"]["code"], -32004)
            for value in (ids[1], ids[-1]):
                page = payload(send(OUTPUT, execution_id=value))
                self.assertEqual((page["data"], page["total_bytes"], page["total_lines"]),
                                 ("", 0, 0))
                self.assertFalse(page["has_more"])
        with stdio() as other:
            self.assertEqual(other(STATUS, execution_id=ids[-1])["error"]["code"], -32004)

    def test_unknown_ids_and_invalid_arguments(self):
        with stdio() as send:
            for name in (STATUS, OUTPUT):
                for args in ({}, {"execution_id": "../other"}, {"execution_id": 42}):
                    self.assertEqual(send(name, **args)["error"]["code"], -32602)
                self.assertEqual(send(name, execution_id=str(uuid4()))["error"]["code"], -32004)
            value = payload(send("run_js", code="console.log(1)"))["execution_id"]
            for bad in (
                {"byte_offset": -1}, {"line_limit": "1"}, {"unknown": 0},
                {"line_offset": 0}, {"line_limit": 0}, {"byte_limit": 0},
                {"byte_offset": 0, "byte_limit": 0},
            ):
                with self.subTest(query=bad):
                    error = send(OUTPUT, execution_id=value, **bad)["error"]
                    self.assertEqual(error["code"], -32602)

    def test_policy_on_read(self):
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability == "run_js" }
            allow if { input.capability == "get_execution"; count(input.execution_id) == 36 }
        """
        with stdio(MCP_JS_POLICY=policy) as send:
            value = payload(send("run_js", code="console.log('private')"))["execution_id"]
            self.assertEqual(payload(send(STATUS, execution_id=value))["status"], "completed")
            self.assertEqual(send(OUTPUT, execution_id=value)["error"]["code"], -32003)

    def test_no_history(self):
        listing, run = map(json.loads, run_module(
            LIST + "\n" + call(2, code="console.log(42)") + "\n", MCP_JS_EXECUTIONS="off"
        ).splitlines())
        self.assertEqual(payload(run), {"output": "42"})
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], ["run_js", *ARTIFACT_TOOLS])
        status, body = cgi(LIST)
        self.assertEqual(status, 200)
        self.assertEqual([t["name"] for t in json.loads(body)["result"]["tools"]], ["run_js"])


class VolumeTest(JwtFixture, unittest.TestCase):
    def setUp(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(root)
        self.volume = {"volumes": [f"{root}:/executions"], "MCP_JS_EXECUTIONS": "volume"}

    def http(self, path, body="", *, expected=200, **options):
        # Every HTTP request starts a new Wasmer process, including reads.
        status, raw = cgi(body, path=path, **self.volume, **options)
        self.assertEqual(status, expected, raw)
        return json.loads(raw) if raw else None

    def test_stdio_volume_persists_bounded_history_outside_the_guest(self):
        with stdio(**self.volume) as send:
            ids = [payload(send("run_js", code=f"console.log({i})"))["execution_id"]
                   for i in range(65)]
        with stdio(**self.volume, MCP_JS_FS="read") as send:
            summaries = payload(send("list_executions"))["executions"]
            self.assertEqual([row["execution_id"] for row in summaries], ids[:0:-1])
            self.assertEqual(send(STATUS, execution_id=ids[0])["error"]["code"], -32004)
            for i in (1, 64):
                self.assertEqual(payload(send(OUTPUT, execution_id=ids[i]))["data"], str(i))
            guest = payload(send("run_js", code="console.log(fs.readdirSync('/executions'))"))
            self.assertIn("/data", guest["error"])
            self.assertEqual(guest["output"], "")

    def test_mcp_and_rest_share_only_authenticated_history(self):
        listing = self.http("/mcp", LIST)
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], ["run_js", *HISTORY_TOOLS])
        run = payload(self.http("/mcp", call(2, code="console.log(1); console.log(2)")))
        path = "/api/executions/" + run["execution_id"]
        info = self.http(path)
        self.assertEqual(info["status"], "completed")
        lookup = tool(STATUS, execution_id=run["execution_id"])
        self.assertEqual(info, payload(self.http("/mcp", lookup)))
        stdio_result = json.loads(run_module(lookup + "\n", **self.volume))
        self.assertEqual(stdio_result["error"]["code"], -32004)
        output = path + "/output"
        page = self.http(output, QUERY_STRING="line_offset=2&line_limit=1")
        self.assertEqual(page["data"], "2")
        self.assertEqual(self.http(output, QUERY_STRING="byte_offset=0&byte_limit=2")["data"], "1\n")
        for query in ("line_limit=-1", "line_offset=0", "line_limit=0", "byte_limit=0"):
            with self.subTest(query=query):
                self.http(output, expected=400, QUERY_STRING=query)
        self.http(output, expected=401, bearer=None)
        self.http(path, expected=403, HTTP_ORIGIN="https://example.org")
        self.http(output, expected=404, token=TOKEN + "-other", bearer=TOKEN + "-other")
        self.http("/api/executions/invalid", expected=400)
        self.http("/api/executions/" + str(uuid4()), expected=404)
        run = self.http("/api/exec", json.dumps({"code": "console.log('stored')"}))
        reply = self.http("/mcp", tool(OUTPUT, execution_id=run["execution_id"]))
        self.assertEqual(payload(reply)["data"], "stored")

    def test_jwt_owner_and_current_policy(self):
        owner = self.sign(sub="a")
        run = self.http("/api/exec", '{"code":"console.log(42)"}', bearer=owner, **self.config)
        path = "/api/executions/" + run["execution_id"]
        renewed = self.sign(sub="a", jti="renewed")
        self.assertEqual(self.http(path, bearer=renewed, **self.config)["status"], "completed")
        other = self.sign(sub="b")
        self.http(path, expected=404, bearer=other, **self.config)
        self.http(path + "/output", expected=404, bearer=other, **self.config)
        foreign = self.http("/mcp", tool(OUTPUT, execution_id=run["execution_id"]),
                            bearer=other, **self.config)
        self.assertEqual(foreign["error"]["code"], -32004)
        issuer = ISSUER + "/other"
        self.http(path, expected=404, bearer=self.sign(sub="a", iss=issuer),
                  **dict(self.config, MCP_JS_ISSUER=issuer))
        policy = """
            package mcp.wasi
            default allow := false
            allow if {
                input.capability == "get_execution_output"
                input.claims.sub == "a"
                input.execution_id == "%s"
            }
        """ % run["execution_id"]
        config = dict(self.config, MCP_JS_POLICY=policy, bearer=owner)
        self.http(path, expected=403, **config)
        self.assertEqual(self.http(path + "/output", **config)["data"], "42")

    def test_jwt_without_subject_is_scoped_to_the_token(self):
        token = self.sign(jti="first")
        run = self.http("/api/exec", '{"code":"console.log(42)"}', bearer=token, **self.config)
        path = "/api/executions/" + run["execution_id"]
        self.assertEqual(self.http(path, bearer=token, **self.config)["status"], "completed")
        self.http(path, expected=404, bearer=self.sign(jti="other"), **self.config)

    def test_busy_volume_preserves_reservations_and_prevents_side_effects(self):
        # Simulate writers holding every slot, then one writer releasing its slot.
        for slot in range(64):
            (self.root / f"{slot}.pending").write_bytes(b"busy")
        with tempfile.TemporaryDirectory() as data:
            config = {**self.volume, "volumes": [*self.volume["volumes"], f"{data}:/data"],
                      "MCP_JS_FS": "readwrite"}
            source = json.dumps({"code": "fs.writeFileSync('/data/ran', 'yes')"})
            status, _ = cgi(source, path="/api/exec", **config)
            self.assertEqual(status, 503)
            self.assertFalse(Path(data, "ran").exists())
            (self.root / "9.pending").unlink()
            status, body = cgi(source, path="/api/exec", **config)
            self.assertEqual(status, 200, body)
            self.assertEqual(Path(data, "ran").read_text(), "yes")
            info = self.http("/api/executions/" + json.loads(body)["execution_id"])
            self.assertEqual(info["status"], "completed")
        self.assertEqual([p.read_bytes() for p in self.root.glob("*.pending")], [b"busy"] * 63)

    def test_unavailable_history_prevents_execution(self):
        # Give the script a writable guest directory but omit the history mount.
        with tempfile.TemporaryDirectory() as data:
            status, _ = cgi(
                json.dumps({"code": "fs.writeFileSync('/data/ran', 'yes')"}),
                path="/api/exec", volumes=[f"{data}:/data"], MCP_JS_FS="readwrite",
                MCP_JS_EXECUTIONS="volume",
            )
            self.assertEqual(status, 503)
            self.assertFalse(Path(data, "ran").exists())
