"""Git-based self update for DockLiner.

Flow (POST /api/system/update):
  1. ``git fetch`` and compare HEAD with the upstream branch.
  2. If requirements.txt changes upstream, ``pip install`` the new list first,
     while the current code keeps serving.
  3. Hand off to ``scripts/self_update.py`` in a detached process. It stashes
     local edits, fast-forwards, restores them and ``.env``, then triggers a
     restart. Running it detached means the uvicorn reload that the new files
     cause cannot kill the update halfway through.
  4. The browser polls ``/api/ping`` until ``boot_id`` changes, then reloads.

State is persisted in ``logs/self_update.json`` so the restarted process can
still report how the update went.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from datetime import datetime
from pathlib import Path
from typing import Any, Dict, List, Optional

from app.core.config import settings
from app.services import jobs

ROOT = Path(__file__).resolve().parent.parent.parent
STATE_FILE = ROOT / "logs" / "self_update.json"
HELPER = ROOT / "scripts" / "self_update.py"

# Changes on every process start; the UI uses it to notice the restart finished.
BOOT_ID = uuid.uuid4().hex[:12]
BOOT_AT = datetime.utcnow().isoformat() + "Z"


def _git(*args: str, timeout: int = 60) -> subprocess.CompletedProcess:
    return jobs.run(
        ["git", *args], cwd=str(ROOT), capture_output=True, text=True,
        encoding="utf-8", errors="replace", timeout=timeout,
    )


def _out(*args: str, timeout: int = 60) -> str:
    r = _git(*args, timeout=timeout)
    return r.stdout.strip() if r.returncode == 0 else ""


def own_service() -> str:
    """The service DockLiner runs as, "" when it isn't one. On Linux systemd is asked: the
    name in .env can be wrong, and restarting a name that doesn't exist does nothing."""
    if os.name == "nt":
        return os.environ.get("DOCKLINER_SERVICE", "")
    try:
        unit = Path("/proc/self/cgroup").read_text().strip().splitlines()[-1].rsplit("/", 1)[-1]
        if unit.endswith(".service"):
            r = subprocess.run(["systemctl", "show", "-p", "MainPID", "--value", unit], capture_output=True, text=True, timeout=10)
            if r.stdout.strip() in (str(os.getpid()), str(os.getppid())):  # the reloader is the parent
                return unit[:-len(".service")]
    except Exception:
        pass
    return ""


