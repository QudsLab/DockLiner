"""Moves everything from the local file to a MySQL or MariaDB server, and makes copies of the database.

The local file is only read, so it stays as it was. .env is changed after every row has arrived.
"""
import re
import sqlite3
import threading
import time
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional

import pymysql
from sqlalchemy import MetaData, func, inspect, select, text

from app.core import db as main_db
from app.core.config import server_url, write_env_values
from app.services import jobs, monitor_store as store

KEY = "db-move"
LOGS = {"operation_logs", "system_logs", "audit_logs", "error_logs", "metrics"}  # rows are only added
_state: Dict[str, Any] = {"state": "idle", "step": "", "done": 0, "total": 0, "error": ""}


def status() -> Dict[str, Any]:
    return dict(_state)


def url_of(c: Dict[str, Any]) -> str:
    return server_url("mysql", "pymysql", c["host"], c["port"], c["user"], c["password"], c["name"])


def explain(e: Exception) -> str:
    """What went wrong in plain words. Never holds the password."""
    e = getattr(e, "orig", None) or e
    code = e.args[0] if e.args else None
    known = {1044: "This user has no rights on that database.", 1045: "The user name or password is wrong, or this user may not log in from this server.",
             1049: "This database does not exist yet. Create it first, or let DockLiner create it below.",
             1130: "The database server does not accept logins from this server.", 1142: "This user may not create tables in that database.",
             1227: "This login may not create databases or users.", 1698: "This login works only on the server itself, without a password. Use another administrator."}
    if code in known:
        return known[code]
    if code in (2002, 2003, 2005, 2013) or isinstance(e, (OSError, TimeoutError)):
        return "Nothing answers at this address and port. Is the database server running there?"
    return f"{type(e).__name__}: {e.args[1] if len(e.args) > 1 else e}"[:400]


def check(c: Dict[str, Any]) -> Dict[str, Any]:
    """Log in and try what DockLiner needs. Returns {version, rows, tables}: `rows` of DockLiner already there."""
    e = main_db.make_engine(url_of(c))
    try:
        with e.connect() as con:
            version = con.execute(text("SELECT VERSION()")).scalar()
            con.execute(text("CREATE TABLE dockliner_try (id INT PRIMARY KEY, t VARCHAR(20)) CHARACTER SET utf8mb4"))
            try:
                con.execute(text("ALTER TABLE dockliner_try ADD COLUMN n BIGINT"))
                con.execute(text("INSERT INTO dockliner_try (id, t) VALUES (1, 'বাংলা')"))
                con.execute(text("DELETE FROM dockliner_try"))
            finally:
                con.execute(text("DROP TABLE dockliner_try"))
            con.commit()
            there = set(inspect(e).get_table_names())
            rows = sum(con.execute(select(func.count()).select_from(t)).scalar() or 0
                       for t in main_db.Base.metadata.sorted_tables if t.name in there)
        return {"version": version, "rows": rows, "tables": len(there)}
    finally:
        e.dispose()


def create(c: Dict[str, Any], admin: str, admin_password: str) -> None:
    """Create the database and its user with an administrator login that is used once and kept nowhere."""
    if not re.fullmatch(r"[A-Za-z0-9_\-]{1,64}", c["name"]) or not re.fullmatch(r"[A-Za-z0-9_\-.]{1,32}", c["user"]):
        raise ValueError("Use only letters, numbers, - and _ in the database and user name")
    con = pymysql.connect(host=c["host"], port=int(c["port"]), user=admin, password=admin_password, connect_timeout=8, autocommit=True)
    try:
        with con.cursor() as q:
            q.execute("SELECT COUNT(*) FROM mysql.user WHERE user = %s", (c["user"],))
            if q.fetchone()[0]:
                raise ValueError(f"The user {c['user']} exists already, so its password is not changed. Fill in that password, or choose another user name.")
            q.execute(f"CREATE DATABASE IF NOT EXISTS `{c['name']}` CHARACTER SET utf8mb4")
            q.execute("SELECT USER()")  # user@the address the database sees this server at
            hosts = {q.fetchone()[0].rpartition("@")[2]}
            if c["host"] in ("localhost", "127.0.0.1", "::1"):
                hosts |= {"localhost", "127.0.0.1"}
            for host in sorted(hosts):
                q.execute("CREATE USER %s@%s IDENTIFIED BY %s", (c["user"], host, c["password"]))
                q.execute(f"GRANT ALL PRIVILEGES ON `{c['name']}`.* TO %s@%s", (c["user"], host))
    finally:
        con.close()


# ---------- copying ----------

def _copy(source, target, table, after: Optional[int] = None, on_rows: Optional[Callable[[int], None]] = None) -> int:
    """Rows in parts, so a big table never has to fit into memory."""
    key = list(table.primary_key.columns)
    query = select(table).order_by(*key)
    if after is not None:
        query = query.where(key[0] > after)
    n = 0
    with source.connect().execution_options(stream_results=True) as read:
        found = read.execute(query)
        while part := found.fetchmany(1000):
            jobs.check()
            with target.begin() as write:
                write.execute(table.insert(), [dict(r._mapping) for r in part])
            n += len(part)
            if on_rows:
                on_rows(len(part))
    return n


