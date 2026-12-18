#!/usr/bin/env python3
"""Prepare the embedded Linux x86-64 workspace or export a matched V8 kit."""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "patches/v8-sandbox.json"
OUTPUT = ROOT / ".v8-sandbox"
GNU = "x86_64-unknown-linux-gnu"
MUSL = "x86_64-unknown-linux-musl"
CRATES = {
    "v8": "rusty_v8",
    "deno_core": "deno_core/core",
    "deno_ops": "deno_core/ops",
    "serde_v8": "deno_core/serde_v8",
}


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def verify(path, expected):
    actual = digest(path)
    if actual != expected:
        raise ValueError(f"{path}: expected SHA-256 {expected}, got {actual}")


def download(name, pin, cache):
    checksum = pin.get("normalized_sha256") or pin["sha256"]
    archive = cache / f"{name}-{checksum}"
    if not archive.exists():
        with tempfile.TemporaryDirectory(dir=cache) as tmp:
            raw = Path(tmp) / "download"
            subprocess.run(["curl", "-fsSL", "--retry", "3", "-o", raw, pin["url"]], check=True)
            if "normalized_sha256" in pin:
                normalized = Path(tmp) / "vendor.tar"
                subprocess.run(
                    [
                        sys.executable,
                        ROOT / "scripts/normalize-v8-sandbox-vendor.py",
                        raw,
                        normalized,
                    ],
                    check=True,
                )
                raw = normalized
            verify(raw, checksum)
            raw.rename(archive)
    else:
        verify(archive, checksum)
    return archive


def patch_sources(dest, archives, patches):
    for name, series in patches.items():
        source = dest / name
        source.mkdir(parents=True)
        subprocess.run(
            ["tar", "-xf", archives[name], "--strip-components=1", "-C", source], check=True
        )
        for patch in series:
            subprocess.run(
                ["patch", "-p1", "--fuzz=0", "--forward", "--batch", "-i", patch],
                cwd=source,
                check=True,
            )

    # These two source-build inputs are omitted from the published v8 crate.
    vendor = dest / "rusty_v8/third_party/rust/chromium_crates_io/vendor"
    vendor.mkdir(parents=True)
    subprocess.run(["tar", "-xf", archives["chromium_vendor"], "-C", vendor], check=True)
    icu = dest / "rusty_v8/third_party/icu/common"
    icu.mkdir(parents=True)
    subprocess.run(
        [
            "tar",
            "-xf",
            archives["deno_core_icudata"],
            "--strip-components=2",
            "-C",
            icu,
            "--wildcards",
            "*/src/icudtl.dat",
        ],
        check=True,
    )


def prepare_sources(dest, pins):
    patches = {}
    for name in ("rusty_v8", "deno_core"):
        patches[name] = []
        directory = ROOT / "patches" / name
        for entry in pins[name]["patches"]:
            path = directory / entry["file"]
            verify(path, entry["sha256"])
            patches[name].append(path)
        if set(patches[name]) != set(directory.glob("*.patch")):
            raise ValueError(f"{directory}: patch list does not match manifest")

    if "MCP_JS_V8_SOURCES" in os.environ:
        # The Nix shell already fetched, checked and patched the sources.
        tree = Path(os.environ["MCP_JS_V8_SOURCES"])
        if (tree / "manifest").read_bytes() != MANIFEST.read_bytes():
            raise ValueError("Nix inputs changed. Re-enter the v8-sandbox shell.")
        for name in patches:
            shutil.copytree(tree / name, dest / name, symlinks=True)
        subprocess.run(["chmod", "-R", "u+w", dest], check=True)
        archives = {name: tree / name for name in ("gn", "ninja")}
    else:
        cache = OUTPUT / "downloads"
        cache.mkdir(exist_ok=True)
        archives = {name: download(name, pin, cache) for name, pin in pins.items()}
        patch_sources(dest, archives, patches)

    # Use Chromium's matching GN and Ninja even behind a proxy, without
    # relying on the host's versions or the upstream CIPD bootstrap client.
    for name in ("gn", "ninja"):
        with zipfile.ZipFile(archives[name]) as tools:
            tool = dest / name
            tool.write_bytes(tools.read(name))
            tool.chmod(0o755)


def expected_lock(pins):
    """Only the four local crates may change provenance. No version updates."""
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
    deno = pins["deno_core"]
    git_source = f"git+{deno['git']}?rev={deno['rev']}#{deno['rev']}"
    for package in lock["package"]:
        name = package["name"]
        if name in ("v8", "deno_core_icudata"):
            pin = pins["rusty_v8" if name == "v8" else name]
            if package["version"] != pin["version"] or package["checksum"] != pin["sha256"]:
                raise ValueError(f"{name} pin differs from Cargo.lock")
        if name in CRATES:
            source = package.pop("source")
            if name == "v8":
                del package["checksum"]
            elif source != git_source:
                raise ValueError(f"{name} revision differs from Cargo.lock")
    return lock


