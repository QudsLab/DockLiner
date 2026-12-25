"""Work that runs in the background (builds, deploys, backups, downloads, upgrades) and how to stop it.

A job belongs to the thread that does the work. Stopping it sets a flag and ends the command it is
running; the work then sees `Stopped` raised at its next step and tidies up. Steps that would do
damage when cut short run inside `shield()`: the stop waits until they are over.
"""
import subprocess
import threading
import time
import uuid
from contextlib import contextmanager, nullcontext
from datetime import datetime
from typing import Any, Callable, Dict, List, Optional

import psutil

FINAL = ("success", "error", "stopped")  # an operation with one of these has ended

# What the user is told before stopping.
_EFFECT = {
    "build": "The app keeps running the version it has now.",
    "pull": "The app keeps running the version it has now.",
    "deploy": "The version that ran before stays, or is put back if it was already being replaced.",
    "update": "The version that ran before stays, or is put back if it was already being replaced.",
    "create": "The project stays in the list, but its app is not started.",
    "backup": "The unfinished backup is removed and the app goes on.",
    "restore": "Nothing changes if the app is not being replaced yet. Once it is, the restore first finishes, because half a restore would damage the data.",
    "start": "Containers that already started keep running.",
    "restart": "The app may stay down until you start it again.",
    "stop": "Some containers may still be running.",
    "delete": "The project is not deleted.",
    "command": "What the command already did stays, and it may go on inside the container.",
    "image": "The part that is already downloaded is not used.",
    "move": "DockLiner goes on with the local file. Nothing in it was changed.",
    "download": "The unfinished download is removed.",
    "upgrade": "DockLiner stays on the version it has now. Once the new version is being put in place, the upgrade first finishes.",
}


class Stopped(BaseException):
    """The user stopped this job. Not an Exception, so a step's own error handling can't mistake
    it for a failure and carry on with a fallback. tidy: what was changed has been dealt with."""

    def __init__(self, note: str = "", tidy: bool = False):
        super().__init__(note)
        self.note, self.tidy = note, tidy


class Job:
    def __init__(self, key: Any, what: str, op_type: str = "", op_key: str = "", project_id: Optional[int] = None):
        self.id = uuid.uuid4().hex[:12]
        self.key, self.what, self.op_key, self.project_id = key, what, op_key, project_id
        self.op_type = op_type or what.split()[-1].lower()  # "A build" -> build
        self.stoppable = False  # once a thread does its work through this module
        self.started_at = datetime.utcnow().isoformat() + "Z"
        self.stop_event = threading.Event()
        self.stopped_by = ""
        self.shields: List[str] = []
        self.log_status: Optional[Callable[[str, str], None]] = None
        self._procs: List[subprocess.Popen] = []
        self._lock = threading.Lock()

    @property
    def stopping(self) -> bool:
        return self.stop_event.is_set()

    def stop(self, by: str) -> None:
        with self._lock:
            self.stopped_by = self.stopped_by or by
            self.stop_event.set()
            procs = list(self._procs)
        for p in procs:
            threading.Thread(target=end_tree, args=(p,), daemon=True).start()

    @contextmanager
    def tracked(self, p: subprocess.Popen):
        with self._lock:
            self._procs.append(p)
            late = self.stopping
        if late:  # stopped between the last check and now
            end_tree(p)
        try:
            yield p
        finally:
            with self._lock:
                self._procs.remove(p)

    def public(self) -> Dict[str, Any]:
        return {"id": self.id, "what": self.what, "op_type": self.op_type, "op_key": self.op_key, "project_id": self.project_id,
                "started_at": self.started_at, "stopping": self.stopping, "stoppable": self.stoppable,
                "effect": _EFFECT.get(self.op_type, ""),
                "waiting_for": self.shields[-1] if self.stopping and self.shields else ""}


_jobs: Dict[Any, Job] = {}
_jobs_lock = threading.Lock()
_here = threading.local()


def claim(key: Any, what: str, op_type: str = "", op_key: str = "", project_id: Optional[int] = None) -> Optional[str]:
    """Register a job; returns what is already running under this key if there is one."""
    with _jobs_lock:
        if key in _jobs:
            return _jobs[key].what
        _jobs[key] = Job(key, what, op_type, op_key, project_id)
        return None


