"""Detached helper for DockLiner self update.

Usage: python scripts/self_update.py <upstream-ref> <server-pid>

Runs outside the web server process so the reload triggered by new files
can't interrupt it. Writes progress into logs/self_update.json.
"""
import json
import os
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STATE_FILE = ROOT / "logs" / "self_update.json"
UPSTREAM = sys.argv[1] if len(sys.argv) > 1 else "origin/main"
SERVER_PID = int(sys.argv[2]) if len(sys.argv) > 2 else 0

# Files that live outside the auto-reloaded app/ folder but need a full restart.
FULL_RESTART_FILES = {"main.py"}


def git(*args, timeout=120):
    return subprocess.run(["git", *args], cwd=str(ROOT), capture_output=True, text=True,
                          encoding="utf-8", errors="replace", timeout=timeout)


def load_state():
    try:
        return json.loads(STATE_FILE.read_text(encoding="utf-8"))
    except Exception:
        return {"log": []}


def save_state(state):
    STATE_FILE.parent.mkdir(parents=True, exist_ok=True)
    tmp = STATE_FILE.with_suffix(".tmp")
    tmp.write_text(json.dumps(state, indent=2), encoding="utf-8")
    os.replace(tmp, STATE_FILE)


def log(state, line):
    state.setdefault("log", []).append(f"{datetime.now().strftime('%H:%M:%S')} {line}")
    save_state(state)


def fail(state, msg):
    state["state"] = "error"
    state["error"] = msg
    log(state, f"ERROR: {msg}")
    sys.exit(1)


def restart_service(service):
    if os.name == "nt":
        for cmd in (["nssm", "restart", service], ["powershell", "-NoProfile", "-Command", f"Restart-Service {service}"]):
            try:
                if subprocess.run(cmd, capture_output=True, timeout=60).returncode == 0:
                    return True
            except Exception:
                continue
        return False
    try:
        return subprocess.run(["systemctl", "restart", service], capture_output=True, timeout=60).returncode == 0
    except Exception:
        return False


def restart_process():
    subprocess.Popen([sys.executable, str(ROOT / "scripts" / "restart.py"), str(SERVER_PID)],
                     cwd=str(ROOT), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                     **({"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP | subprocess.CREATE_NO_WINDOW}
                        if os.name == "nt" else {"start_new_session": True}))


def reset_keep_env(target):
    """Like `git reset --hard target`, but never writes .env."""
    keep = set(git("ls-tree", "-r", "--name-only", "-z", target).stdout.split("\0"))
    old = [p for p in git("ls-files", "-z").stdout.split("\0") if p]
    r = git("reset", "-q", target)
    if r.returncode != 0:
        return r
    r = git("checkout", "-q", "--", ".", ":(exclude).env")
    if r.returncode != 0:
        return r
    for rel in old:  # files the old version tracked but target doesn't
        if rel == ".env" or rel in keep:
            continue
        p = ROOT / rel
        try:
            p.unlink()
            parent = p.parent
            while parent != ROOT and not any(parent.iterdir()):
                parent.rmdir()
                parent = parent.parent
        except OSError:
            pass
    return r


def ff_keep_env(upstream):
    """Fast-forward to upstream like `git merge --ff-only`, but never write .env."""
    if git("merge-base", "--is-ancestor", "HEAD", upstream).returncode != 0:
        return subprocess.CompletedProcess([], 1, "", "not a fast-forward")
    diff = git("diff", "--name-status", "-z", "--no-renames", "HEAD", upstream).stdout.split("\0")
    pairs = [(diff[i], diff[i + 1]) for i in range(0, len(diff) - 1, 2)]
    for status, path in pairs:
        if path == ".env":
            continue
        r = git("rm", "-q", "--", path) if status == "D" else git("checkout", upstream, "--", path)
        if r.returncode != 0:
            return r
    git("reset", "-q", "--soft", upstream)          # move HEAD only
    return git("reset", "-q", upstream, "--", ".env")  # index only; the file stays as it is


def main():
    state = load_state()
    env_path = ROOT / ".env"
    env_backup = env_path.read_bytes() if env_path.exists() else None
    old_head = git("rev-parse", "HEAD").stdout.strip()

    def put_env_back():
        # Only if it differs, and atomically: .env must never be seen empty or half-written.
        if env_backup is None:
            return
        try:
            if env_path.read_bytes() == env_backup:
                return
        except OSError:
            pass
        tmp = env_path.with_name(".env.restore")
        tmp.write_bytes(env_backup)
        for _ in range(20):  # the rename can briefly fail on Windows while a reader has .env open
            try:
                os.replace(tmp, env_path)
                return
            except OSError:
                time.sleep(0.1)
        env_path.write_bytes(env_backup)

    # .env (users/password hashes, port, DB settings) must never be swapped out on
    # disk, not even briefly: the running server auto-reloads while files change
    # and would come up with the repository's default .env (default password).
    # So .env is excluded from the stash and stays in place during the merge.
    not_env = [".", ":(exclude).env"]
    dirty = bool(git("status", "--porcelain", "--untracked-files=no", "--", *not_env).stdout.strip())
    stashed = False
    if dirty:
        r = git("stash", "push", "-m", f"dockliner-self-update {datetime.now().isoformat()}", "--", *not_env)
        if r.returncode != 0:
            fail(state, "could not stash local changes: " + (r.stderr or r.stdout).strip())
        stashed = "No local changes" not in r.stdout
        if stashed:
            log(state, "stashed local edits (.env left in place)")

    if git("diff", "--quiet", "HEAD", UPSTREAM, "--", ".env").returncode != 0:
        # The update changes the repository's .env: fast-forward every other file
        # and move HEAD, without ever writing to .env on disk.
        r = ff_keep_env(UPSTREAM)
    else:
        r = git("merge", "--ff-only", UPSTREAM)
    if r.returncode != 0:
        put_env_back()
        if stashed:
            git("stash", "pop")
        fail(state, "fast-forward failed: " + (r.stderr or r.stdout).strip()[:800])
    put_env_back()

    if stashed:
        p = git("stash", "pop")
        if p.returncode != 0:
            # Keep the new code clean; the user's edits stay safe in the stash.
            reset_keep_env("HEAD")
            put_env_back()
            log(state, "local edits conflicted with the update; they were kept in `git stash list`")
        else:
            log(state, "restored local edits")

    put_env_back()

    new_head = git("rev-parse", "HEAD").stdout.strip()
    changed = set(git("diff", "--name-only", old_head, new_head).stdout.split())
    state["state"] = "applied"
    state["to_commit"] = new_head[:7]
    log(state, f"now at {new_head[:7]}; restarting server")

    service = os.environ.get("DOCKLINER_SERVICE", "")
    # On Windows uvicorn's reloader stops its worker with CTRL_C_EVENT, which
    # never arrives when the server has no console (background, nssm service),
    # leaving the reloader hung. So Windows always gets a full restart.
    if os.name == "nt" or changed & FULL_RESTART_FILES:
        if not (service and restart_service(service)):
            restart_process()
    else:
        # main.py runs uvicorn with reload=True watching app/, so touching a
        # module restarts the worker cleanly without killing the process tree.
        time.sleep(0.3)
        os.utime(ROOT / "app" / "main.py", None)


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as e:  # pragma: no cover - last resort reporting
        st = load_state()
        st["state"] = "error"
        st.setdefault("log", []).append(f"ERROR: {type(e).__name__}: {e}")
        save_state(st)