def export_native(destination, target):
    """Capture both outputs of the same GN build and the patched Rust crates."""
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", OUTPUT / "target"))
    # An explicit --target adds the triple even for a native glibc build.
    # Refuse ambiguous outputs rather than combining two generations of V8.
    roots = [target_dir / target]
    if target == GNU:
        roots.append(target_dir)
    candidates = [root / "release" / suffix for root in roots
                  for suffix in ("gn_out", "build/gn_out")
                  if (root / "release" / suffix / "obj/librusty_v8.a").is_file()]
    if len(candidates) != 1:
        raise ValueError(f"expected exactly one {target} release GN build under {target_dir}")
    gn = candidates[0]
    flags = {}
    for line in (gn / "args.gn").read_text().splitlines():
        key, _, value = line.partition("=")
        flags[key.strip()] = value.strip()
    expected = {
        "is_debug": "false",
        "v8_enable_sandbox": "true",
        "v8_enable_pointer_compression": "true",
        "use_allocator_shim": "false",
        "use_partition_alloc_as_malloc": "false",
    }
    if (flags.get("use_musl") == "true") != (target == MUSL) or not expected.items() <= flags.items():
        raise ValueError(f"GN configuration does not match the {target} sandbox")
    destination.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(gn / "obj/librusty_v8.a", destination / "librusty_v8.a")
    shutil.copyfile(gn / "src_binding.rs", destination / "src_binding.rs")
    # Include only what Cargo needs to use the prebuilt pair. No Chromium
    # compiler, vendor tree, or V8 C++ checkout is needed by the consumer.
    subprocess.run([
        "tar", "-czf", destination / "rust-sources.tar.gz", "-C", OUTPUT / "sandbox-deps",
        "deno_core", "rusty_v8/Cargo.toml", "rusty_v8/build.rs", "rusty_v8/src",
        "rusty_v8/BUILD.gn", "rusty_v8/.gn",
    ], check=True)
    metadata = {
        "target": target,
        "pins": digest(MANIFEST),
        "sha256": {name: digest(destination / name) for name in KIT_FILES},
    }
    (destination / "v8.json").write_text(json.dumps(metadata, indent=2) + "\n")


KIT_FILES = ("librusty_v8.a", "src_binding.rs", "rust-sources.tar.gz")


def check_bundle(bundle, target):
    metadata = json.loads((bundle / "v8.json").read_bytes())
    if metadata["target"] != target or metadata["pins"] != digest(MANIFEST):
        raise ValueError(f"embedded V8 kit does not match {target} and patches/v8-sandbox.json")
    for name in KIT_FILES:
        verify(bundle / name, metadata["sha256"][name])
    return metadata


def link_workspace_sources(stage, manifest):
    members = tomllib.loads(manifest)["workspace"]["members"]
    # The server also uses the local rmcp SDK and embeds the proxy policy in tests.
    for name in {Path(member).parts[0] for member in members} | {"vendor", "policies", "mcp-js-runtime"}:
        (stage / name).symlink_to(ROOT / name, target_is_directory=True)


