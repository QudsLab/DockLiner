"""The server itself: containers and images, monitoring and alerts, its database and its files."""
import os
import shutil
import tempfile
import threading
import time
from datetime import datetime
from pathlib import Path
from typing import Any, Dict, List, Optional
from urllib.parse import quote

import psutil
from fastapi import APIRouter, BackgroundTasks, Depends, File, Form, HTTPException, Request, UploadFile
from fastapi.responses import FileResponse
from pydantic import BaseModel, Field
from sqlalchemy.orm import Session

from app.core import db as main_db
from app.core.auth import require_admin, require_auth, uses_default_password
from app.core.config import settings
from app.core.db import get_db
from app.services import alert_service, db_move, image_service, monitor_store, project_containers, push_service, resource_history, server_files
from app.services.monitoring_service import AuditService

router = APIRouter(prefix="/api/server", dependencies=[Depends(require_auth)])


def owner(user: str = Depends(require_admin)) -> str:
    """For what reaches beyond DockLiner's own projects."""
    if uses_default_password():
        raise HTTPException(status_code=403, detail="Change the default password first (Settings, Password). Everybody knows it.")
    return user


def _ask(fn, *args, **kw):
    try:
        return fn(*args, **kw)
    except server_files.Conflict as e:
        raise HTTPException(status_code=409, detail=str(e))
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    except PermissionError:
        raise HTTPException(status_code=403, detail="DockLiner may not do this here (permission denied)")
    except OSError as e:
        raise HTTPException(status_code=400, detail=e.strerror or str(e))


def _range(name: str) -> str:
    if name not in resource_history.RANGES:
        raise HTTPException(status_code=422, detail="range must be one of " + ", ".join(resource_history.RANGES))
    return name


# ---------- containers and images ----------

@router.get("/containers")
def containers():
    return {"containers": project_containers.listed()}


@router.get("/images")
def images():
    return {"images": project_containers.images(), "pulls": image_service.pulls()}


@router.get("/images/search")
def image_search(q: str):
    return {"found": _ask(image_service.search, q)}


class Ref(BaseModel):
    ref: str = Field(..., max_length=300)


@router.post("/images/pull")
def image_pull(data: Ref, db: Session = Depends(get_db), user: str = Depends(require_auth)):
    out = _ask(image_service.pull, data.ref)
    AuditService.log(db, "image_pull", target=out["ref"], user=user)
    return out


@router.get("/images/pulls")
def image_pulls():
    return {"pulls": image_service.pulls()}


@router.get("/image")
def image(ref: str):
    return _ask(image_service.details, ref)


@router.get("/image/files")
def image_files(ref: str, path: str = ""):
    return _ask(image_service.files, ref, path)


@router.get("/image/file")
def image_file(ref: str, path: str):
    return _ask(image_service.read, ref, path)


# ---------- monitoring ----------

_look = {"at": 0.0, "found": [], "rate": resource_history._Rates()}


def _processes() -> List[dict]:
    if time.monotonic() - _look["at"] > 1.5:
        _look.update(found=resource_history.processes(_look["rate"]), at=time.monotonic())
    return _look["found"]


_cpu: Dict[str, Any] = {"at": 0.0, "times": None, "cores": []}
_cpu_lock = threading.Lock()


def _cores() -> List[float]:
    """The load of every core since the last look. psutil's own memory is per thread, and requests change threads."""
    with _cpu_lock:
        times = [(sum(t) - getattr(t, "guest", 0) - getattr(t, "guest_nice", 0), t.idle + getattr(t, "iowait", 0)) for t in psutil.cpu_times(percpu=True)]
        before, age = _cpu["times"], time.time() - _cpu["at"]
        if before is None or len(before) != len(times) or age > 60:
            _cpu.update(times=times, at=time.time())
            time.sleep(0.3)
            before, age = times, 1
            times = [(sum(t) - getattr(t, "guest", 0) - getattr(t, "guest_nice", 0), t.idle + getattr(t, "iowait", 0)) for t in psutil.cpu_times(percpu=True)]
        if age >= 0.5:
            _cpu.update(times=times, at=time.time(), cores=[
                round(max(0.0, min(100.0, 100 * (1 - (i1 - i0) / (a1 - a0)))), 1) if a1 > a0 else 0.0 for (a0, i0), (a1, i1) in zip(before, times)])
        return _cpu["cores"]


@router.get("/now")
def now():
    swap, mem = psutil.swap_memory(), psutil.virtual_memory()
    try:
        load = [round(x, 2) for x in psutil.getloadavg()]
    except (OSError, AttributeError):
        load = None
    return {"cores": _cores(), "load": load, "up_since": int(psutil.boot_time()),
            "ram": {"used": mem.total - mem.available, "total": mem.total, "percent": mem.percent},
            "swap": {"used": swap.used, "total": swap.total, "percent": swap.percent},
            "disks": resource_history.disks(), "processes": len(psutil.pids())}


