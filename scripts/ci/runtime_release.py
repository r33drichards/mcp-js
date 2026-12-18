"""Stage a Rust runtime candidate in the CI checkout before testing and packaging."""

import json
import os
from pathlib import Path
import re
import subprocess
import tomllib

CRATE = Path("mcp-js-runtime")
INPUTS = [str(CRATE / path) for path in ("src", "Cargo.toml", "Cargo.lock", "build.rs")]


def changed(*revisions):
    # Include both sides of renames into and out of the packaged sources.
    return bool(subprocess.check_output(
        ["git", "diff", "--name-only", "--no-renames", *revisions, "--", *INPUTS]
    ))


def relevant(event):
    pr = event["pull_request"]
    head = pr["head"]["sha"]
    if not changed(f'{pr["base"]["sha"]}...{head}'):
        return False
    if event["action"] == "synchronize":
        # A PR can still match GitHub's paths filter on a docs-only update.
        before = event["before"]
        if subprocess.run(["git", "cat-file", "-e", f"{before}^{{commit}}"]).returncode:
            print("Previous commit unavailable after a force push. Skipping publication.")
            return False
        return changed(before, head)
    return event["action"] in ("opened", "ready_for_review")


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
    if relevant(event):
        version = stage(event["number"], os.environ["GITHUB_RUN_ID"])
        print(f"Testing mcp-js-runtime {version}")
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print(f"version={version}", file=output)
    else:
        print("No new runtime code or dependency changes. Skipping publication.")
