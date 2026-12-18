"""Stage a label-requested candidate or a stable GitHub release before testing."""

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


def release_version(ref, release_sha, sha):
    match = re.fullmatch(r"refs/tags/v((?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2})", ref)
    if not match or not re.fullmatch(r"[0-9a-f]{40}", release_sha) or release_sha != sha:
        raise ValueError("Expected the exact commit of a stable vMAJOR.MINOR.PATCH tag")
    return match[1]


def stage(version):
    manifest = CRATE / "Cargo.toml"
    lock = CRATE / "Cargo.lock"
    readme = CRATE / "README.md"
    stable = tomllib.loads(manifest.read_text())["package"]["version"]
    # Change only this package's version. Cargo --locked still checks the
    # original resolution for every dependency, including the UniFFI member.
    original = f'name = "mcp-js-runtime"\nversion = "{stable}"'
    updated = f'name = "mcp-js-runtime"\nversion = "{version}"'
    for path in (manifest, lock):
        text = path.read_text()
        if text.count(original) != 1:
            raise ValueError(f"Expected one runtime entry at {stable} in {path}")
        path.write_text(text.replace(original, updated))
    requirement = f"={version}" if "-" in version else version
    readme.write_text(re.sub(
        r'^mcp-js-runtime = "[^"]+"$', f'mcp-js-runtime = "{requirement}"',
        readme.read_text(), count=1, flags=re.MULTILINE,
    ).replace(f"/mcp-js-runtime/{stable}/source/", f"/mcp-js-runtime/{version}/source/"))
    return version


if __name__ == "__main__":
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    version = None
    if os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch":
        version = release_version(os.environ["GITHUB_REF"], os.environ["RELEASE_SHA"],
                                  os.environ["GITHUB_SHA"])
    elif requested(event):
        stable = tomllib.loads((CRATE / "Cargo.toml").read_text())["package"]["version"]
        version = candidate_version(stable, event["number"], os.environ["GITHUB_RUN_ID"])
    if version:
        print(f"Testing mcp-js-runtime {stage(version)}")
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print(f"version={version}", file=output)
    else:
        print("No runtime-rc label request. Checking the manifest version.")
