"""Prove a graphical guest can resume and receive input in a new Code Mode exec."""

import json
import re
import sys
import time
from urllib.parse import urlencode
from urllib.request import Request, urlopen


COMMON = """
const options = { ...vmOptions, display: { width: 640, height: 480 } };
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
async function waitFor(check, message) {
  const deadline = Date.now() + 10000;
  while (Date.now() < deadline) {
    const value = check();
    if (value) return value;
    await sleep(20);
  }
  throw new Error(message);
}
function readOutput(pty) {
  const decoder = new TextDecoder();
  let text = "";
  void (async () => {
    const reader = pty.output.getReader();
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        text += decoder.decode(value, { stream: true });
      }
    } catch (error) {
      text += String(error);
    } finally {
      reader.releaseLock();
    }
  })();
  return () => text;
}
function inputOpen(vm) {
  return vm.evdev.keyboardOpen && vm.evdev.mouseOpen;
}
function testFrame(vm) {
  const frame = vm.frame();
  // Glimmer's test pattern has a red swatch at (2, 2).
  const offset = (2 * 640 + 2) * 4;
  return frame?.width === 640 && frame.height === 480 &&
    frame.data[offset] === 255 && frame.data[offset + 1] === 0 && frame.data[offset + 2] === 0;
}
"""

SAVE = COMMON + """
const vm = await unkernel.createKernel(options);
try {
  const gui = await vm.spawn("glimmer", ["--test", "300", "--no-sound"], { detachable: true });
  if (!gui.sessionId) throw new Error("Glimmer did not get a detachable PTY");
  const output = readOutput(gui);
  await waitFor(() => output().includes("glimmer: test ready") && inputOpen(vm) && testFrame(vm),
    "Glimmer did not open input devices and draw its test pattern");
  await fs.mkdir("/work", { recursive: true });
  await vm.snapshot({ commit(snapshot) {
    if (!snapshot.ttys.some(tty => tty.id === gui.sessionId && tty.pid === gui.pid)) {
      throw new Error("Snapshot did not retain the Glimmer PTY");
    }
    return fs.writeFile(checkpointFile, unkernel.encodeSnapshot(snapshot));
  } });
} finally {
  vm.stop();
  await vm.exited;
}
"""

RESTORE = COMMON + r"""
const snapshot = unkernel.decodeSnapshot(await fs.readFile(checkpointFile));
if (snapshot.ttys.length !== 1) throw new Error("Expected one saved Glimmer PTY");
const saved = snapshot.ttys[0];
const vm = await unkernel.createKernel({ ...options, restore: snapshot });
try {
  // Do not start another guest program. Listen only to new output from the saved process.
  const gui = await vm.attach(saved, { replay: false });
  if (gui.pid !== saved.pid || gui.sessionId !== saved.id) throw new Error("Glimmer identity changed");
  const output = readOutput(gui);
  await waitFor(() => inputOpen(vm) && testFrame(vm), "Restored display or input devices did not come back");

  const input = vm.evdev;
  if (![input.key(30, true), input.key(30, false), input.move(5, -3),
        input.button(272, true), input.button(272, false)].every(Boolean)) {
    throw new Error("Restored virtual device rejected an event");
  }
  const events = () => output().split("\n").slice(0, -1)
    .filter(line => /^glimmer: event event\d+ EV_(KEY|REL) /.test(line));
  await waitFor(() => events().length >= 6, "Resumed Glimmer did not report the injected events");
  for (const line of events()) console.log(line.trim());
} finally {
  vm.stop();
  await vm.exited;
}
"""


def request(url, data=None):
    headers = {"Content-Type": "application/javascript"} if data is not None else {}
    with urlopen(Request(url, data=data, headers=headers), timeout=15) as response:
        return json.load(response)


def run(api, code, **query):
    execution = request(f"{api}/exec?{urlencode(query)}", code.encode())["execution_id"]
    deadline = time.monotonic() + 125
    while time.monotonic() < deadline:
        status = request(f"{api}/executions/{execution}")
        if status["status"] not in ("queued", "running"):
            output = request(f"{api}/executions/{execution}/output")["data"]
            assert status["status"] == "completed", (status, output)
            return execution, status, output
        time.sleep(0.2)
    raise AssertionError(f"Execution {execution} did not finish")


def check_restored_input(api):
    first, saved, _ = run(api, SAVE, session="unkernel-restored-input")
    second, _, output = run(api, RESTORE, fs=saved["fs"])
    assert first != second, "The restore must be a separate execution"

    events = {}
    for device, event in re.findall(r"glimmer: event (event\d+) (EV_(?:KEY|REL) \d+ -?\d+)", output):
        events.setdefault(device, []).append(event)
    expected = [
        ["EV_KEY 30 1", "EV_KEY 30 0"],
        ["EV_REL 0 5", "EV_REL 1 -3", "EV_KEY 272 1", "EV_KEY 272 0"],
    ]
    assert sorted(events.values()) == sorted(expected), events
    print("Restored Glimmer's framebuffer and verified keyboard, mouse motion and click in a second exec")


if __name__ == "__main__":
    check_restored_input(sys.argv[1])