@router.get("/processes")
def processes():
    found = _processes()
    keep = {p["pid"] for k in ("cpu", "ram", "disk_read", "disk_write") for p in sorted(found, key=lambda x: -(x[k] or 0))[:40]}
    return {"total": len(found), "processes": [p for p in found if p["pid"] in keep]}


@router.get("/processes/history")
def processes_history(range: str = "24h", by: str = "cpu"):
    return {"processes": resource_history.top_processes(_range(range), by)}


@router.post("/processes/{pid}/end")
def end_process(pid: int, force: bool = False, db: Session = Depends(get_db), user: str = Depends(owner)):
    try:
        p = psutil.Process(pid)
        name = p.name()
        own = {os.getpid(), os.getppid(), *(x.pid for x in psutil.Process().parents())}
        if pid in own or pid < 2 or name.lower() in ("systemd", "init", "dockerd", "containerd", "sshd", "system", "wininit.exe", "csrss.exe", "services.exe", "lsass.exe"):
            raise HTTPException(status_code=400, detail=f"{name} is needed by the server, so it isn't ended here")
        p.kill() if force else p.terminate()
        gone, alive = psutil.wait_procs([p], timeout=5)
    except psutil.NoSuchProcess:
        raise HTTPException(status_code=404, detail="This process has ended already")
    except psutil.AccessDenied:
        raise HTTPException(status_code=403, detail="DockLiner may not end this process")
    AuditService.log(db, "process_end", target=f"{name} ({pid})", user=user)
    return {"ok": True, "ended": bool(gone), "name": name}


@router.get("/ports")
def ports():
    """What listens on the network."""
    try:
        found = psutil.net_connections(kind="inet")
    except psutil.AccessDenied:
        return {"ports": [], "denied": True}
    names, out = {}, {}
    published = {p["host"]: c for c in project_containers.listed() for p in c["ports"] if p["host"]}
    for c in found:
        tcp = c.type == 1
        if not c.laddr or tcp and c.status != psutil.CONN_LISTEN or not tcp and c.raddr:
            continue
        if not tcp and c.laddr.port >= 32768:  # answers to questions this server asked
            continue
        if c.pid and c.pid not in names:
            try:
                names[c.pid] = psutil.Process(c.pid).name()
            except psutil.Error:
                names[c.pid] = ""
        local = c.laddr.ip.startswith("127.") or c.laddr.ip == "::1"
        e = out.setdefault((c.laddr.port, tcp), {"port": c.laddr.port, "proto": "tcp" if tcp else "udp", "local": True, "process": names.get(c.pid, "") if c.pid else "",
                                                 "container": published.get(c.laddr.port, {}).get("name", ""), "project": published.get(c.laddr.port, {}).get("project", "")})
        e["local"] = e["local"] and local
    return {"ports": sorted(out.values(), key=lambda p: (p["port"], p["proto"]))}


@router.get("/sites")
def sites(range: str = "24h"):
    return {"sites": alert_service.sites(_range(range))}


