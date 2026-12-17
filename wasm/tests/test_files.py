"""WASI filesystem capability, scoped to /data and disabled by default."""

import json
import tempfile
import unittest
from pathlib import Path

from smoke import call, run_payload, run_module


def execute(*scripts, **options):
    data = "".join(call(i, code=script) + "\n" for i, script in enumerate(scripts))
    replies = run_module(data, **options).splitlines()
    return [run_payload(json.loads(reply)) for reply in replies]


ROUND_TRIP = """
    await fs.mkdir('/data/files');
    await fs.writeFile('/data/files/one', 'long value');
    fs.writeFileSync('/data/files/one', 'café');
    const data = new Uint8Array([1, 255, 0, 4]);
    await fs.promises.writeFile('/data/files/two', data.subarray(1, 3));
    data.fill(0);
    const info = await fs.stat('/data/files/one');
    const bytes = await fs.readFile('/data/files/two');
    console.log(
        (await fs.readdir('/data/files')).join(','),
        fs.readFileSync('/data/files/one', {encoding:'utf8'}),
        bytes instanceof Uint8Array, bytes.join(','), info.size,
        info.isFile(), fs.statSync('/data/files').isDirectory()
    );
"""
EXPECTED = {"output": "one,two café true 255,0 5 true true"}


class FilesTest(unittest.TestCase):
    def test_node_fs(self):
        script = """
            import { readFileSync, promises } from 'node:fs';
            import { writeFile } from 'node:fs/promises';
            await writeFile('/data/hello', 'hi');
            console.log(readFileSync('/data/hello', 'utf8'), await promises.readdir('/data'));
        """
        disabled, = execute(script)
        self.assertIn("disabled", disabled["error"])
        result, = execute(script, MCP_JS_FS="memory")
        self.assertEqual(result, {"output": "hi [ 'hello' ]"})
        policy = """
        package mcp.wasi
        default allow := false
        allow if { input.capability != "filesystem" }
        """
        denied, = execute(script, MCP_JS_FS="memory", MCP_JS_POLICY=policy)
        self.assertIn("denied", denied["error"])

    def test_memory_isolation_and_limits(self):
        first, second, oversized, total, operations = execute(
            ROUND_TRIP, "console.log(fs.readdirSync('/data').length)",
            "fs.writeFileSync('/data/large', new Uint8Array(262145))",
            """
                fs.writeFileSync('/data/file', 'x'.repeat(262144));
                for(let i = 0; i < 4; ++i) fs.readFileSync('/data/file');
            """,
            "for(let i=0; i<129; ++i) fs.statSync('/data')",
            MCP_JS_FS="memory"
        )
        self.assertEqual(first, EXPECTED)
        self.assertEqual(second, {"output": "0"})
        self.assertIn("byte limit", oversized["error"])
        self.assertIn("byte limit", total["error"])
        self.assertIn("operation limit", operations["error"])

    def test_persistent_volume_and_policy(self):
        with tempfile.TemporaryDirectory() as root:
            volumes = [f"{root}:/data"]
            first, = execute(ROUND_TRIP, volumes=volumes, MCP_JS_FS="readwrite")
            self.assertEqual(first, EXPECTED)
            self.assertEqual(Path(root, "files/two").read_bytes(), bytes([255, 0]))
            read = "console.log(await fs.readFile('/data/files/one', 'utf8'))"
            write = "await fs.writeFile('/data/files/one', 'changed')"
            ok, denied = execute(read, write, volumes=volumes, MCP_JS_FS="read")
            self.assertEqual(ok, {"output": "café"})
            self.assertIn("read-only", denied["error"])
            policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability != "filesystem" }
            allow if {
                input.capability == "filesystem"
                input.operation == "readFile"
                input.path == "/data/files/one"
            }
            """
            ok, *denied = execute(
                read, write, "fs.readFileSync('/data/files/two')",
                "fs.statSync('/data/files/one')", "fs.readdirSync('/data/files')",
                "fs.mkdirSync('/data/private')", volumes=volumes,
                MCP_JS_FS="readwrite", MCP_JS_POLICY=policy
            )
            self.assertEqual(ok, {"output": "café"})
            for reply in denied:
                self.assertIn("denied by policy", reply["error"])
            self.assertEqual(Path(root, "files/one").read_text(encoding="utf8"), "café")

    def test_only_clean_paths_and_regular_files(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root)
            (path / "nested").mkdir()
            existing = path / "nested/original"
            existing.write_text("unchanged")
            (path / "alias").symlink_to("nested/original")
            (path / "link").symlink_to("nested", target_is_directory=True)
            (path / "large").write_bytes(bytes(262145))
            names = [
                "relative", "/datax/x", "/other/x", "/data/../escape",
                "/data//x", "/data/./x", "/data/test\\file", "/data/a\x00b",
                "/data/alias", "/data/link/original"
            ]
            attempts = [f"fs.writeFileSync({json.dumps(name)}, 'changed')" for name in names]
            attempts.extend(["fs.readdirSync('/data/link')", "fs.readFileSync('/data/alias')"])
            replies = execute(
                *attempts, "fs.readFileSync('/data/large')",
                volumes=[f"{root}:/data"], MCP_JS_FS="readwrite"
            )
            self.assertEqual(len(replies), len(attempts) + 1)
            for reply in replies:
                self.assertTrue(reply["error"])
            self.assertIn("byte limit", replies[-1]["error"])
            self.assertEqual(existing.read_text(), "unchanged")
