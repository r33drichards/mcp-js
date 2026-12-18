"""WASIX job submission and cancellation across independent Wasmer processes."""

import json
import subprocess
import tempfile
import time
import unittest
from contextlib import contextmanager
from pathlib import Path

from smoke import HAS_NETWORK, MODULE, NETWORK_MODULE, TOKEN, cgi, module_command, payload, run_module
from test_executions import LIST, stdio, tool


@unittest.skipUnless(HAS_NETWORK, "requires the WASIX build")
class JobTest(unittest.TestCase):
    def setUp(self):
        self.history = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.data = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.options = {
            "module": NETWORK_MODULE,
            "volumes": [f"{self.history}:/executions", f"{self.data}:/data"],
            "MCP_JS_EXECUTIONS": "volume", "MCP_JS_JOBS": "volume", "MCP_JS_FS": "readwrite",
        }

    def http(self, path, body="", *, expected=200, **options):
        status, raw = cgi(body, path=path, **self.options, **options)
        self.assertEqual(status, expected, raw)
        return json.loads(raw) if raw else None

    @contextmanager
    def worker(self, mode):
        command = module_command("--", mode, **self.options)
        process = subprocess.Popen(command, stdin=subprocess.DEVNULL)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)

    def worker_once(self):
        with self.worker("--worker-once") as worker:
            self.assertEqual(worker.wait(timeout=30), 0)

    def test_background_execution_requires_opt_in(self):
        for module in (MODULE, NETWORK_MODULE):
            with self.subTest(module=module):
                listing = json.loads(run_module(LIST + "\n", module=module))
                names = [t["name"] for t in listing["result"]["tools"]]
                self.assertNotIn("cancel_execution", names)
                with stdio(module=module) as send:
                    self.assertIn("error", send("run_js", code="console.log(1)", wait=False))

    def test_worker_processes_a_queued_job_once_after_submitter_exits(self):
        code = """
            const n = Number(fs.readFileSync('/data/count', 'utf8'));
            fs.writeFileSync('/data/count', String(n + 1));
            console.log('first');
            console.log(6 * 7);
        """
        count = self.data / "count"
        count.write_text("0")
        with stdio(**self.options) as send:
            self.assertEqual(payload(send("run_js", code="console.log(1)"))["output"], "1")
            queued = payload(send("run_js", code=code, wait=False))
            job = {"execution_id": queued["execution_id"]}
            self.assertEqual(queued, dict(job, status="queued"))
            row = payload(send("list_executions"))["executions"][0]
            self.assertEqual(row["execution_id"], job["execution_id"])
            self.assertEqual(row["status"], "queued")
            self.assertIsNone(row["completed_at"])
        self.assertEqual(count.read_text(), "0")
        self.worker_once()
        self.worker_once()
        self.assertEqual(count.read_text(), "1")
        with stdio(**self.options) as send:
            info = payload(send("get_execution", **job))
            self.assertEqual(info["status"], "completed")
            self.assertIsNotNone(info["completed_at"])
            page = payload(send("get_execution_output", **job, line_offset=2))
            self.assertEqual(page["data"], "42")
            self.assertIn("error", send("cancel_execution", **job))

    def test_worker_cannot_run_a_job_with_more_permissive_settings(self):
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability != "filesystem" }
        """
        with stdio(**self.options, MCP_JS_POLICY=policy) as send:
            run = payload(send("run_js", wait=False,
                               code="fs.writeFileSync('/data/ran', 'unexpected')"))
            self.assertEqual(run["status"], "queued")
            self.worker_once()  # This worker has no Rego restrictions.
            info = payload(send("get_execution", execution_id=run["execution_id"]))
            self.assertEqual(info["status"], "failed", info)
            self.assertIsNotNone(info["error"])
        self.assertFalse((self.data / "ran").exists())

    def test_cancel_after_exclusive_create_collision_in_the_same_gateway(self):
        # Wasmer 7.6 can cache a losing exclusive create even after a peer
        # commits by rename. Hold the first claim through a bounded timeout,
        # then publish it as a worker would. The second cancel must observe
        # the new revision without restarting this gateway.
        with stdio(**self.options) as send:
            run = payload(send("run_js", code="42", wait=False))
            job = {"execution_id": run["execution_id"]}
            record = self.history / "0.record"
            data = record.read_bytes()
            row = json.loads(data[44:])
            self.assertEqual(row["info"]["execution_id"], job["execution_id"])
            row["info"]["status"] = "running"
            del row["work"]
            row["revision"] += 1
            claim = self.history / "0.0.0.pending"
            claim.write_bytes(data[:44] + json.dumps(row).encode())
            self.assertIn("error", send("cancel_execution", **job))
            self.assertEqual(record.read_bytes(), data)
            claim.replace(record)
            self.assertTrue(payload(send("cancel_execution", **job))["ok"])
            self.assertEqual(payload(send("get_execution", **job))["status"], "cancelling")
        with self.worker("--recover-jobs") as recovery:
            self.assertEqual(recovery.wait(timeout=15), 0)
        with stdio(**self.options) as send:
            self.assertEqual(payload(send("get_execution", **job))["status"], "cancelled")

    def test_offline_recovery_preserves_output_without_replaying_a_running_job(self):
        count = self.data / "count"
        count.write_text("0")
        code = """
            const n = Number(fs.readFileSync('/data/count', 'utf8'));
            fs.writeFileSync('/data/count', String(n + 1));
            console.log("started");
            while (n === 0) {}
        """
        with stdio(**self.options) as send:
            first = payload(send("run_js", wait=False, code=code))
            second = payload(send("run_js", wait=False, code="console.log('next')"))
            job = {"execution_id": first["execution_id"]}
            with self.worker("--worker-once") as worker:
                deadline = time.monotonic() + 15
                while True:
                    self.assertIsNone(worker.poll(), "worker exited before logging")
                    page = payload(send("get_execution_output", **job))
                    if page["data"] == "started":
                        break
                    self.assertLess(time.monotonic(), deadline, page)
                    time.sleep(0.05)
                self.assertEqual(page["status"], "running")
                # Simulate abrupt loss after an observable side effect.
                worker.kill()
                worker.wait(timeout=5)

        # The interrupted writer left a partial reservation. Recovery can
        # identify this revision, but must leave unrelated files alone.
        data = (self.history / "0.record").read_bytes()
        revision = json.loads(data[44:])["revision"]
        stale = self.history / f"0.0.{revision}.pending"
        stale.write_bytes(data[:8])
        unrelated = self.history / "12.pending"
        unrelated.write_bytes(b"busy")
        with self.worker("--recover-jobs") as recovery:
            self.assertEqual(recovery.wait(timeout=15), 0)
        self.assertFalse(stale.exists())
        self.assertEqual(unrelated.read_bytes(), b"busy")
        with stdio(**self.options) as send:
            info = payload(send("get_execution", **job))
            self.assertEqual(info["status"], "failed", info)
            self.assertIsNotNone(info["completed_at"])
            self.assertIsNotNone(info["error"])
            self.assertEqual(payload(send("get_execution_output", **job))["data"], "started")
            pending = {"execution_id": second["execution_id"]}
            self.assertEqual(payload(send("get_execution", **pending))["status"], "queued")
            self.worker_once()
            self.assertEqual(payload(send("get_execution", **pending))["status"], "completed")
            self.assertEqual(payload(send("get_execution_output", **pending))["data"], "next")
            self.assertEqual(count.read_text(), "1")

    def test_queued_cancellation_checks_owner_and_policy(self):
        source = "fs.writeFileSync('/data/ran', 'unexpected')"
        run = self.http("/api/exec", json.dumps({"code": source, "wait": False}), expected=202)
        path = "/api/executions/" + run["execution_id"]
        self.assertEqual(self.http(path)["status"], "queued")
        self.assertFalse(any(TOKEN.encode() in p.read_bytes() for p in self.history.glob("*.record")))
        other = {"token": TOKEN + "-other", "bearer": TOKEN + "-other"}
        self.http(path, expected=404, **other)
        self.http(path + "/cancel", "{}", expected=404, **other)
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability != "cancel_execution" }
        """
        self.http(path + "/cancel", "{}", expected=403, MCP_JS_POLICY=policy)
        self.assertEqual(self.http(path)["status"], "queued")
        self.assertTrue(self.http(path + "/cancel", "{}")["ok"])
        self.worker_once()
        info = payload(self.http("/mcp", tool("get_execution", execution_id=run["execution_id"])))
        self.assertEqual(info["status"], "cancelled")
        self.assertIsNotNone(info["completed_at"])
        self.assertFalse((self.data / "ran").exists())

    def test_worker_serves_later_requests_after_a_script_failure(self):
        with self.worker("--worker") as worker:
            for code, expected in (("throw Error('test')", "failed"),
                                   ("console.log('one'); console.log('two')", "completed")):
                run = self.http("/api/exec", json.dumps({"code": code, "wait": False}), expected=202)
                path = "/api/executions/" + run["execution_id"]
                deadline = time.monotonic() + 15
                while True:
                    self.assertIsNone(worker.poll(), "worker stopped between requests")
                    info = self.http(path)
                    if info["status"] not in ("queued", "running"):
                        break
                    self.assertLess(time.monotonic(), deadline, info)
                    time.sleep(0.05)
                self.assertEqual(info["status"], expected, info)
            page = self.http(path + "/output", QUERY_STRING="line_limit=1")
            self.assertEqual(page["data"], "one")
            self.assertTrue(page["has_more"])

    def test_cancel_interrupts_running_script_and_timer(self):
        # A visible effect proves the guest started before we ask it to stop.
        for name, work in (("cpu", "while (true) {}"),
                           ("timer", "await new Promise(r => setTimeout(r, 20000));")):
            with self.subTest(name=name), stdio(**self.options) as send:
                code = f"""
                    console.log('started');
                    fs.writeFileSync('/data/{name}', 'started');
                    {work}
                    fs.writeFileSync('/data/{name}', 'finished');
                """
                run = payload(send("run_js", code=code, wait=False))
                job = {"execution_id": run["execution_id"]}
                with self.worker("--worker-once") as worker:
                    started = self.data / name
                    deadline = time.monotonic() + 15
                    while not started.exists() and time.monotonic() < deadline:
                        self.assertIsNone(worker.poll(), "worker exited before starting the guest")
                        time.sleep(0.05)
                    self.assertTrue(started.exists(), "worker did not start the guest")
                    self.assertEqual(payload(send("get_execution", **job))["status"], "running")
                    reply = send("cancel_execution", **job)
                    self.assertIn("result", reply, reply)
                    self.assertTrue(payload(reply)["ok"])
                    self.assertEqual(worker.wait(timeout=8), 0)
                self.assertEqual(started.read_text(), "started")
                self.assertEqual(payload(send("get_execution", **job))["status"], "cancelled")
                self.assertEqual(payload(send("get_execution_output", **job))["data"], "started")
