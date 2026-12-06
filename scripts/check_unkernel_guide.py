"""Run the standalone Docker tutorial exactly as a reader would in an empty folder."""

import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile


GUIDE = Path(__file__).resolve().parents[1] / "site-docs/tutorials/unkernel-docker-compose.md"
GUI_CHECK = Path(__file__).with_name("check_unkernel_gui.py").resolve()
NETWORK_CHECK = Path(__file__).with_name("check_unkernel_network.sh").resolve()
EXTENSION_START = "Starting the optional networking check"
BOOT_ID = r"([0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12})"
POLICY_PATHS = ("config/filesystem.rego", "config-network/websocket.rego")


def guide_commands(markdown):
    sections = re.split(r"^## Optional\b[^\n]*$", markdown, flags=re.MULTILINE)
    if len(sections) != 2:
        raise ValueError("Expected the base steps followed by the optional networking section")

    commands = [
        """cleanup() {
          if [[ -f compose.yaml ]]; then
            local configs=(-f compose.yaml)
            if [[ -f compose.network.yaml ]]; then configs+=(-f compose.network.yaml); fi
            if [[ -f compose.proxy.yaml ]]; then configs+=(-f compose.proxy.yaml); fi
            if [[ -f compose.check.yaml ]]; then configs+=(-f compose.check.yaml); fi
            docker compose "${configs[@]}" down --volumes --remove-orphans >&2
          fi
        }
        trap cleanup EXIT""",
    ]
    for index, section in enumerate(sections):
        blocks = re.findall(r"^```([^\n]*)\n(.*?)^```[ \t]*$", section, re.MULTILINE | re.DOTALL)
        if index == 0 and sum(language == "dockerfile" for language, _ in blocks) != 1:
            raise ValueError("Expected one Dockerfile in the base tutorial")
        if sum(language == "rego" for language, _ in blocks) != 1:
            raise ValueError(f"Expected one Rego policy for {POLICY_PATHS[index]}")
        if index == 1:
            commands.append(
                '[[ $(docker compose ps --status running --services) == mcp ]] || '
                '{ echo "The base tutorial must run with only the mcp service" >&2; exit 1; }'
            )
            commands.append(f'python3 {shlex.quote(str(GUI_CHECK))} "$api" "$gui_id" guest-screen.png >&2')
            commands.append(f"echo {shlex.quote(EXTENSION_START)}")
        for language, body in blocks:
            if language == "bash":
                commands.append(body)
            elif language == "dockerfile":
                commands.append(f"printf %s {shlex.quote(body)} > Dockerfile")
            elif language == "rego":
                commands.append(f"printf %s {shlex.quote(body)} > {POLICY_PATHS[index]}")
    commands.append(f"source {shlex.quote(str(NETWORK_CHECK))} >&2")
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

    base, _, extension = result.stdout.partition(EXTENSION_START + "\n")
    if "Linux aarch64" not in base.splitlines():
        raise SystemExit("The base tutorial did not print the Linux guest architecture")
    boot = re.search(rf"^Saved boot {BOOT_ID}$", base, re.MULTILINE)
    if not boot or f"\n{boot[1]}\nhello from the saved VM\n" not in base:
        raise SystemExit("The relay-free guest must restore its saved boot ID and /tmp/note")
    network_boot = re.search(rf"^Saved networked boot {BOOT_ID}$", extension, re.MULTILINE)
    restored = extension.rstrip().splitlines()[-2:]
    if (
        not network_boot
        or len(restored) != 2
        or restored[0] != network_boot[1]
        or not re.match(r"^tree v[0-9]+\.", restored[1])
    ):
        raise SystemExit("The optional guest must restore its own boot ID and run the installed package")


if __name__ == "__main__":
    main()
