"""silent.py UID: runs "running-services restart" on a terminal while the systemd socket of the user UID
accepts connections and stays silent. Fails if that takes long or if a program of the user can reach the
terminal of root."""
import os
import pathlib
import pty
import select
import shutil
import socket
import sys
import time

LIMIT = 45
uid = int(sys.argv[1])
runtime = pathlib.Path(f"/run/user/{uid}")
(runtime / "systemd").mkdir(parents=True)
server = socket.socket(socket.AF_UNIX)
server.bind(str(runtime / "systemd/private"))
server.listen(64)
for path in (runtime, runtime / "systemd", runtime / "systemd/private"):
    os.chown(path, uid, uid)

os.environ["ROOT_ONLY"] = "1"
start = time.monotonic()
child, terminal = pty.fork()
if child == 0:
    os.execv("/usr/lib/wallarium/running-services", ["running-services", "restart"])
seen, problems = False, set()
while time.monotonic() - start < LIMIT:
    if select.select([terminal], [], [], 0.05)[0]:
        try:
            os.read(terminal, 4096)
        except OSError:
            break
    for process in pathlib.Path("/proc").glob("[0-9]*"):
        try:
            if process.stat().st_uid != uid or (process / "comm").read_text() != "systemctl\n":
                continue
            seen = True
            if (process / "stat").read_text().rsplit(")", 1)[1].split()[4] != "0":
                problems.add("a program of the user has the terminal of root")
            if any("/pts/" in os.readlink(link) for link in (process / "fd").iterdir()):
                problems.add("a program of the user has the terminal of root open")
            if b"ROOT_ONLY" in (process / "environ").read_bytes():
                problems.add("a program of the user has the environment of root")
        except OSError:
            pass
else:
    problems.add(f"not finished after {LIMIT} seconds")
shutil.rmtree(runtime)
if not seen:
    problems.add("nothing was asked as the user")
print(f"{time.monotonic() - start:.0f} s", *sorted(problems), sep="\n")
sys.exit(bool(problems))