def prepare_workspace(stage, pins, expected, target=GNU, bundle=None):
    # Include both default-enabled embedded crates in a bare workspace build.
    manifest = "".join(line for line in (ROOT / "Cargo.toml").read_text().splitlines(True)
                       if not line.startswith("default-members ="))
    link_workspace_sources(stage, manifest)
    (stage / "Cargo.toml").write_text(
        manifest
        + f'''
[patch.crates-io.v8]
path = "sandbox-deps/rusty_v8"

[patch."{pins["deno_core"]["git"]}"]
deno_core = {{ path = "sandbox-deps/deno_core/core" }}
'''
    )
    shutil.copyfile(ROOT / "Cargo.lock", stage / "Cargo.lock")
    metadata = json.loads(
        subprocess.check_output(
            [
                "cargo",
                "metadata",
                "--format-version=1",
                f"--filter-platform={target}",
            ],
            cwd=stage,
        )
    )
    if tomllib.loads((stage / "Cargo.lock").read_text()) != expected:
        raise ValueError("unexpected dependency change while patching Cargo.lock")
    packages = {p["name"]: p for p in metadata["packages"]}
    for name, path in CRATES.items():
        if (
            name not in packages
            or Path(packages[name]["manifest_path"]) != stage / "sandbox-deps" / path / "Cargo.toml"
        ):
            raise ValueError(f"Cargo did not select the patched {name}")
    v8 = next(node for node in metadata["resolve"]["nodes"] if node["id"] == packages["v8"]["id"])
    if not {"v8_enable_sandbox", "v8_enable_pointer_compression"} <= set(v8["features"]):
        raise ValueError("Cargo did not enable the V8 Sandbox and pointer compression")

    # Metadata needs the patches but no compiler flags. Write these after
    # resolution to avoid merging two generations of nested Cargo configs.
    (stage / ".cargo").mkdir()
    config = f'[env]\nMCP_JS_V8_TARGET = {{ value = "{target}", force = true }}\n'
    if bundle:
        config += 'V8_FROM_SOURCE = { value = "0", force = true }\n'
        for key, value in {
            "RUSTY_V8_ARCHIVE": str(bundle / "librusty_v8.a"),
            "RUSTY_V8_ARCHIVE_SHA256": digest(bundle / "librusty_v8.a"),
            "RUSTY_V8_SRC_BINDING_PATH": str(bundle / "src_binding.rs"),
        }.items():
            config += f"{key} = {{ value = {json.dumps(value)}, force = true }}\n"
    else:
        config += """
V8_FROM_SOURCE = { value = "1", force = true }
# V8 owns sandboxed buffers. The host C library must still own malloc/free,
# including memory returned by libc functions such as realpath in a cdylib.
GN_ARGS = { value = "use_glib=false symbol_level=0 use_allocator_shim=false use_partition_alloc_as_malloc=false", force = true }
GN = { value = "sandbox-deps/gn", relative = true, force = true }
NINJA = { value = "sandbox-deps/ninja", relative = true, force = true }
"""
    if target == MUSL:
        config += f"""
[build]
target = "{target}"

[target.{target}]
rustflags = ["-C", "target-feature=-crt-static"]
"""
    (stage / ".cargo/config.toml").write_text(config)


def install_workspace(stage):
    # Nix store files have fixed mtimes. Cargo and Ninja cannot always tell
    # that the source behind a cached object changed when a pin is updated.
    stamp = Path("sandbox-deps/manifest")
    manifest = MANIFEST.read_bytes()
    (stage / stamp).write_bytes(manifest)
    previous = OUTPUT / stamp
    target = OUTPUT / "target"
    if target.is_dir() and (not previous.is_file() or previous.read_bytes() != manifest):
        shutil.rmtree(target)
    for item in stage.iterdir():
        dest = OUTPUT / item.name
        if item.name in (".cargo", "sandbox-deps") and dest.exists():
            shutil.rmtree(dest)
        item.replace(dest)


def main():
    global OUTPUT
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=[GNU, MUSL], default=GNU)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--bundle", type=Path, help="use an extracted release kit")
    modes.add_argument("--export-native", type=Path, help="export the completed source build")
    parser.add_argument("--reuse", action="store_true", help="reuse unchanged workspace inputs")
    args = parser.parse_args()
    if args.export_native:
        export_native(args.export_native, args.target)
        return
    bundle = args.bundle.resolve() if args.bundle else None
    if bundle:
        OUTPUT = ROOT / ".v8-bundle"
        check_bundle(bundle, args.target)
    pins = json.loads(MANIFEST.read_bytes())
    for name, pin in pins.items():
        if "rev" in pin and pin["rev"] not in pin["url"]:
            raise ValueError(f"{name} URL does not select its pinned revision")
    expected = expected_lock(pins)
    OUTPUT.mkdir(exist_ok=True)
    inputs = [MANIFEST, Path(__file__), ROOT / "Cargo.lock", ROOT / "Cargo.toml",
              ROOT / "vendor/rmcp/Cargo.toml", ROOT / "mcp-js-runtime/Cargo.toml"]
    inputs += [ROOT / path / "Cargo.toml" for path in
               tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["members"]]
    inputs += sorted((ROOT / "patches").glob("*/*.patch"))
    if bundle:
        inputs.append(bundle / "v8.json")
    fingerprint = json.dumps([args.target, str(bundle), *map(digest, inputs)])
    stamp = OUTPUT / "inputs.json"
    if args.reuse and stamp.is_file() and stamp.read_text() == fingerprint:
        return
    with tempfile.TemporaryDirectory(dir=OUTPUT) as tmp:
        stage = Path(tmp)
        deps = stage / "sandbox-deps"
        if bundle:
            deps.mkdir()
            subprocess.run(["tar", "-xf", bundle / "rust-sources.tar.gz", "-C", deps], check=True)
        else:
            prepare_sources(deps, pins)
        prepare_workspace(stage, pins, expected, args.target, bundle)
        install_workspace(stage)
    stamp.write_text(fingerprint)
    print(f"Prepared {OUTPUT} for {args.target}. Run Cargo there with --locked.")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, ValueError, OSError, subprocess.CalledProcessError) as e:
        sys.exit(f"Sandbox preparation failed: {e}")