def _count(engine, table) -> int:
    with engine.connect() as con:
        return con.execute(select(func.count()).select_from(table)).scalar() or 0


def to_file(path: Path, source=None) -> None:
    """A copy of the main database as an SQLite file, whatever it runs on."""
    source = source or main_db.engine
    path.unlink(missing_ok=True)
    if source.dialect.name == "sqlite":
        a, b = sqlite3.connect(source.url.database), sqlite3.connect(str(path))
        try:
            with b:
                a.backup(b)
        finally:
            a.close()
            b.close()
        return
    target = main_db.make_engine(f"sqlite:///{path.as_posix()}")
    try:
        main_db.Base.metadata.create_all(target)
        have = set(inspect(source).get_table_names())
        for t in main_db.Base.metadata.sorted_tables:
            if t.name in have:
                _copy(source, target, t)
    finally:
        target.dispose()


def _snapshot() -> Path:
    path = Path(main_db.engine.url.database).resolve().with_suffix(".moving")
    to_file(path)
    return path


def move(c: Dict[str, Any], replace: bool) -> None:
    source, snap = main_db.engine, None
    target = main_db.make_engine(url_of(c))
    ours, numbers = main_db.Base.metadata.sorted_tables, store.meta.sorted_tables

    def step(line: str) -> None:
        jobs.check()
        _state["step"] = line

    def arrived(n: int) -> None:
        _state["done"] += n

    try:
        step("Preparing the tables")
        there = set(inspect(target).get_table_names())
        filled = [t for t in ours if t.name in there and _count(target, t)]
        if filled and not replace:
            raise ValueError("That database already holds DockLiner data")
        with target.begin() as con:
            for t in [*ours, *numbers]:
                if t.name in there:
                    con.execute(text(f"DROP TABLE {t.name}"))
        main_db.Base.metadata.create_all(target)
        store.meta.create_all(target)
        snap = _snapshot()
        still = main_db.make_engine(f"sqlite:///{snap.as_posix()}")
        try:
            _state["total"] = sum(_count(still, t) for t in ours) + sum(_count(store.engine(), t) for t in numbers)
            for t in ours:
                step(f"Copying {t.name}")
                _copy(still, target, t, on_rows=arrived)
                if _count(still, t) != _count(target, t):
                    raise RuntimeError(f"Not every row of {t.name} arrived")
        finally:
            still.dispose()
        for t in numbers:
            step(f"Copying {t.name}")
            _copy(store.engine(), target, t, on_rows=arrived)
        with jobs.shield("switching to the new database"):
            step("Copying what changed meanwhile")
            for t in ours:
                if t.name in LOGS:
                    with target.connect() as con:
                        last = con.execute(select(func.max(t.c.id))).scalar() or 0
                    _copy(source, target, t, after=last)
                else:
                    with target.begin() as con:
                        con.execute(t.delete())
                    _copy(source, target, t)
            write_env_values({"DB_MODE": "live", "DB_TYPE": "mysql", "DB_LIVE_HOST": c["host"], "DB_LIVE_PORT": c["port"],
                              "DB_LIVE_USER": c["user"], "DB_LIVE_PASSWORD": c["password"], "DB_LIVE_NAME": c["name"]})
    finally:
        target.dispose()
        if snap:
            for ext in ("", "-wal", "-shm", "-journal"):
                Path(str(snap) + ext).unlink(missing_ok=True)


def start(c: Dict[str, Any], replace: bool, restart: Callable[[], Any]) -> None:
    others = [j.what for j in jobs.active() if j.key != KEY]
    if others:
        raise ValueError(f"{others[0]} is running. Wait until it ends, then try again.")
    if main_db.settings.DATABASE_URL:
        raise ValueError("DOCKLINER_DATABASE_URL is set in .env and wins over this form. Remove it first.")
    if jobs.claim(KEY, "The database move", "move"):
        raise ValueError("The database is being moved already")
    _state.update(state="running", step="Starting", done=0, total=0, error="")

    def work() -> None:
        try:
            move(c, replace)
            _state.update(state="done", step="Everything is copied. DockLiner restarts now.")
            restart()
        except jobs.Stopped:
            _state.update(state="stopped", step="Stopped. DockLiner still uses the local file.")
            raise
        except Exception as e:
            _state.update(state="error", error=str(e) if isinstance(e, (ValueError, RuntimeError)) else explain(e))
    threading.Thread(target=jobs.do, args=(KEY, work), daemon=True).start()


def back_to_local(copy: bool = True) -> str:
    """Use the local SQLite file again; with `copy` it first gets the server's data. Returns its path."""
    path = Path(main_db.settings.SQLITE_DB_PATH or main_db.settings.DB_PATH).resolve()
    if copy:
        fresh = path.with_suffix(".fresh")
        to_file(fresh)
        if path.exists():
            path.replace(path.with_name(f"{path.name}.{time.strftime('%Y%m%d-%H%M%S')}"))
        fresh.replace(path)
    write_env_values({"DB_MODE": "live", "DB_TYPE": "sqlite"})
    return str(path)
