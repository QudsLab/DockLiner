"""Watches what an owner wants to hear about, and tells them once: when it begins and when it is over."""
import http.client
import json
import re
import socket
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta
from typing import Any, Dict, List, Optional

import psutil
from sqlalchemy import text

from app.core import db as main_db
from app.services import jobs, monitor_store as store, push_service, resource_history
from app.services.dockliner_service import DockLinerService
from app.services import project_containers

EVERY = 60
DEFAULTS = {"log_gb": 1.0, "disk_percent": 90, "ram_percent": 95, "sites": True, "containers": True, "logins": True}
LOG_TABLES = ("operation_logs", "system_logs", "audit_logs", "error_logs", "notifications", "metrics", "deployments")

_stop = threading.Event()
_started = threading.Lock()


def limits() -> Dict[str, Any]:
    return {**DEFAULTS, **(store.get("alerts") or {})}


# ---------- alerts ----------

def begin(key: str, level: str, title: str, body: str, url: str = "/alerts") -> bool:
    """False when this is already known."""
    if store.rows("SELECT id FROM mon_alert WHERE akey = :k AND ended IS NULL", k=key[:190]):
        return False
    with store.engine().begin() as con:
        con.execute(store.alerts.insert().values(akey=key[:190], level=level, title=title[:300], body=body, at=int(time.time()), seen=0))
    push_service.send(title, body, url, key[:60])
    return True


def end(key: str, title: str = "") -> None:
    if store.run("UPDATE mon_alert SET ended = :now WHERE akey = :k AND ended IS NULL", now=int(time.time()), k=key[:190]) and title:
        push_service.send(title, "", "/alerts", key[:60])


def recent(limit: int = 100) -> List[Dict[str, Any]]:
    return [dict(zip(("id", "key", "level", "title", "body", "at", "ended", "seen"), r)) for r in store.rows(
        f"SELECT id, akey, level, title, body, at, ended, seen FROM mon_alert ORDER BY (ended IS NULL) DESC, id DESC LIMIT {int(limit)}")]


def unseen() -> int:
    return int(store.rows("SELECT COUNT(*) FROM mon_alert WHERE seen = 0")[0][0])


# ---------- size of the database ----------

