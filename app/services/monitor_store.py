"""Where the monitoring numbers live: small tables of integers, apart from the projects and logs.

Names (containers, processes, disks, sites) are written once in mon_name and used by number, and
percentages are kept as hundredths. That makes a row a few bytes, so a month of detail stays small.
With a database server the tables are in the same database (phpMyAdmin shows them); with the local
file they are in logs/metrics.db, which can be copied or deleted without touching the projects.
"""
import json
import sqlite3
import threading
import time
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Sequence

from sqlalchemy import BigInteger, Column, Index, Integer, MetaData, SmallInteger, String, Table, Text, UniqueConstraint, event, text

from app.core import db as main_db
from app.core.config import settings

KEEP_DAYS = 31
meta = MetaData()
BIG = BigInteger().with_variant(Integer, "sqlite")


def _numbers(names: Iterable[str]) -> List[Column]:
    return [Column(n, BIG) for n in names]


HOST = ("cpu", "cpu_max", "ram", "ram_max", "disk", "net_in", "net_out", "disk_read", "disk_write", "swap", "load")
CONTAINER = ("cpu", "cpu_max", "ram", "ram_max", "net_in", "net_out", "disk_read", "disk_write")
PROCESS = ("cpu", "ram", "disk_read", "disk_write", "count")
DISK = ("used", "total")
CHECK = ("up", "ms")
# Kept as hundredths. Everything else is bytes, bytes a second, milliseconds or a count.
HUNDREDTHS = {("host", c) for c in ("cpu", "cpu_max", "ram", "ram_max", "disk", "swap", "load")} | {
    ("container", "cpu"), ("container", "cpu_max"), ("process", "cpu")}

names = Table("mon_name", meta, Column("id", Integer, primary_key=True), Column("kind", String(12), nullable=False),
              Column("name", String(190), nullable=False), UniqueConstraint("kind", "name", name="mon_name_u"))
COLUMNS = {"host": HOST, "container": CONTAINER, "process": PROCESS, "disk": DISK, "check": CHECK}
SERIES = {"host": Table("mon_host", meta, Column("ts", Integer, primary_key=True, autoincrement=False), *_numbers(HOST))}
for _kind in ("container", "process", "disk", "check"):
    SERIES[_kind] = Table(f"mon_{_kind}", meta,
                          Column("name_id", Integer, primary_key=True, autoincrement=False),
                          Column("ts", Integer, primary_key=True, autoincrement=False), *_numbers(COLUMNS[_kind]),
                          Index(f"mon_{_kind}_ts", "ts"), sqlite_with_rowid=False)
alerts = Table("mon_alert", meta, Column("id", Integer, primary_key=True), Column("akey", String(190), nullable=False, index=True),
               Column("level", String(8), nullable=False), Column("title", String(300), nullable=False), Column("body", Text),
               Column("at", Integer, nullable=False), Column("ended", Integer), Column("seen", SmallInteger, default=0))
push = Table("mon_push", meta, Column("id", Integer, primary_key=True), Column("username", String(100)), Column("endpoint", Text, nullable=False),
             Column("p256dh", String(200), nullable=False), Column("auth", String(100), nullable=False), Column("device", String(300)),
             Column("at", Integer))
values = Table("mon_setting", meta, Column("k", String(60), primary_key=True), Column("v", Text))

_engine = None
_lock = threading.Lock()
_ids: Dict[tuple, int] = {}


def file() -> Path:
    return Path(settings.LOGS_DIR) / "metrics.db"


def _file_engine():
    file().parent.mkdir(parents=True, exist_ok=True)
    e = main_db.make_engine(f"sqlite:///{file().as_posix()}", connect_args={"check_same_thread": False, "timeout": 15})

    @event.listens_for(e, "connect")
    def _fast(con, _):
        con.execute("PRAGMA journal_mode=WAL")
        con.execute("PRAGMA synchronous=NORMAL")
    return e


def engine():
    global _engine
    with _lock:
        if _engine is None:
            e = main_db.engine if main_db.engine.dialect.name != "sqlite" else _file_engine()
            meta.create_all(e)
            _engine = e
    return _engine


def reset() -> None:
    """Forget the connection, so the next use opens the store anew (tests, another folder)."""
    global _engine
    with _lock:
        _engine = None
        _ids.clear()


def rows(sql: str, **args: Any) -> List[tuple]:
    with engine().connect() as con:
        return [tuple(r) for r in con.execute(text(sql), args)]


def run(sql: str, **args: Any) -> int:
    with engine().begin() as con:
        return con.execute(text(sql), args).rowcount


def _put(table: Table, columns: Sequence[str], items: List[dict]) -> None:
    if not items:
        return
    kind = engine().dialect.name
    q = engine().dialect.identifier_preparer.quote
    cols, marks = ", ".join(q(c) for c in columns), ", ".join(f":{c}" for c in columns)
    sql = (f"INSERT INTO {table.name} ({cols}) VALUES ({marks}) ON CONFLICT DO NOTHING" if kind == "postgresql"
           else f"REPLACE INTO {table.name} ({cols}) VALUES ({marks})")
    with engine().begin() as con:
        con.execute(text(sql), items)