def release(key: Any) -> None:
    with _jobs_lock:
        _jobs.pop(key, None)


def get(key: Any) -> Optional[Job]:
    return _jobs.get(key)


def active() -> List[Job]:
    with _jobs_lock:
        return list(_jobs.values())


def find(job_id: str) -> Optional[Job]:
    return next((j for j in active() if j.id == job_id or (j.op_key and j.op_key == job_id)), None)


# ---------- inside the working thread ----------

@contextmanager
def running(job: Optional[Job]):
    """This thread does the work of `job` from here on."""
    before = current()
    _here.job = job
    if job:
        job.stoppable = True
    try:
        yield job
    finally:
        _here.job = before


def current() -> Optional[Job]:
    return getattr(_here, "job", None)


def check() -> None:
    """Raise Stopped when the user stopped the job of this thread."""
    job = current()
    if job and job.stopping and not job.shields:
        raise Stopped()


@contextmanager
def shield(step: str):
    """This step must not be cut short."""
    job = current()
    if not job:
        yield
        return
    job.shields.append(step)
    try:
        yield
    finally:
        job.shields.pop()


def sleep(seconds: float) -> None:
    job = current()
    if job and not job.shields:
        job.stop_event.wait(seconds)
        check()
    else:
        time.sleep(seconds)


def end_tree(p: subprocess.Popen, patience: float = 8) -> None:
    """End a command and everything it started: `docker compose build` runs plugins of its own."""
    try:
        parent = psutil.Process(p.pid)
        procs = parent.children(recursive=True) + [parent]
    except psutil.Error:
        return
    for x in procs:
        try:
            x.terminate()
        except psutil.Error:
            pass

    def alive() -> List[psutil.Process]:
        out = []
        for x in procs:
            try:
                if x.is_running() and x.status() != psutil.STATUS_ZOMBIE:
                    out.append(x)
            except psutil.Error:
                pass
        return out

    # Only looks: waiting for them here could take the exit code away from the working thread.
    end = time.monotonic() + patience
    while alive() and time.monotonic() < end:
        time.sleep(0.1)
    for x in alive():
        try:
            x.kill()
        except psutil.Error:
            pass


def stoppable(p: subprocess.Popen):
    """Context for a command started by the caller: a stop ends it, and Stopped comes at the next check()."""
    job = current()
    return job.tracked(p) if job and not job.shields else nullcontext(p)


def run(cmd, timeout: Optional[float] = None, capture_output: bool = False, **kw) -> subprocess.CompletedProcess:
    """subprocess.run that ends when the job of this thread is stopped."""
    check()
    job = current()
    if not job or job.shields:
        return subprocess.run(cmd, timeout=timeout, capture_output=capture_output, **kw)
    if capture_output:
        kw["stdout"] = kw["stderr"] = subprocess.PIPE
    p = subprocess.Popen(cmd, **kw)
    with job.tracked(p):
        try:
            out, err = p.communicate(timeout=timeout)
        except BaseException:
            end_tree(p, 2)
            p.communicate()
            raise
    check()
    return subprocess.CompletedProcess(cmd, p.returncode, out, err)


def stream(cmd, cwd: str, on_line: Callable[[str], None]) -> int:
    """Run a command and pass on its output line by line; returns the exit code."""
    check()
    p = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, encoding="utf-8", errors="replace")

    def read() -> None:
        for raw in p.stdout:
            for line in raw.rstrip("\n").split("\r"):
                if line:
                    on_line(line)
        p.wait()

    with stoppable(p):
        read()
    check()
    return p.returncode


def do(key: Any, fn: Callable, *args) -> None:
    """Thread target: run fn(*args) as the claimed job, note a stop, and free the key, whatever happens."""
    job = get(key)
    try:
        with running(job):
            fn(*args)
    except Stopped as s:
        if job and job.log_status:
            job.log_status("stopped", f"[STOPPED] stopped by {job.stopped_by or 'the user'}. {s.note}".strip())
    finally:
        release(key)
