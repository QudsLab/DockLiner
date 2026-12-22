"""Full restart of a DockLiner process started with `python main.py`.

Usage: python scripts/restart.py <server-pid>

<server-pid> is the uvicorn worker. With reload=True its parent is the
reloader running main.py, so the whole tree (reloader + worker) is stopped
before a fresh main.py is launched. With -1, every process running this
folder's main.py is stopped instead (a failed start whose pid is unknown).
"""
import json
import os
import signal
import sys
import time
import subprocess

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TARGET_PID = int(sys.argv[1]) if len(sys.argv) > 1 else 0
SELF_PID = os.getpid()


# --- process table (psutil when installed, otherwise /proc or CIM) ---------------

def _table():
    """{pid: (ppid, cmdline)} for all processes."""
    try:
        import psutil
        out = {}
        for p in psutil.process_iter(["pid", "ppid", "cmdline"]):
            out[p.info["pid"]] = (p.info["ppid"] or 0, " ".join(p.info["cmdline"] or []))
        return out
    except ImportError:
        pass
    out = {}
    if os.name == "nt":
        ps = ("Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,CommandLine"
              " | ConvertTo-Json -Compress")
        r = subprocess.run(["powershell", "-NoProfile", "-NonInteractive", "-Command", ps],
                           capture_output=True, text=True, timeout=60)
        for row in json.loads(r.stdout or "[]"):
            out[int(row["ProcessId"])] = (int(row["ParentProcessId"] or 0), row.get("CommandLine") or "")
        return out
    for d in os.listdir("/proc"):
        if not d.isdigit():
            continue
        try:
            with open(f"/proc/{d}/stat") as f:
                ppid = int(f.read().rsplit(")", 1)[1].split()[1])
            with open(f"/proc/{d}/cmdline", "rb") as f:
                cmd = f.read().replace(b"\0", b" ").decode(errors="replace")
            out[int(d)] = (ppid, cmd)
        except (OSError, ValueError, IndexError):
            continue
    return out


def _alive(pid):
    try:
        import psutil
        return psutil.pid_exists(pid) and psutil.Process(pid).status() != "zombie"
    except ImportError:
        pass
    except Exception:
        return False
    if os.name == "nt":
        r = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"], capture_output=True, text=True)
        return str(pid) in r.stdout
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def _kill(pid, force=False):
    try:
        if os.name == "nt":
            subprocess.run(["taskkill", "/PID", str(pid)] + (["/F"] if force else []),
                           capture_output=True, timeout=30)
        else:
            os.kill(pid, signal.SIGKILL if force else signal.SIGTERM)
    except Exception:
        pass


time.sleep(1)

victims = []
table = {}
# Never stop this script, or the update helper if that is what started it (when the
# Restart button runs this script, its parent is the server worker: that one goes).
# Their children are spared too: on Windows one of them is the console they need.
spare = {SELF_PID}
if TARGET_PID:
    table = _table()
    if TARGET_PID == -1:
        main_py = os.path.normcase(os.path.join(ROOT, "main.py"))
        TARGET_PID = next((pid for pid, (_p, cmd) in table.items()
                           if main_py in os.path.normcase(cmd) and pid != SELF_PID), 0)
    if "self_update.py" in table.get(os.getppid(), (0, ""))[1]:
        spare.add(os.getppid())
    if TARGET_PID in table:
        root = TARGET_PID
        parent = table[TARGET_PID][0]
        if parent in table and "main.py" in table[parent][1]:
            root = parent  # the reloader running main.py
        victims = [root]
        frontier = [root]
        while frontier:  # all descendants
            kids = [pid for pid, (ppid, _c) in table.items() if ppid in frontier and pid not in victims and pid not in spare]
            victims += kids
            frontier = kids

victims = [pid for pid in victims if pid not in spare]
for pid in victims:
    _kill(pid)
deadline = time.time() + 8
while time.time() < deadline and any(_alive(pid) for pid in victims):
    time.sleep(0.5)
for pid in victims:
    if _alive(pid):
        _kill(pid, force=True)
time.sleep(0.5)

# Keep the new server's output (startup errors included) in logs/dockliner.out.
os.makedirs(os.path.join(ROOT, "logs"), exist_ok=True)
out = open(os.path.join(ROOT, "logs", "dockliner.out"), "ab")
kwargs = {"cwd": ROOT, "stdout": out, "stderr": subprocess.STDOUT, "stdin": subprocess.DEVNULL}
if os.name == "nt":
    # A hidden console (not DETACHED_PROCESS): with no console at all, every docker/git
    # command the server runs would open its own visible window, and closing one
    # kills that step (exit 0xc000013a).
    kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP | subprocess.CREATE_NO_WINDOW
else:
    kwargs["start_new_session"] = True
subprocess.Popen([sys.executable, os.path.join(ROOT, "main.py")], **kwargs)
