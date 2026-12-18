#!/usr/bin/env python3
"""Run from the workspace root. Compile probes in a disposable copy of the real server."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

SOURCE = Path("server/src/engine/crypto.rs")
PROBES = {
    # A successful control also verifies the private backend is in scope.
    None: "fn control(grant: Authorized<ops::CryptoRandomUuid>) { let _ = random_uuid(grant); }",
    "E0061": "fn missing() { let _ = random_uuid(); }",
    "E0308": "fn wrong(grant: Authorized<ops::CryptoGetRandomValues>) { let _ = random_uuid(grant); }",
    "E0451": """
        fn forged() {
            let _ = random_uuid(Authorized {
                input: serde_json::Value::Null,
                operation: std::marker::PhantomData,
            });
        }
    """,
    "E0382": """
        fn reused(grant: Authorized<ops::CryptoRandomUuid>) {
            let _ = random_uuid(grant);
            let _ = random_uuid(grant);
        }
    """,
    "E0599": """
        #[deno_core::op2(fast)]
        fn op_unclassified() {}
        crate::engine::hooks::inventory::registered_extension!(unknown_ext, ops = [op_unclassified]);
    """,
    "E0080": """
        use super::op_crypto_digest as op_crypto_random_uuid;
        crate::engine::hooks::inventory::registered_extension!(alias_ext, ops = [op_crypto_random_uuid]);
    """,
}


def in_probe(span, first_line):
    # Macro errors may point into the definition rather than its invocation.
    while span:
        if Path(span["file_name"]).as_posix().endswith(str(SOURCE)) and span["line_start"] >= first_line:
            return True
        span = (span.get("expansion") or {}).get("span")
    return False


def check(workspace, original, code, probe):
    prefix = original + "\n#[allow(dead_code)]\nmod compile_probe {\n    use super::*;\n"
    (workspace / SOURCE).write_text(prefix + probe + "\n}\n")
    run = subprocess.run(
        # Give Cargo a distinct fingerprint per probe, even when multiple
        # disposable copies share a target directory and source timestamps.
        ["cargo", "rustc", "--profile", "check", "-p", "server", "--lib", "--locked",
         "--message-format=json", "--", "--cfg", f'io_probe="{code or "control"}"'],
        cwd=workspace, stdout=subprocess.PIPE, text=True,
    )
    errors = [
        msg["message"] for msg in map(json.loads, run.stdout.splitlines())
        if msg["reason"] == "compiler-message" and msg["message"]["level"] == "error"
    ]
    if code is None and run.returncode == 0:
        return
    if code and run.returncode == 101 and errors and all(
        (err["code"] or {}).get("code") == code and any(
            span["is_primary"] and in_probe(span, prefix.count("\n") + 1) for span in err["spans"]
        ) for err in errors
    ):
        return
    for err in errors:
        print(err["rendered"])
    raise SystemExit(f"Expected {code or 'success'} in compile probe, got exit {run.returncode}")


def main():
    root = Path.cwd()
    os.environ["CARGO_TARGET_DIR"] = str(Path(os.environ.get("CARGO_TARGET_DIR", root / "target")).resolve())
    with tempfile.TemporaryDirectory(prefix="io-capabilities-") as directory:
        workspace = Path(directory)
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copyfile(root / name, workspace / name)
        for name in ("server", "mcp-js-runtime", "vendor/rmcp", "mcp-v8-client", "mcp-v8-uniffi", "mcp-v8-uniffi-python"):
            shutil.copytree(root / name, workspace / name, ignore=shutil.ignore_patterns("target"))
        original = (root / SOURCE).read_text()
        # Isolate failures so type errors cannot suppress ownership or privacy checks.
        for code, probe in PROBES.items():
            check(workspace, original, code, probe)
            print(f"Passed {code or 'positive control'}", flush=True)


if __name__ == "__main__":
    main()