@router.get("/disks/history")
def disks_history(range: str = "30d"):
    name = _range(range)
    since = int(time.time()) - resource_history.RANGES[name]
    step = max(resource_history.DISK_EVERY, resource_history.RANGES[name] // 200)
    return {"disks": [{"name": d["name"], "points": monitor_store.series("disk", d["name"], since, step)} for d in resource_history.disks()]}


# ---------- alerts ----------

@router.get("/alerts")
def alerts():
    return {"alerts": alert_service.recent(), "limits": alert_service.limits(), "devices": push_service.devices()}


@router.get("/alerts/count")
def alerts_count():
    return {"unseen": alert_service.unseen()}


@router.post("/alerts/seen")
def alerts_seen():
    monitor_store.run("UPDATE mon_alert SET seen = 1 WHERE seen = 0")
    return {"ok": True}


class Limits(BaseModel):
    log_gb: float = Field(1.0, ge=0.01, le=10000)
    disk_percent: int = Field(90, ge=10, le=99)
    ram_percent: int = Field(95, ge=10, le=100)
    sites: bool = True
    containers: bool = True
    logins: bool = True


@router.post("/alerts/limits")
def alerts_limits(data: Limits, tasks: BackgroundTasks, db: Session = Depends(get_db), user: str = Depends(require_admin)):
    monitor_store.put("alerts", data.model_dump())
    AuditService.log(db, "alert_limits", user=user)
    tasks.add_task(alert_service.check_logs)
    return {"ok": True}


class Device(BaseModel):
    endpoint: str = Field(..., max_length=2000)
    p256dh: str = Field("", max_length=200)
    auth: str = Field("", max_length=100)


@router.get("/push/key")
def push_key():
    return {"key": push_service.public_key()}


@router.post("/push/subscribe")
def push_subscribe(data: Device, request: Request, user: str = Depends(require_auth)):
    _ask(push_service.subscribe, user, data.endpoint, data.p256dh, data.auth, request.headers.get("user-agent", ""))
    return {"ok": True}


@router.post("/push/unsubscribe")
def push_unsubscribe(data: Device):
    push_service.unsubscribe(data.endpoint)
    return {"ok": True}


@router.post("/push/test")
def push_test():
    return push_service.send("DockLiner alerts work", "You will get a message like this when something needs you.", "/alerts", "test")


# ---------- database ----------

class Connection(BaseModel):
    host: str = Field("127.0.0.1", min_length=1, max_length=255, pattern=r"^[A-Za-z0-9.:_\-]+$")
    port: int = Field(3306, ge=1, le=65535)
    name: str = Field("dockliner", min_length=1, max_length=64)
    user: str = Field("dockliner", min_length=1, max_length=80)
    password: str = Field(..., min_length=1, max_length=200)
    replace: bool = False
    admin: str = Field("", max_length=80)
    admin_password: str = Field("", max_length=200)


@router.get("/database")
def database():
    e = main_db.engine
    tables = alert_service.table_sizes()
    where = {"server": f"{e.url.host}:{e.url.port or ''}".rstrip(":"), "name": e.url.database, "user": e.url.username} if e.dialect.name != "sqlite" else {
        "server": "", "name": str(Path(e.url.database).resolve()), "user": ""}
    with e.connect() as con:
        version = con.exec_driver_sql("SELECT sqlite_version()" if e.dialect.name == "sqlite" else "SELECT VERSION()").scalar()
    return {"kind": e.dialect.name, "version": str(version).split(" ")[0], **where, "tables": tables,
            "log_bytes": sum(t["bytes"] for t in tables if t["kind"] != "data"), "log_limit_gb": alert_service.limits()["log_gb"],
            "move": db_move.status(), "locked": bool(uses_default_password())}


def _connection(data: Connection) -> dict:
    if data.password != data.password.strip() or any(ord(c) < 32 for c in data.password + data.name + data.user):
        raise HTTPException(status_code=400, detail="The password can't start or end with a space")
    return data.model_dump(include={"host", "port", "name", "user", "password"})


@router.post("/database/test")
def database_test(data: Connection, user: str = Depends(owner)):
    c = _connection(data)
    try:
        if data.admin:
            db_move.create(c, data.admin, data.admin_password)
        return {"ok": True, **db_move.check(c)}
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))
    except Exception as e:
        raise HTTPException(status_code=400, detail=db_move.explain(e))


@router.post("/database/move")
def database_move(data: Connection, db: Session = Depends(get_db), user: str = Depends(owner)):
    if main_db.engine.dialect.name != "sqlite":
        raise HTTPException(status_code=409, detail="DockLiner uses a database server already")
    c = _connection(data)
    try:
        there = db_move.check(c)
    except Exception as e:
        raise HTTPException(status_code=400, detail=db_move.explain(e))
    if there["rows"] and not data.replace:
        raise HTTPException(status_code=409, detail=f"That database already holds {there['rows']} rows of DockLiner")
    AuditService.log(db, "database_move", target=f"mysql {data.host}:{data.port}/{data.name}", user=user)

    def restart() -> None:
        from app.routers.api import restart_server
        time.sleep(1.5)  # the page asks for the state once more before the restart
        restart_server(user)
    _ask(db_move.start, c, data.replace, restart)
    return {"ok": True}


@router.get("/database/move")
def database_move_status():
    return db_move.status()


class Clean(BaseModel):
    days: int = Field(..., ge=1, le=3650)


@router.post("/database/clean")
def database_clean(data: Clean, db: Session = Depends(get_db), user: str = Depends(require_admin)):
    gone = alert_service.clean_logs(data.days)
    AuditService.log(db, "logs_clean", target=f"older than {data.days} days", user=user, details=str(gone))
    alert_service.check_logs()
    return {"deleted": sum(gone.values()), "tables": gone}


@router.get("/database/copy")
def database_copy(tasks: BackgroundTasks, db: Session = Depends(get_db), user: str = Depends(owner)):
    fd, name = tempfile.mkstemp(suffix=".db")
    os.close(fd)
    _ask(db_move.to_file, Path(name))
    AuditService.log(db, "database_copy", user=user)
    tasks.add_task(Path(name).unlink, missing_ok=True)
    return FileResponse(name, filename=f"dockliner-{datetime.now():%Y-%m-%d}.db", media_type="application/octet-stream", background=tasks)


