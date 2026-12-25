"""What the server and its containers used, over the last month.

A thread measures the server every 5 seconds. The last 10 minutes stay in memory for the live
view; every minute the average and the peak are written down. Containers and the busiest processes
are measured every two minutes, the disks every ten. monitor_store says where the numbers go.
"""
import json
import os
import re
import shutil
import subprocess
import threading
import time
from collections import deque
from pathlib import Path
from typing import Any, Dict, List, Optional

import psutil

from app.core.config import settings
from app.services import monitor_store as store

TICK = 5
CONTAINER_EVERY = 120
RANGES = {"10m": 600, "1h": 3600, "6h": 21600, "24h": 86400, "7d": 7 * 86400, "30d": 30 * 86400}
MAX_POINTS = 360
PROCESS_EVERY = 120
DISK_EVERY = 600
TOP = 12  # processes written down each time, by processor and again by memory

HOST, CONTAINER = store.HOST, store.CONTAINER
KEEP_DAYS = store.KEEP_DAYS
_PEAKS = {"cpu_max", "ram_max"}

_live: deque = deque(maxlen=600 // TICK)
_started = threading.Lock()
_wake = threading.Event()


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
                    store.save("host", [{"ts": minute * 60, **row}])
                minute, seen = now // 60, []
            seen.append(m)
            _live.append((now, m))
            if time.monotonic() - pruned > 3600 or not pruned:
                pruned = time.monotonic()
                store.prune()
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


def _container_rows(out: str, rate: _Rates, ts: int) -> List[Dict[str, Any]]:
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
        rows.append({"name": name, "ts": ts, "cpu": cpu, "cpu_max": cpu, "ram": ram, "ram_max": ram,
                     "net_in": rate(name + ":in", net[0]), "net_out": rate(name + ":out", net[1]),
                     "disk_read": rate(name + ":read", disk[0]), "disk_write": rate(name + ":write", disk[1])})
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
                store.save("container", _container_rows(r.stdout, rate, int(time.time()) // CONTAINER_EVERY * CONTAINER_EVERY))
        except Exception:
            pass


# ---------- processes and disks ----------

_FIELDS = ["pid", "name", "username", "cmdline", "memory_info", "create_time"]


def processes(rate: Optional[_Rates] = None) -> List[Dict[str, Any]]:
    """Every process. The processor share is since the last look, so the first one says 0."""
    cores, out = psutil.cpu_count() or 1, []
    for p in psutil.process_iter(_FIELDS):
        i = p.info
        if not i["pid"] or not i["name"] or i["name"] == "System Idle Process":
            continue
        try:
            cpu = p.cpu_percent(None) / cores
        except psutil.Error:
            continue
        read = wrote = None
        if rate:
            try:
                io = p.io_counters()
                read, wrote = rate(f"{i['pid']}:r", io.read_bytes), rate(f"{i['pid']}:w", io.write_bytes)
            except (psutil.Error, OSError, AttributeError):
                pass
        out.append({"pid": i["pid"], "name": i["name"], "user": i["username"] or "", "command": " ".join(i["cmdline"] or [])[:300],
                    "cpu": round(cpu, 2), "ram": i["memory_info"].rss if i["memory_info"] else 0, "since": int(i["create_time"] or 0),
                    "disk_read": read, "disk_write": wrote})
    return out


def grouped(found: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
    """One line for each program, whatever the number of its processes."""
    by: Dict[str, Dict[str, Any]] = {}
    for p in found:
        g = by.setdefault(p["name"], {"name": p["name"], "cpu": 0.0, "ram": 0, "disk_read": 0, "disk_write": 0, "count": 0})
        g["count"] += 1
        for k in ("cpu", "ram", "disk_read", "disk_write"):
            g[k] += p[k] or 0
    return list(by.values())


def disks() -> List[Dict[str, Any]]:
    out, seen = [], set()
    for part in psutil.disk_partitions(all=False):
        if part.device in seen or "loop" in part.device or part.fstype in ("squashfs", "overlay", ""):
            continue
        try:
            u = psutil.disk_usage(part.mountpoint)
        except OSError:
            continue
        seen.add(part.device)
        out.append({"name": part.mountpoint, "device": part.device, "type": part.fstype, "used": u.used, "total": u.total, "percent": u.percent})
    if os.name != "nt" and not any(d["name"] == "/" for d in out):  # DockLiner in a container, or a root disk psutil does not name
        u = psutil.disk_usage("/")
        out = [{"name": "/", "device": "", "type": "", "used": u.used, "total": u.total, "percent": u.percent}] + [d for d in out if os.path.isdir(d["name"])]
    return out


def _watch_processes() -> None:
    rate, disk_at = _Rates(), 0.0
    processes(rate)
    while not _wake.wait(PROCESS_EVERY):
        try:
            ts = int(time.time()) // PROCESS_EVERY * PROCESS_EVERY
            found = grouped(processes(rate))
            top = {id(p): p for k in ("cpu", "ram") for p in sorted(found, key=lambda x: -x[k])[:TOP]}
            store.save("process", [{**p, "ts": ts} for p in top.values()])
            if time.monotonic() - disk_at > DISK_EVERY or not disk_at:
                disk_at = time.monotonic()
                store.save("disk", [{**d, "ts": ts} for d in disks()])
                alive = {p.pid for p in psutil.process_iter()}
                for k in [k for k in rate.last if int(k.split(":")[0]) not in alive]:
                    del rate.last[k]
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
    store.engine()
    threading.Thread(target=store.adopt_old_file, name="adopt_history", daemon=True).start()
    for fn in (_watch_host, _watch_containers, _watch_processes):
        threading.Thread(target=fn, name=fn.__name__.strip("_"), daemon=True).start()


# ---------- reading ----------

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
        points = [store.plain((ts, m["cpu"], m["cpu"], m["ram"], m["ram"], *(m[k] for k in HOST[4:]))) for ts, m in list(_live)]
    else:
        step = max(CONTAINER_EVERY if container else 60, span // MAX_POINTS)
        points = store.series("container" if container else "host", container, since, step)
    first = store.rows("SELECT MIN(ts) FROM mon_host")[0][0]
    return {"range": name, "from": since, "to": now, "step": step, "recorded_since": first,
            "columns": ["ts", *columns], "points": points, "keep_days": KEEP_DAYS}


def _since(name: str, every: int) -> int:
    return int(time.time()) - max(RANGES[name], every * 3)


def containers(name: str) -> List[Dict[str, Any]]:
    return store.summary("container", _since(name, CONTAINER_EVERY), "AVG(s.ram)")


def top_processes(name: str, by: str = "cpu") -> List[Dict[str, Any]]:
    """What used the server most in a period. A program counts as 0 when it was not among the busiest,
    so one short burst does not come before something that is always busy."""
    since = _since(name, PROCESS_EVERY)
    looks = store.rows("SELECT COUNT(DISTINCT ts) FROM mon_process WHERE ts >= :since", since=since)[0][0] or 1
    column = by if by in ("cpu", "ram", "disk_read", "disk_write") else "cpu"
    found = store.rows(f"SELECT n.name, SUM(s.cpu) / 100.0, MAX(s.cpu) / 100.0, SUM(s.ram), MAX(s.ram), SUM(s.disk_read), SUM(s.disk_write), "
                       f"MAX(s.count), MAX(s.ts) FROM mon_process s JOIN mon_name n ON n.id = s.name_id WHERE s.ts >= :since "
                       f"GROUP BY n.id, n.name ORDER BY SUM(s.{column}) DESC LIMIT 25", since=since)
    share = lambda v: round(float(v or 0) / looks, 2)
    return [{"name": r[0], "cpu": share(r[1]), "cpu_max": float(r[2] or 0), "ram": share(r[3]), "ram_max": int(r[4] or 0),
             "disk_read": share(r[5]), "disk_write": share(r[6]), "count": r[7], "last_seen": r[8]} for r in found]
