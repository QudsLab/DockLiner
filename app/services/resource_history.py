"""What the server and its containers used, over the last month.

A thread measures the server every 5 seconds. The last 10 minutes stay in memory for the live
view; every minute the average and the peak are written down. Containers are measured every two
minutes. It has its own small SQLite file, so it never needs a migration of the main database.
"""
import json
import os
import re
import shutil
import sqlite3
import subprocess
import threading
import time
from collections import deque
from contextlib import closing
from pathlib import Path
from typing import Any, Dict, List, Optional

import psutil

from app.core.config import settings

TICK = 5
CONTAINER_EVERY = 120
KEEP_DAYS = 31
RANGES = {"10m": 600, "1h": 3600, "6h": 21600, "24h": 86400, "7d": 7 * 86400, "30d": 30 * 86400}
MAX_POINTS = 360

HOST = ("cpu", "cpu_max", "ram", "ram_max", "disk", "net_in", "net_out", "disk_read", "disk_write", "swap", "load")
CONTAINER = ("cpu", "cpu_max", "ram", "ram_max", "net_in", "net_out", "disk_read", "disk_write")
_PEAKS = {"cpu_max", "ram_max"}

_live: deque = deque(maxlen=600 // TICK)
_started = threading.Lock()
_wake = threading.Event()


def _file() -> Path:
    return Path(settings.LOGS_DIR) / "metrics.db"


def _db() -> sqlite3.Connection:
    con = sqlite3.connect(str(_file()), timeout=10)
    con.execute("PRAGMA synchronous=NORMAL")
    return con


def _create() -> None:
    _file().parent.mkdir(parents=True, exist_ok=True)
    with closing(_db()) as con, con:
        con.execute("PRAGMA journal_mode=WAL")
        con.execute(f"CREATE TABLE IF NOT EXISTS host (ts INTEGER PRIMARY KEY, {' REAL, '.join(HOST)} REAL)")
        con.execute(f"CREATE TABLE IF NOT EXISTS container (name TEXT, ts INTEGER, {' REAL, '.join(CONTAINER)} REAL, PRIMARY KEY (name, ts)) WITHOUT ROWID")
        con.execute("CREATE INDEX IF NOT EXISTS container_ts ON container (ts)")


def _save(table: str, columns: tuple, rows: List[tuple]) -> None:
    with closing(_db()) as con, con:
        con.executemany(f"INSERT OR REPLACE INTO {table} VALUES ({','.join('?' * len(columns))})", rows)


def _prune() -> None:
    with closing(_db()) as con, con:
        for table in ("host", "container"):
            con.execute(f"DELETE FROM {table} WHERE ts < ?", (int(time.time()) - KEEP_DAYS * 86400,))


# ---------- measuring ----------

class _Rates:
    """Turns counters that only grow into bytes per second."""

    def __init__(self) -> None:
        self.last: Dict[str, tuple] = {}

    def __call__(self, key: str, value: Optional[float]) -> Optional[float]:
        now = time.monotonic()
        before = self.last.get(key)
        if value is None:
            return None
        self.last[key] = (now, value)
        if not before or value < before[1] or now <= before[0]:  # first look, or the counter began again
            return None
        return (value - before[1]) / (now - before[0])


def _disk() -> str:
    return str(Path(settings.PROJECTS_DIR).resolve().anchor) if os.name == "nt" else "/"


def _measure(rate: _Rates) -> Dict[str, Optional[float]]:
    def of(fn):
        try:
            return fn()
        except Exception:
            return None
    net, io = of(psutil.net_io_counters), of(psutil.disk_io_counters)
    return {
        "cpu": of(lambda: psutil.cpu_percent(interval=None)), "ram": of(lambda: psutil.virtual_memory().percent),
        "disk": of(lambda: psutil.disk_usage(_disk()).percent), "swap": of(lambda: psutil.swap_memory().percent),
        "load": of(lambda: psutil.getloadavg()[0]),
        "net_in": rate("net_in", net and net.bytes_recv), "net_out": rate("net_out", net and net.bytes_sent),
        "disk_read": rate("disk_read", io and io.read_bytes), "disk_write": rate("disk_write", io and io.write_bytes),
    }


def _mean(values: List[Optional[float]]) -> Optional[float]:
    seen = [v for v in values if v is not None]
    return round(sum(seen) / len(seen), 2) if seen else None


def _peak(values: List[Optional[float]]) -> Optional[float]:
    return max((v for v in values if v is not None), default=None)


def _watch_host() -> None:
    rate, minute, seen, pruned = _Rates(), int(time.time()) // 60, [], 0.0
    psutil.cpu_percent(interval=None)  # the first answer means nothing
    while not _wake.wait(TICK):
        try:
            m = _measure(rate)
            now = int(time.time())
            if now // 60 != minute:
                if seen:
                    get = lambda k: [x[k] for x in seen]
                    row = {k: _mean(get(k)) for k in HOST if k not in _PEAKS}
                    row.update(cpu_max=_peak(get("cpu")), ram_max=_peak(get("ram")))
                    _save("host", ("ts", *HOST), [(minute * 60, *(row[k] for k in HOST))])
                minute, seen = now // 60, []
            seen.append(m)
            _live.append((now, m))
            if time.monotonic() - pruned > 3600 or not pruned:
                pruned = time.monotonic()
                _prune()
        except Exception:
            pass  # a full disk or a locked file: try again at the next minute


_UNITS = {"b": 1, "kb": 1e3, "mb": 1e6, "gb": 1e9, "tb": 1e12, "kib": 1024, "mib": 1024 ** 2, "gib": 1024 ** 3, "tib": 1024 ** 4}


def to_bytes(text: str) -> Optional[float]:
    m = re.match(r"\s*([\d.]+)\s*([A-Za-z]+)", text or "")
    return float(m[1]) * _UNITS[m[2].lower()] if m and m[2].lower() in _UNITS else None


def _percent(text: str) -> Optional[float]:
    try:
        return float(str(text).strip().rstrip("%"))
    except ValueError:
        return None


def _container_rows(out: str, rate: _Rates, ts: int) -> List[tuple]:
    rows, cores = [], psutil.cpu_count() or 1
    for line in out.splitlines():
        try:
            s = json.loads(line)
        except ValueError:
            continue
        name = s.get("Name")
        if not name or name == "--":
            continue
        pair = lambda key: ([to_bytes(x) for x in str(s.get(key) or "").split("/")] + [None, None])[:2]
        cpu = _percent(s.get("CPUPerc"))
        cpu = round(cpu / cores, 2) if cpu is not None else None  # Docker counts 100% per core; the server view counts all cores as 100%
        ram = pair("MemUsage")[0]
        net, disk = pair("NetIO"), pair("BlockIO")
        rows.append((name, ts, cpu, cpu, ram, ram, rate(name + ":in", net[0]), rate(name + ":out", net[1]),
                     rate(name + ":read", disk[0]), rate(name + ":write", disk[1])))
    return rows


def _watch_containers() -> None:
    rate = _Rates()
    wait = 5
    while not _wake.wait(wait):
        wait = CONTAINER_EVERY
        docker = shutil.which("docker")
        if not docker:
            continue
        try:
            r = subprocess.run([docker, "stats", "--no-stream", "--format", "{{json .}}"], capture_output=True, text=True,
                               encoding="utf-8", errors="replace", timeout=60)
            if r.returncode == 0:
                rows = _container_rows(r.stdout, rate, int(time.time()) // CONTAINER_EVERY * CONTAINER_EVERY)
                if rows:
                    _save("container", ("name", "ts", *CONTAINER), rows)
        except Exception:
            pass


# ---------- containers right now ----------

WATCHED_FOR = 15  # seconds after the last question that `docker stats` keeps running

_now: Dict[str, Dict[str, Any]] = {}
_asked = 0.0
_heard = 0.0
_turn = 0  # docker names every running container once in a turn
_following: Optional[subprocess.Popen] = None
_follow_lock = threading.Lock()


def _note(line: str) -> None:
    """One line of a running `docker stats`: about one a second for each container."""
    global _heard, _turn
    start = line.find("{")  # each round begins with codes that clear a terminal
    if start < 0:
        return
    try:
        s = json.loads(line[start:line.rindex("}") + 1])
    except ValueError:
        return
    name = s.get("Name")
    if not name or name == "--":
        return
    _heard = time.monotonic()
    if name in _now and _now[name]["turn"] == _turn:
        _turn += 1
    cpu = _percent(s.get("CPUPerc"))
    used, limit = ([to_bytes(x) for x in str(s.get("MemUsage") or "").split("/")] + [None, None])[:2]
    _now[name] = {"cpu": None if cpu is None else round(cpu / (psutil.cpu_count() or 1), 2), "ram": used, "ram_limit": limit, "turn": _turn}


def _follow(p: subprocess.Popen) -> None:
    global _following
    try:
        for line in p.stdout:
            _note(line)
            if time.monotonic() - _asked > WATCHED_FOR:
                break
    except (OSError, ValueError):
        pass
    finally:
        p.kill()
        p.stdout.close()
        p.wait()
        with _follow_lock:
            if _following is p:
                _following = None


def containers_now() -> Dict[str, Any]:
    """What each running container uses now. Docker is only followed while somebody looks."""
    global _asked, _heard, _following
    now = time.monotonic()
    with _follow_lock:
        _asked = now
        if _following and now - _heard > WATCHED_FOR:  # it stopped talking, or nothing runs
            _following.kill()
            _following = None
        docker = shutil.which("docker")
        if not _following and docker:
            _heard = now
            try:
                _following = subprocess.Popen([docker, "stats", "--format", "{{json .}}"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                              stdin=subprocess.DEVNULL, text=True, encoding="utf-8", errors="replace")
                threading.Thread(target=_follow, args=(_following,), name="follow_containers", daemon=True).start()
            except OSError:
                _following = None
    for name, c in list(_now.items()):
        if _turn - c["turn"] > 2 or now - _heard > 10:  # gone, or Docker says nothing any more
            _now.pop(name, None)
    return {"ram_total": psutil.virtual_memory().total,
            "containers": {n: {k: c[k] for k in ("cpu", "ram", "ram_limit")} for n, c in list(_now.items())}}


def start() -> None:
    if not _started.acquire(blocking=False):
        return
    _create()
    for fn in (_watch_host, _watch_containers):
        threading.Thread(target=fn, name=fn.__name__.strip("_"), daemon=True).start()


# ---------- reading ----------

def _select(columns: tuple) -> str:
    return ", ".join(f"{'MAX' if c in _PEAKS else 'AVG'}({c})" for c in columns)


def _round(row: tuple) -> list:
    return [round(v, 2) if isinstance(v, float) else v for v in row]


def server() -> Dict[str, Any]:
    disk = psutil.disk_usage(_disk())
    ram = psutil.virtual_memory()
    return {"cores": psutil.cpu_count(), "ram_total": ram.total, "ram_used": ram.total - ram.available,
            "disk_total": disk.total, "disk_used": disk.used, "up_since": int(psutil.boot_time())}


def live() -> Dict[str, Any]:
    recent = list(_live)
    return {"now": recent[-1][1] if recent else None, "server": server()}


def history(name: str, container: str = "") -> Dict[str, Any]:
    """The points of one range, at most MAX_POINTS of them: averages, and the peaks of cpu and memory."""
    span = RANGES[name]
    now = int(time.time())
    since = now - span
    columns = CONTAINER if container else HOST
    if name == "10m" and not container:
        step = TICK
        points = [[ts, m["cpu"], m["cpu"], m["ram"], m["ram"], *(m[k] for k in HOST[4:])] for ts, m in list(_live)]
        points = [_round(p) for p in points]
    else:
        step = max(CONTAINER_EVERY if container else 60, span // MAX_POINTS)
        where, args = ("name = ? AND ts >= ?", (container, since)) if container else ("ts >= ?", (since,))
        with closing(_db()) as con:
            points = [_round(r) for r in con.execute(
                f"SELECT ts / {step} * {step} AS t, {_select(columns)} FROM {'container' if container else 'host'} WHERE {where} GROUP BY t ORDER BY t", args)]
    with closing(_db()) as con:
        first = con.execute("SELECT MIN(ts) FROM host").fetchone()[0]
    return {"range": name, "from": since, "to": now, "step": step, "recorded_since": first,
            "columns": ["ts", *columns], "points": points, "keep_days": KEEP_DAYS}


def containers(name: str) -> List[Dict[str, Any]]:
    since = int(time.time()) - max(RANGES[name], CONTAINER_EVERY * 3)
    with closing(_db()) as con:
        rows = con.execute(f"SELECT name, MAX(ts), {_select(CONTAINER)} FROM container WHERE ts >= ? GROUP BY name ORDER BY AVG(ram) DESC", (since,)).fetchall()
    return [dict(zip(("name", "last_seen", *CONTAINER), _round(r))) for r in rows]