# ---------- files of the server ----------

class PathBody(BaseModel):
    path: str = Field(..., max_length=4096)
    to: str = Field("", max_length=4096)
    text: str = ""
    version: str = ""
    new: bool = False
    forever: bool = False


def _done(db: Session, user: str, action: str, target: str, result):
    AuditService.log(db, "server_file_" + action, target=target, user=user)
    return {"ok": True, "result": result}


@router.get("/files")
def files(path: str = "", user: str = Depends(owner)):
    return {**_ask(server_files.listing, path), "places": server_files.places()}


@router.get("/files/read")
def files_read(path: str, user: str = Depends(owner)):
    return _ask(server_files.read, path)


@router.get("/files/size")
def files_size(path: str, user: str = Depends(owner)):
    return _ask(server_files.folder_size, path)


@router.post("/files/write")
def files_write(d: PathBody, db: Session = Depends(get_db), user: str = Depends(owner)):
    return _done(db, user, "create" if d.new else "edit", d.path, _ask(server_files.write, d.path, d.text, d.version, d.new))


@router.post("/files/folder")
def files_folder(d: PathBody, db: Session = Depends(get_db), user: str = Depends(owner)):
    return _done(db, user, "folder", f"{d.path} {d.to}", _ask(server_files.make_folder, d.path, d.to))


@router.post("/files/rename")
def files_rename(d: PathBody, db: Session = Depends(get_db), user: str = Depends(owner)):
    return _done(db, user, "move", f"{d.path} -> {d.to}", _ask(server_files.rename, d.path, d.to))


@router.post("/files/copy")
def files_copy(d: PathBody, db: Session = Depends(get_db), user: str = Depends(owner)):
    return _done(db, user, "copy", f"{d.path} -> {d.to}", _ask(server_files.copy, d.path, d.to))


@router.post("/files/chmod")
def files_chmod(d: PathBody, db: Session = Depends(get_db), user: str = Depends(owner)):
    return _done(db, user, "chmod", f"{d.path} {d.to}", _ask(server_files.chmod, d.path, d.to))


@router.post("/files/delete")
def files_delete(d: PathBody, db: Session = Depends(get_db), user: str = Depends(owner)):
    return _done(db, user, "delete" if d.forever else "trash", d.path, _ask(server_files.remove, d.path, d.forever))


@router.get("/files/trash")
def files_trash(user: str = Depends(owner)):
    return {"items": server_files.trash()}


@router.post("/files/trash/restore")
def files_trash_restore(d: PathBody, db: Session = Depends(get_db), user: str = Depends(owner)):
    return _done(db, user, "restore", d.path, _ask(server_files.restore, d.path))


@router.post("/files/trash/erase")
def files_trash_erase(d: PathBody, db: Session = Depends(get_db), user: str = Depends(owner)):
    return _done(db, user, "erase", d.path, _ask(server_files.erase, d.path))


@router.post("/files/upload")
def files_upload(folder: str = Form(...), replace: bool = Form(False), files: List[UploadFile] = File(...),
                 db: Session = Depends(get_db), user: str = Depends(owner)):
    out = []
    for f in files:
        target = _ask(server_files.upload_target, folder, f.filename or "", replace)

        def save(target=target, f=f):
            fd, tmp = tempfile.mkstemp(prefix=".dl-", dir=target.parent)
            try:
                with os.fdopen(fd, "wb") as to:
                    shutil.copyfileobj(f.file, to, 1024 * 1024)
                os.chmod(tmp, target.stat().st_mode & 0o7777 if target.exists() else 0o644)
                os.replace(tmp, target)
            finally:
                Path(tmp).unlink(missing_ok=True)
        _ask(save)
        out.append(str(target))
    return _done(db, user, "upload", ", ".join(out), out)


@router.get("/files/download")
def files_download(path: str, tasks: BackgroundTasks, db: Session = Depends(get_db), user: str = Depends(owner)):
    p = _ask(server_files.resolve, path).resolve()
    if p.is_dir():
        packed = _ask(server_files.zipped, str(p))
        tasks.add_task(packed.unlink, missing_ok=True)
        file, name = packed, (p.name or "files") + ".zip"
    else:
        file, name = _ask(server_files._regular, str(p)), p.name
    AuditService.log(db, "server_file_download", target=str(p), user=user)
    return FileResponse(file, media_type="application/octet-stream", background=tasks,
                        headers={"Content-Disposition": f"attachment; filename*=UTF-8''{quote(name)}"})