def table_sizes() -> List[Dict[str, Any]]:
    """[{name, rows, bytes, kind, database}], the largest first. kind: log, monitor or data."""
    e = main_db.engine
    out: List[Dict[str, Any]] = []
    kind = lambda n: "monitor" if n.startswith("mon_") else "log" if n in LOG_TABLES else "data"
    with e.connect() as con:
        if e.dialect.name == "mysql":
            try:
                con.execute(text("SET SESSION information_schema_stats_expiry = 0"))
            except Exception:
                pass  # MariaDB always answers with fresh numbers
            here = con.execute(text("SELECT DATABASE()")).scalar()
            for schema, name, count, size in con.execute(text(
                    "SELECT table_schema, table_name, table_rows, data_length + index_length FROM information_schema.tables "
                    "WHERE table_type = 'BASE TABLE' AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys')")):
                if schema == here:
                    out.append({"name": name, "rows": int(count or 0), "bytes": int(size or 0), "kind": kind(name), "database": schema})
                elif re.search(r"(^|_)logs?($|_)", str(name), re.I):  # logs other apps keep, when this user may see them
                    out.append({"name": name, "rows": int(count or 0), "bytes": int(size or 0), "kind": "log", "database": schema})
        elif e.dialect.name == "postgresql":
            for name, count, size in con.execute(text("SELECT relname, n_live_tup, pg_total_relation_size(relid) FROM pg_stat_user_tables")):
                out.append({"name": name, "rows": int(count or 0), "bytes": int(size or 0), "kind": kind(name), "database": ""})
        else:
            for name in main_db.Base.metadata.tables:
                try:
                    # dbstat is not in every build: the length of the text is close enough for a log.
                    cols = [c.name for c in main_db.Base.metadata.tables[name].columns]
                    long = " + ".join(f"COALESCE(LENGTH({c}), 0)" for c in cols)
                    count, size = con.execute(text(f"SELECT COUNT(*), COALESCE(SUM({long}), 0) FROM {name}")).one()
                    out.append({"name": name, "rows": int(count), "bytes": int(size) + 12 * int(count), "kind": kind(name), "database": ""})
                except Exception:
                    continue
    if e.dialect.name == "sqlite":
        f = store.file()  # and what SQLite has not yet written into the file itself
        total = sum(p.stat().st_size for p in (f, f.with_name(f.name + "-wal")) if p.exists())
        counts = {t.name: int(store.rows(f"SELECT COUNT(*) FROM {t.name}")[0][0]) for t in store.meta.sorted_tables}
        every = sum(counts.values()) or 1
        out += [{"name": n, "rows": c, "bytes": total * c // every, "kind": "monitor", "database": ""} for n, c in counts.items()]
    return sorted(out, key=lambda t: -t["bytes"])


def log_bytes() -> int:
    return sum(t["bytes"] for t in table_sizes() if t["kind"] != "data")


def clean_logs(days: int) -> Dict[str, int]:
    """Delete log rows older than so many days. The last build, deploy and update of a project stay: its state is read from them."""
    from app.core.db import SessionLocal
    from app.models.project import AuditLog, ErrorLog, Metric, Notification, OperationLog, SystemLog
    from sqlalchemy import func
    before = datetime.utcnow() - timedelta(days=days)
    db, gone = SessionLocal(), {}
    try:
        last = [r[0] for r in db.query(func.max(OperationLog.id)).group_by(OperationLog.project_id, OperationLog.op_type).all()]
        keep = {k for (k,) in db.query(OperationLog.op_key).filter(OperationLog.id.in_(last)).all() if k}
        for model, column in ((OperationLog, OperationLog.created_at), (SystemLog, SystemLog.created_at), (AuditLog, AuditLog.timestamp),
                              (ErrorLog, ErrorLog.created_at), (Notification, Notification.created_at), (Metric, Metric.recorded_at)):
            q = db.query(model).filter(column < before)
            if model is OperationLog:
                q = q.filter(~OperationLog.id.in_(last))
                if keep:
                    q = q.filter((OperationLog.op_key.is_(None)) | (~OperationLog.op_key.in_(keep)))
            gone[model.__tablename__] = q.delete(synchronize_session=False)
            db.commit()
    finally:
        db.close()
    try:  # give the space back
        with main_db.engine.connect().execution_options(isolation_level="AUTOCOMMIT") as con:
            if main_db.engine.dialect.name == "sqlite":
                con.execute(text("VACUUM"))
            elif main_db.engine.dialect.name == "mysql":
                for t in [t for t, n in gone.items() if n]:
                    con.execute(text(f"OPTIMIZE TABLE {t}")).fetchall()
    except Exception:
        pass
    return gone


# ---------- sites ----------

def look(port: int) -> Dict[str, Any]:
    """Does something answer on this port of the server? A web app that answers 5xx counts as down."""
    at = time.monotonic()
    ms = lambda: int((time.monotonic() - at) * 1000)
    con = http.client.HTTPConnection("127.0.0.1", port, timeout=8)
    try:
        con.request("GET", "/", headers={"User-Agent": "DockLiner-check", "Accept": "*/*", "Connection": "close"})
        r = con.getresponse()
        return {"up": int(r.status < 500), "ms": ms(), "why": "" if r.status < 500 else f"answers {r.status}"}
    except (http.client.HTTPException, ConnectionResetError, socket.timeout, OSError) as e:
        try:  # not a web server, or a slow one: an open port that isn't web is fine
            with socket.create_connection(("127.0.0.1", port), timeout=3):
                slow = isinstance(e, (socket.timeout, TimeoutError))
                return {"up": int(not slow), "ms": ms(), "why": "takes longer than 8 seconds" if slow else ""}
        except OSError:
            return {"up": 0, "ms": ms(), "why": "does not answer"}
    finally:
        con.close()


def _sites(found: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
    out = {}
    for c in found:
        if c["project"] and c["state"] == "running":
            for p in c["ports"]:
                if p["host"] and p["proto"] == "tcp":
                    out[f"{c['project']}:{p['host']}"] = {"name": f"{c['project']}:{p['host']}", "project": c["project"], "port": p["host"]}
    return list(out.values())


_failing: Dict[str, int] = {}
_running: Dict[str, bool] = {}
_high_ram = 0


def _check_sites(found: List[Dict[str, Any]], tell: bool) -> None:
    sites = _sites(found)
    if not sites:
        return
    with ThreadPoolExecutor(max_workers=6) as pool:
        answers = list(pool.map(lambda s: look(s["port"]), sites))
    ts = int(time.time()) // EVERY * EVERY
    store.save("check", [{**s, **a, "ts": ts} for s, a in zip(sites, answers)])
    busy = {j.project_id for j in jobs.active()}
    for s, a in zip(sites, answers):
        name = s["name"]
        if a["up"]:
            if _failing.pop(name, 0) >= 3:
                end("site:" + name, f"{s['project']} answers again")
            continue
        if not busy:
            _failing[name] = _failing.get(name, 0) + 1
        if _failing.get(name, 0) == 3 and tell:
            begin("site:" + name, "bad", f"{s['project']} is down", f"Port {s['port']} {a['why']} (3 checks in 3 minutes).")
    for (key,) in store.rows("SELECT akey FROM mon_alert WHERE ended IS NULL AND akey LIKE 'site:%'"):
        name = key[5:]
        if name not in _failing:  # answers again, stopped on purpose, or DockLiner restarted meanwhile
            end(key)


def _check_containers(found: List[Dict[str, Any]], tell: bool) -> None:
    for c in found:
        if not c["project"]:
            continue
        on, key = c["state"] == "running", "container:" + c["name"]
        code = re.match(r"Exited \((\d+)\)", c["status"])
        crashed = c["state"] == "restarting" or bool(code and code[1] not in ("0", "137", "143"))
        if on:
            end(key)
        elif crashed and _running.get(c["name"]) and tell:
            begin(key, "bad", f"{c['name']} crashed", f"Project {c['project']}: {c['status']}. Its log is under Logs, App logs.", "/logs")
        _running[c["name"]] = on or (crashed and _running.get(c["name"], False))


def _check_server(lim: Dict[str, Any]) -> None:
    global _high_ram
    for d in resource_history.disks():
        key = "disk:" + d["name"]
        if d["percent"] >= lim["disk_percent"]:
            begin(key, "bad", f"Disk {d['name']} is {d['percent']:.0f}% full", f"{(d['total'] - d['used']) / 1024 ** 3:.1f} GB left.")
        elif d["percent"] < lim["disk_percent"] - 2:
            end(key)
    ram = psutil.virtual_memory().percent
    _high_ram = _high_ram + 1 if ram >= lim["ram_percent"] else 0
    if _high_ram >= 5:
        top = sorted(resource_history.grouped(resource_history.processes()), key=lambda p: -p["ram"])[:3]
        begin("ram", "bad", f"Memory is {ram:.0f}% full", "Most used by " + ", ".join(p["name"] for p in top) + ".")
    elif ram < lim["ram_percent"] - 5:
        end("ram")


def check_logs(lim: Optional[Dict[str, Any]] = None) -> int:
    limit = float((lim or limits())["log_gb"])
    size = log_bytes()
    if size > limit * 1024 ** 3:
        begin("logs", "warn", f"Logs in the database are over {limit:g} GB",
              f"They take {size / 1024 ** 3:.2f} GB. Old ones can be deleted under Settings, Database.", "/settings/database")
    elif size < limit * 1024 ** 3 * .95:
        end("logs")
    return size


def _check_logins() -> None:
    from app.core.db import SessionLocal
    from app.models.project import AuditLog
    from sqlalchemy import func
    db = SessionLocal()
    try:
        since = datetime.utcnow() - timedelta(minutes=10)
        n = db.query(func.count(AuditLog.id)).filter(AuditLog.action.in_(("login_failed", "login_denied")), AuditLog.timestamp >= since).scalar() or 0
    finally:
        db.close()
    if n >= 10:
        begin("logins", "warn", f"{n} failed logins to DockLiner in 10 minutes", "Someone may be guessing the password.", "/logs")
    elif not n:
        end("logins")


def watch() -> None:
    turn = 0
    while not _stop.wait(EVERY if turn else 20):
        try:
            lim = limits()
            found = project_containers.listed()
            steps = [lambda: _check_sites(found, lim["sites"]), lambda: _check_containers(found, lim["containers"]), lambda: _check_server(lim)]
            if lim["logins"]:
                steps.append(_check_logins)
            if turn % 30 == 0:
                steps.append(lambda: check_logs(lim))
            for step in steps:
                try:
                    step()
                except Exception:
                    pass  # one that fails doesn't keep the others from looking
        except Exception:
            pass
        turn += 1


def start() -> None:
    if _started.acquire(blocking=False):
        threading.Thread(target=watch, name="alerts", daemon=True).start()


def sites(range_name: str) -> List[Dict[str, Any]]:
    """How often each app answered in a period, and how fast."""
    since = int(time.time()) - resource_history.RANGES[range_name]
    out = []
    for name, up, ms, worst, last, looks in store.rows(
            "SELECT n.name, AVG(s.up) * 100.0, AVG(CASE WHEN s.up = 1 THEN s.ms END), MAX(s.ms), MAX(s.ts), COUNT(*) FROM mon_check s "
            "JOIN mon_name n ON n.id = s.name_id WHERE s.ts >= :since GROUP BY n.id, n.name ORDER BY n.name", since=since):
        now = store.rows("SELECT s.up, s.ms FROM mon_check s JOIN mon_name n ON n.id = s.name_id WHERE n.kind = 'check' AND n.name = :n AND s.ts = :ts",
                         n=name, ts=last)
        project, _, port = name.rpartition(":")
        out.append({"project": project, "port": int(port), "up": round(float(up), 2), "ms": round(float(ms)) if ms is not None else None,
                    "ms_max": worst, "last": last, "now": bool(now and now[0][0]), "looks": looks})
    return out
