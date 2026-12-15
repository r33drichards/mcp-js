# /// script
# requires-python = ">=3.10"
# dependencies = []
# ///
"""Build/generate/import the native bindings with `uv run` (no HTTP server)."""

from __future__ import annotations

import argparse
import os
import platform
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def require_tool(name: str) -> str:
    path = shutil.which(name)
    if path is None:
        raise RuntimeError(
            f"{name} is required; run inside `nix develop` (see the bindings guide)"
        )
    return path


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--library", type=Path, help="Existing shared library; skip the Rust/V8 build"
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--require-v8-sandbox", action="store_true",
        help="Additionally trace the embedded host for subprocesses (requires strace)",
    )
    mode.add_argument("--legacy-v8", action="store_true", help="test an explicit recovery build")
    args = parser.parse_args()
    if not args.legacy_v8 and (sys.platform != "linux" or platform.machine() != "x86_64"):
        parser.error("unsupported sandbox platform; --legacy-v8 is for compatibility only")
    native_names = {"linux": "libmcp_v8_uniffi.so", "darwin": "libmcp_v8_uniffi.dylib"}
    if sys.platform not in native_names:
        parser.error("The Python shared-library test supports Linux and macOS")
    native_name = native_names[sys.platform]

    try:
        bindgen = require_tool("uniffi-bindgen")
        version = subprocess.check_output([bindgen, "--version"], text=True).strip()
        if version != "uniffi-bindgen 0.32.0":
            raise RuntimeError(f"Expected uniffi-bindgen 0.32.0, found {version}")
        if args.library is not None:
            library = args.library.resolve()
            if not library.is_file():
                raise RuntimeError(f"Shared library not found: {library}")
        else:
            require_tool("cargo")
            env = os.environ.copy()
            target = ROOT / "target" / ("legacy-v8" if args.legacy_v8 else "python-uniffi")
            env["CARGO_TARGET_DIR"] = str(target)
            env["PROFILE"] = "release"
            if env.get("CARGO_BUILD_TARGET") or env.get("TARGET"):
                raise RuntimeError(
                    "Unset TARGET and CARGO_BUILD_TARGET to build for the local Python host"
                )
            build = ["bash", str(ROOT / "scripts" / "build-embedded.sh")]
            if args.legacy_v8:
                build.append("--legacy-v8")
            subprocess.run(build, cwd=ROOT, env=env, check=True)
            if sys.platform == "linux" and platform.libc_ver()[0] != "glibc":
                target /= "x86_64-unknown-linux-musl"
            library = target / "release" / native_name
            if not library.is_file():
                raise RuntimeError(f"Build did not produce {library}")

        with tempfile.TemporaryDirectory(prefix="mcp-js-python-") as directory:
            subprocess.run(
                [
                    bindgen,
                    "generate",
                    "--language",
                    "python",
                    "--out-dir",
                    directory,
                    "--no-format",
                    str(library),
                ],
                cwd=ROOT,
                check=True,
            )
            shutil.copy2(library, Path(directory) / native_name)
            env = os.environ.copy()
            env["PYTHONPATH"] = directory
            smoke = [sys.executable, str(ROOT / "scripts" / "python-uniffi-library-smoke.py")]
            smoke.append("--legacy-v8" if args.legacy_v8 else "--require-v8-sandbox")
            if args.require_v8_sandbox:
                smoke = [
                    "bash",
                    str(ROOT / "scripts" / "check-no-subprocess.sh"),
                    *smoke,
                ]
            subprocess.run(
                smoke,
                cwd=directory,
                env=env,
                check=True,
            )
        return 0
    except (RuntimeError, OSError, subprocess.CalledProcessError) as error:
        print(f"Python UniFFI smoke test failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