def name_id(kind: str, name: str) -> int:
    name = name[:190]
    known = _ids.get((kind, name))
    if known:
        return known
    found = rows("SELECT id FROM mon_name WHERE kind = :kind AND name = :name", kind=kind, name=name)
    if not found:
        with engine().begin() as con:
            con.execute(names.insert().values(kind=kind, name=name))
        found = rows("SELECT id FROM mon_name WHERE kind = :kind AND name = :name", kind=kind, name=name)
    _ids[(kind, name)] = found[0][0]
    return found[0][0]


def _whole(kind: str, column: str, value: Optional[float]) -> Optional[int]:
    if value is None:
        return None
    return int(round(value * 100)) if (kind, column) in HUNDREDTHS else int(value)


def save(kind: str, items: List[Dict[str, Any]]) -> None:
    """Items have `ts`, the columns of that kind and, except for the host, `name`."""
    out = []
    for i in items:
        row = {c: _whole(kind, c, i.get(c)) for c in COLUMNS[kind]}
        row["ts"] = int(i["ts"])
        if kind != "host":
            row["name_id"] = name_id(kind, i["name"])
        out.append(row)
    _put(SERIES[kind], (("ts",) if kind == "host" else ("name_id", "ts")) + COLUMNS[kind], out)


def scale(kind: str, column: str) -> str:
    return " / 100.0" if (kind, column) in HUNDREDTHS else ""


def pick(kind: str, columns: Iterable[str], peaks: Iterable[str] = ("cpu_max", "ram_max")) -> str:
    q = engine().dialect.identifier_preparer.quote
    return ", ".join(f"{'MAX' if c in peaks else 'AVG'}({q(c)}){scale(kind, c)}" for c in columns)


def plain(row: tuple) -> list:
    """Decimal (MySQL) and long floats become short numbers."""
    return [v if v is None or isinstance(v, (int, str)) else round(float(v), 2) for v in row]


def series(kind: str, name: str, since: int, step: int) -> List[list]:
    t = SERIES[kind].name
    where = "ts >= :since" + ("" if kind == "host" else " AND name_id = :nid")
    args: Dict[str, Any] = {"since": since}
    if kind != "host":
        found = rows("SELECT id FROM mon_name WHERE kind = :kind AND name = :name", kind=kind, name=name[:190])
        if not found:
            return []
        args["nid"] = found[0][0]
    return [plain(r) for r in rows(
        f"SELECT ts - ts % {int(step)} AS t, {pick(kind, COLUMNS[kind])} FROM {t} WHERE {where} GROUP BY t ORDER BY t", **args)]


def summary(kind: str, since: int, order: str, limit: int = 500) -> List[Dict[str, Any]]:
    t = SERIES[kind].name
    found = rows(f"SELECT n.name, MAX(s.ts), {pick(kind, COLUMNS[kind])} FROM {t} s JOIN mon_name n ON n.id = s.name_id "
                 f"WHERE s.ts >= :since GROUP BY n.id, n.name ORDER BY {order} DESC LIMIT {int(limit)}", since=since)
    return [dict(zip(("name", "last_seen", *COLUMNS[kind]), plain(r))) for r in found]


def prune() -> None:
    old = int(time.time()) - KEEP_DAYS * 86400
    for t in SERIES.values():
        run(f"DELETE FROM {t.name} WHERE ts < :old", old=old)
    run("DELETE FROM mon_alert WHERE ended IS NOT NULL AND at < :old", old=old - 60 * 86400)


def get(key: str, default: Any = None) -> Any:
    found = rows("SELECT v FROM mon_setting WHERE k = :k", k=key)
    return json.loads(found[0][0]) if found else default


def put(key: str, value: Any) -> None:
    with engine().begin() as con:
        con.execute(text("DELETE FROM mon_setting WHERE k = :k"), {"k": key})
        con.execute(values.insert().values(k=key, v=json.dumps(value)))


def adopt_old_file() -> None:
    """The history of the version before, which had other tables, moves into the new ones once."""
    if not file().exists():
        return
    con = sqlite3.connect(str(file()), timeout=15)
    try:
        have = {r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
        if not {"host", "container"} <= have:
            return
        for kind, columns in (("host", ("ts", *HOST)), ("container", ("name", "ts", *CONTAINER))):
            q = con.execute(f"SELECT {', '.join(columns)} FROM {kind}")
            while part := q.fetchmany(5000):
                save(kind, [dict(zip(columns, r)) for r in part])
    finally:
        con.close()
    with sqlite3.connect(str(file()), timeout=15) as con:
        con.execute("DROP TABLE host")
        con.execute("DROP TABLE container")
    con.close()
