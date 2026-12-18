"""Stage a Rust runtime candidate in the CI checkout before testing and packaging."""

import json
import os
from pathlib import Path
import re
import tomllib

CRATE = Path("mcp-js-runtime")


def requested(event):
    # A label already present on the PR is not a new request.
    return event["action"] == "labeled" and event["label"]["name"] == "runtime-rc"


def candidate_version(stable, number, run_id):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", stable):
        raise ValueError("Expected a stable runtime version in Cargo.toml")
    prefix, patch = stable.rsplit(".", 1)
    return f"{prefix}.{int(patch) + 1}-rc.{int(number)}.{int(run_id)}"


def stage(number, run_id):
    manifest = CRATE / "Cargo.toml"
    lock = CRATE / "Cargo.lock"
    readme = CRATE / "README.md"
    stable = tomllib.loads(manifest.read_text())["package"]["version"]
    version = candidate_version(stable, number, run_id)
    # Change only this package's version. Cargo --locked still checks the
    # original resolution for every dependency, including the UniFFI member.
    original = f'name = "mcp-js-runtime"\nversion = "{stable}"'
    updated = f'name = "mcp-js-runtime"\nversion = "{version}"'
    for path in (manifest, lock):
        text = path.read_text()
        if text.count(original) != 1:
            raise ValueError(f"Expected one runtime entry at {stable} in {path}")
        path.write_text(text.replace(original, updated))
    readme.write_text(re.sub(
        r'^mcp-js-runtime = "[^"]+"$', f'mcp-js-runtime = "={version}"',
        readme.read_text(), count=1, flags=re.MULTILINE,
    ).replace(f"/mcp-js-runtime/{stable}/source/", f"/mcp-js-runtime/{version}/source/"))
    return version


if __name__ == "__main__":
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    if requested(event):
        version = stage(event["number"], os.environ["GITHUB_RUN_ID"])
        print(f"Testing mcp-js-runtime {version}")
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print(f"version={version}", file=output)
    else:
        print("No runtime-rc label request. Checking the manifest version.")
