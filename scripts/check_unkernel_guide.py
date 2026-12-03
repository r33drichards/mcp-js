"""Run the standalone Docker tutorial exactly as a reader would in an empty folder."""

import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile


GUIDE = Path(__file__).resolve().parents[1] / "site-docs/tutorials/unkernel-docker-compose.md"


def guide_commands(markdown):
    blocks = re.findall(r"^```([^\n]*)\n(.*?)^```[ \t]*$", markdown, re.MULTILINE | re.DOTALL)
    if sum(language == "dockerfile" for language, _ in blocks) != 1:
        raise ValueError("Expected one Dockerfile in the standalone guide")

    commands = [
        'trap \'if [[ -f compose.yaml ]]; then docker compose down --volumes --remove-orphans >&2; fi\' EXIT',
    ]
    for language, body in blocks:
        if language == "bash":
            commands.append(body)
        elif language == "dockerfile":
            commands.append(f"printf %s {shlex.quote(body)} > Dockerfile")
    return "\n".join(commands)


def main():
    script = guide_commands(GUIDE.read_text())
    with tempfile.TemporaryDirectory(prefix="unkernel-guide-") as work:
        result = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", script],
            cwd=work,
            env={**os.environ, "COMPOSE_PROJECT_NAME": Path(work).name},
            stdout=subprocess.PIPE,
            text=True,
        )
    print(result.stdout, end="")
    result.check_returncode()

    if "Linux aarch64" not in result.stdout.splitlines():
        raise SystemExit("The guide did not print the Linux guest architecture")
    boot = re.search(r"^Saved boot ([0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12})$", result.stdout, re.MULTILINE)
    restored = result.stdout.rstrip().splitlines()[-3:]
    if not boot or restored[:2] != [boot[1], "hello from the saved VM"]:
        raise SystemExit("The restored guest must print the saved boot ID and the contents of /tmp/note")
    if len(restored) != 3 or not re.match(r"^tree v[0-9]+\.", restored[2]):
        raise SystemExit("The restored guest must run the package it installed from the Alpine mirror")


if __name__ == "__main__":
    main()