class SelfUpdateService:
    _lock = threading.Lock()
    _check_cache: Dict[str, Any] = {}
    _check_at: float = 0.0

    # ---------- state ----------

    @staticmethod
    def _read_state() -> Dict[str, Any]:
        try:
            return json.loads(STATE_FILE.read_text(encoding="utf-8"))
        except Exception:
            return {"state": "idle", "log": []}

    @staticmethod
    def _write_state(state: Dict[str, Any]) -> None:
        STATE_FILE.parent.mkdir(parents=True, exist_ok=True)
        tmp = STATE_FILE.with_suffix(".tmp")
        tmp.write_text(json.dumps(state, indent=2), encoding="utf-8")
        os.replace(tmp, STATE_FILE)

    @classmethod
    def _log(cls, state: Dict[str, Any], line: str) -> None:
        state.setdefault("log", []).append(f"{datetime.now().strftime('%H:%M:%S')} {line}")
        cls._write_state(state)

    @classmethod
    def status(cls) -> Dict[str, Any]:
        st = cls._read_state()
        # The helper applied the update and this is the fresh process: finished.
        if st.get("state") == "applied" and st.get("from_boot_id") != BOOT_ID:
            st["state"] = "done"
            st["result"] = "updated"
            st.setdefault("log", []).append(f"{datetime.now().strftime('%H:%M:%S')} server restarted on the new version")
            cls._write_state(st)
        # A run that says "running" but whose helper died long ago is stale.
        if st.get("state") in ("running", "restarting", "applied"):
            started = st.get("started_ts") or 0
            if time.time() - started > 900:
                st["state"] = "error"
                st.setdefault("log", []).append("update timed out")
        st["boot_id"] = BOOT_ID
        st["current_commit"] = _out("rev-parse", "--short", "HEAD")
        return st

    # ---------- inspection ----------

    @staticmethod
    def is_git_checkout() -> bool:
        return (ROOT / ".git").exists()

    @classmethod
    def info(cls) -> Dict[str, Any]:
        """Cheap local info (no network)."""
        if not cls.is_git_checkout():
            return {"git": False}
        commit, date, subject = (_out("log", "-1", "--format=%h%n%cI%n%s").split("\n", 2) + ["", "", ""])[:3]
        return {"git": True, "branch": _out("rev-parse", "--abbrev-ref", "HEAD"),
                "commit": commit, "commit_date": date, "commit_subject": subject}

    @classmethod
    def _upstream(cls) -> str:
        up = _out("rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}")
        if up:
            return up
        branch = _out("rev-parse", "--abbrev-ref", "HEAD") or "main"
        return f"origin/{branch}"

    @classmethod
    def check(cls, fetch: bool = True, max_age: int = 60) -> Dict[str, Any]:
        if not cls.is_git_checkout():
            return {
                "git": False, "update_available": False,
                "message": "DockLiner is not running from a git checkout, so it can't update itself. Reinstall with the setup script.",
            }
        if fetch and cls._check_cache and time.time() - cls._check_at < max_age:
            return cls._check_cache

        fetch_error = ""
        if fetch:
            r = _git("fetch", "--quiet", "--prune", "origin", timeout=90)
            if r.returncode != 0:
                fetch_error = (r.stderr or r.stdout).strip()[:500]

        upstream = cls._upstream()
        behind = ahead = 0
        counts = _out("rev-list", "--left-right", "--count", f"HEAD...{upstream}")
        if counts:
            try:
                ahead, behind = (int(x) for x in counts.split())
            except ValueError:
                pass
        commits: List[Dict[str, str]] = []
        if behind:
            for line in _out("log", "--format=%h%x1f%s%x1f%cI", f"HEAD..{upstream}", "-n", "30").splitlines():
                parts = line.split("\x1f")
                if len(parts) == 3:
                    commits.append({"sha": parts[0], "subject": parts[1], "date": parts[2]})
        # Porcelain lines are "XY path"; don't strip, the leading space is part of XY.
        status_out = _git("status", "--porcelain", "--untracked-files=no").stdout
        dirty = [l[3:] for l in status_out.splitlines() if l.strip()]
        changed = _out("diff", "--name-only", "HEAD", upstream).splitlines() if behind else []

        result = {
            **cls.info(),
            "upstream": upstream,
            "remote_commit": _out("rev-parse", "--short", upstream),
            "behind": behind,
            "ahead": ahead,
            "update_available": behind > 0,
            "commits": commits,
            "dirty_files": dirty,
            "requirements_changed": "requirements.txt" in changed,
            "fetch_error": fetch_error,
            "checked_at": datetime.utcnow().isoformat() + "Z",
        }
        if fetch:
            cls._check_cache, cls._check_at = result, time.time()
        return result

    # ---------- update ----------

    @classmethod
    def start(cls) -> Dict[str, Any]:
        if not cls._lock.acquire(blocking=False):
            return {"ok": False, "detail": "An update is already running."}
        current = cls._read_state()
        if current.get("state") in ("running", "restarting", "applied") and time.time() - (current.get("started_ts") or 0) < 900:
            cls._lock.release()
            return {"ok": False, "detail": "An update is already running."}
        state = {
            "state": "running",
            "started_at": datetime.utcnow().isoformat() + "Z",
            "started_ts": time.time(),
            "from_boot_id": BOOT_ID,
            "log": [],
        }
        cls._write_state(state)
        jobs.claim("upgrade", "The DockLiner upgrade", op_key="upgrade")
        threading.Thread(target=jobs.do, args=("upgrade", cls._run, state), daemon=True).start()
        return {"ok": True, "boot_id": BOOT_ID}

    @classmethod
    def _fail(cls, state: Dict[str, Any], msg: str) -> None:
        state["state"] = "error"
        cls._log(state, f"ERROR: {msg}")
        try:
            from scripts import upgrade_tools
            msg += "\nLog file: " + upgrade_tools.write_log(ROOT, state["log"])
        except Exception:
            pass
        state["error"] = msg
        cls._write_state(state)

    @classmethod
    def _backup(cls, state: Dict[str, Any], commit: str, upstream: str, keep: int = 5) -> bool:
        """Same layout as upgrade.sh: backups/upgrade_<time>/ with the code, .env, SQLite db, commit id."""
        import shutil
        import sqlite3
        try:
            dest = ROOT / "backups" / f"upgrade_{datetime.now().strftime('%Y%m%d_%H%M%S')}"
            dest.mkdir(parents=True, exist_ok=True)
            os.chmod(dest, 0o700)
            shutil.copy2(ROOT / "scripts" / "upgrade_tools.py", dest)
            from scripts import upgrade_tools
            upgrade_tools.save(ROOT, dest, upstream)
            (dest / "previous_commit").write_text(_out("rev-parse", "HEAD") or commit, encoding="utf-8")
            env_file = Path(os.environ.get("DOCKLINER_ENV_FILE") or (ROOT / ".env"))
            if not env_file.is_absolute():
                env_file = ROOT / env_file
            if env_file.exists():
                shutil.copy2(env_file, dest / ".env")
            from app.core.db import DATABASE_URL
            if str(DATABASE_URL).startswith("sqlite:///"):
                db_path = Path(str(DATABASE_URL)[len("sqlite:///"):])
                if not db_path.is_absolute():
                    db_path = ROOT / db_path
                if db_path.exists():
                    src, dst = sqlite3.connect(str(db_path)), sqlite3.connect(str(dest / "dockliner.db"))
                    with dst:
                        src.backup(dst)
                    src.close(); dst.close()
                    (dest / "db_path").write_text(str(db_path), encoding="utf-8")
            else:  # an update never changes the server's tables by itself, so this copy is only for safety
                from app.services import db_move
                db_move.to_file(dest / "dockliner.db")
            cls._log(state, f"backup saved to backups/{dest.name}")
            old = sorted((ROOT / "backups").glob("upgrade_*"), reverse=True)[keep:]
            for o in old:
                shutil.rmtree(o, ignore_errors=True)
            state["backup"] = str(dest)
            return True
        except Exception as e:
            cls._fail(state, f"backup failed, so nothing was updated: {e}")
            return False

    @staticmethod
    def _start_outside_service(helper: List[str], service: str) -> bool:
        """systemd kills everything a service started when it restarts it, the update helper
        too. As a unit of its own it survives, and can go back if the new version fails."""
        import shutil
        if os.name == "nt" or not service or not shutil.which("systemd-run"):
            return False
        keep = [f"--setenv={k}={v}" for k, v in os.environ.items()
                if k in ("PATH", "HOME", "LANG", "PYTHONPATH", "VIRTUAL_ENV") and v] + [f"--setenv=DOCKLINER_SERVICE={service}"]
        try:
            r = subprocess.run(["systemd-run", "--quiet", "--collect", f"--unit=dockliner-update-{int(time.time())}",
                                "--property=KillMode=process",  # a server it had to start itself must outlive it
                                f"--working-directory={ROOT}", *keep, "--", *helper], capture_output=True, timeout=20)
            return r.returncode == 0
        except Exception:
            return False

    @classmethod
    def _pip_install(cls, state: Dict[str, Any], upstream: str) -> bool:
        reqs = _git("show", f"{upstream}:requirements.txt")
        if reqs.returncode != 0:
            cls._log(state, "requirements.txt not found upstream; skipping dependency install")
            return True
        with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False, encoding="utf-8") as f:
            f.write(reqs.stdout)
            req_path = f.name
        try:
            base = [sys.executable, "-m", "pip", "install", "--disable-pip-version-check", "-q", "-r", req_path]
            cls._log(state, "installing updated Python dependencies...")
            r = subprocess.run(base, capture_output=True, text=True, timeout=900)
            if r.returncode != 0 and "externally-managed" in (r.stderr + r.stdout):
                r = subprocess.run(base + ["--break-system-packages"], capture_output=True, text=True, timeout=900)
            if r.returncode != 0:
                cls._fail(state, "pip install failed:\n" + (r.stderr or r.stdout)[-1500:])
                return False
            cls._log(state, "dependencies installed")
            return True
        finally:
            try:
                os.unlink(req_path)
            except OSError:
                pass

    @classmethod
    def _run(cls, state: Dict[str, Any]) -> None:
        try:
            cls._log(state, "checking for updates...")
            info = cls.check(fetch=True, max_age=0)
            if info.get("fetch_error"):
                return cls._fail(state, f"git fetch failed: {info['fetch_error']}")
            if not info.get("update_available"):
                state["state"] = "done"
                state["result"] = "up_to_date"
                return cls._log(state, "already up to date")
            if info.get("ahead"):
                return cls._fail(state, f"this install has {info['ahead']} local commit(s) not on {info['upstream']}; resolve them manually with git.")

            upstream = info["upstream"]
            state["from_commit"] = info.get("commit")
            state["to_commit"] = info.get("remote_commit")
            cls._log(state, f"updating {info.get('commit')} -> {info.get('remote_commit')} ({info['behind']} commit(s))")

            if not cls._backup(state, info.get("commit") or "", upstream):
                return

            if info.get("requirements_changed"):
                jobs.check()
                with jobs.shield("installing packages"):  # cut short, DockLiner may not start again
                    if not cls._pip_install(state, upstream):
                        return
            jobs.check()
            if jobs.current():
                jobs.current().shields.append("putting the new version in place")

            if not HELPER.exists():
                return cls._fail(state, f"missing helper script: {HELPER}")

            state["state"] = "restarting"
            cls._log(state, "applying update and restarting...")
            kwargs: Dict[str, Any] = {"cwd": str(ROOT), "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
            if os.name == "nt":
                kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP | subprocess.CREATE_NO_WINDOW
            else:
                kwargs["start_new_session"] = True
            host = str(settings.HOST or "").split(",")[0].strip()
            host = "127.0.0.1" if host in ("", "0.0.0.0", "::") else f"[{host}]" if ":" in host else host
            state["ping"] = f"http://{host}:{os.environ.get('DOCKLINER_PORT') or settings.PORT}/api/ping"
            state["requirements_changed"] = bool(info.get("requirements_changed"))
            cls._write_state(state)
            helper = [sys.executable, str(HELPER), upstream, str(os.getpid())]
            service = own_service()
            if not cls._start_outside_service(helper, service):
                subprocess.Popen(helper, env={**os.environ, "DOCKLINER_SERVICE": service}, **kwargs)
        except jobs.Stopped:
            cls._fail(state, "Stopped. DockLiner stays on the version it had.")
        except Exception as e:
            cls._fail(state, f"{type(e).__name__}: {e}")
        finally:
            cls._check_cache = {}
            cls._lock.release()
