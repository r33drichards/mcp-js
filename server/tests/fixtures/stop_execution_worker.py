"""Launch the real stdio worker and stop the first child on the test's signal."""

import os
from pathlib import Path
import subprocess
import sys
import time


stop = Path(sys.argv[1])
command = sys.argv[2:]
if stop.exists():
    os.execv(command[0], command)

with subprocess.Popen(command) as child:
    while child.poll() is None and not stop.exists():
        time.sleep(0.01)
    if child.poll() is None:
        child.kill()
    child.wait()
