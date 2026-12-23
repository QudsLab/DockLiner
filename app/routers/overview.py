from pathlib import Path
from typing import Optional

from fastapi import APIRouter, Depends, HTTPException, Query
from sqlalchemy import or_
from sqlalchemy.orm import Session

from app.core.auth import require_auth
from app.core.db import get_db
from app.models.project import AuditLog, ErrorLog, Notification, OperationLog, Project, SystemLog
from app.core.config import settings
from app.services import jobs, resource_history
from app.services import overview_service as overview
from app.services.cleanup_service import CleanupService
from app.services.dockliner_service import DockLinerService
from app.services.monitoring_service import AuditService

router = APIRouter(prefix="/api/overview", dependencies=[Depends(require_auth)])


@router.get("/dashboard")
def dashboard(db: Session = Depends(get_db)):
    return overview.dashboard(db)


@router.get("/docker")
def docker():
    return overview.docker()


@router.get("/containers")
def containers():
    keys = ("ID", "Names", "Image", "State", "Status", "Ports")
    return {"containers": [{k: c.get(k) or "" for k in keys} for c in DockLinerService.list_containers()]}


@router.get("/images")
def images():
    keys = ("ID", "Repository", "Tag", "Size")
    return {"images": [{k: i.get(k) or "" for k in keys} for i in DockLinerService.list_images()]}


@router.get("/projects")
def projects(live: bool = True, db: Session = Depends(get_db)):
    return {"projects": overview.projects(db, live)}


@router.get("/projects/{pid}")
def project(pid: int, db: Session = Depends(get_db)):
    p = db.query(Project).filter(Project.id == pid).first()
    if not p:
        raise HTTPException(status_code=404, detail="Not found")
    return overview.project_status(db, p)


@router.get("/folders")
def folders(db: Session = Depends(get_db)):
    """Project folders nobody uses, with their sizes: this reads the disk, so it is on its own."""
    return {"folders": [{k: o[k] for k in ("name", "type", "path", "size")} for o in CleanupService.scan_projects(db)]}


# ---------- running work ----------

@router.get("/jobs")
def running_jobs(db: Session = Depends(get_db)):
    names = dict(db.query(Project.id, Project.name).all())
    return {"jobs": [{**j.public(), "project": names.get(j.project_id, "")} for j in jobs.active()]}


@router.post("/jobs/{job_id}/stop")
def stop_job(job_id: str, db: Session = Depends(get_db), user: str = Depends(require_auth)):
    """job_id: the id from /jobs, or the op_key of a running operation."""
    job = jobs.find(job_id)
    if not job:
        raise HTTPException(status_code=404, detail="This is not running any more")
    if not job.stoppable:
        raise HTTPException(status_code=409, detail=f"{job.what} can't be stopped; it ends by itself in a moment")
    job.stop(user)
    AuditService.log(db, "job_stop", target=job.what, user=user)
    return job.public()


def _operation(r) -> dict:
    return {"tag": r.op_type, "level": r.status, "title": r.line, "op_key": r.op_key}


# kind: (table, time column, columns the search looks in, what the page shows)
_LOGS = {
    "operations": (OperationLog, "created_at", ("line", "op_type", "op_key"), _operation),
    "system": (SystemLog, "created_at", ("message", "details", "source"),
               lambda r: {"tag": r.source, "level": r.level, "title": r.message, "details": r.details}),
    "errors": (ErrorLog, "created_at", ("message", "stack", "url", "source"),
               lambda r: {"tag": r.source, "level": r.level, "title": r.message,
                          "details": "\n".join(x for x in (r.url, r.user_agent, r.stack) if x)}),
    "audit": (AuditLog, "timestamp", ("action", "target", "user", "ip", "details"),
              lambda r: {"tag": r.user or "-", "level": "info", "title": f"{r.action} {r.target or ''}".strip(),
                         "details": "\n".join(x for x in (r.details, r.ip and f"IP {r.ip}", r.user_agent) if x)}),
    "notifications": (Notification, "created_at", ("title", "body"),
                      lambda r: {"tag": "server", "level": r.level, "title": r.title, "details": r.body}),
}


@router.get("/logs/{kind}")
def logs(kind: str, before: Optional[int] = None, limit: int = 100, search: str = "", project: Optional[int] = None,
         db: Session = Depends(get_db)):
    """One kind of log, newest first. `next` is the `before` of the older part, null at the end."""
    if kind not in _LOGS:
        raise HTTPException(status_code=404, detail="Unknown log")
    table, time_column, searched, show = _LOGS[kind]
    limit = max(1, min(limit, 500))
    q = db.query(table)
    if kind == "operations":  # one row per operation: its last line
        q = q.filter(table.op_key.isnot(None), table.status.in_(jobs.FINAL))
    if before is not None:
        q = q.filter(table.id < before)
    if project is not None and hasattr(table, "project_id"):
        q = q.filter(table.project_id == project)
    if search.strip():
        q = q.filter(or_(*(getattr(table, c).contains(search.strip(), autoescape=True) for c in searched)))
    rows = q.order_by(table.id.desc()).limit(limit).all()
    names = dict(db.query(Project.id, Project.name).all())
    items = []
    for r in rows:
        at, pid = getattr(r, time_column), getattr(r, "project_id", None)
        items.append({"id": r.id, "at": at.isoformat() + "Z" if at else None, "project_id": pid,
                      "project": names.get(pid, f"project #{pid}") if pid else "", **show(r)})
    return {"items": items, "next": rows[-1].id if len(rows) == limit else None}


# ---------- resources ----------

@router.get("/resources/live")
def resources_live():
    return resource_history.live()


@router.get("/resources/containers")
def resources_containers():
    return resource_history.containers_now()


@router.get("/resources")
def resources(range: str = "24h", container: str = ""):
    if range not in resource_history.RANGES:
        raise HTTPException(status_code=422, detail="range must be one of " + ", ".join(resource_history.RANGES))
    out = resource_history.history(range, container)
    if not container:
        out["containers"] = resource_history.containers(range)
    return out


# ---------- log files ----------

def _log_files() -> dict:
    root = Path(__file__).resolve().parents[2]
    found = [f for folder in {root, Path.cwd(), Path(settings.LOGS_DIR).resolve()} for f in folder.glob("*.log") if f.is_file()]
    return {f.name: f for f in found}


@router.get("/log-files")
def log_files():
    return {"files": [{"name": n, "size": f.stat().st_size, "changed_at": int(f.stat().st_mtime)} for n, f in sorted(_log_files().items())]}


@router.get("/log-files/{name}")
def log_file(name: str, tail: int = Query(1000, ge=1, le=20000)):
    f = _log_files().get(name)  # only a name from the list, never a path
    if not f:
        raise HTTPException(status_code=404, detail="Not found")
    with f.open("rb") as src:
        src.seek(max(0, f.stat().st_size - 4 * 1024 * 1024))
        text = src.read().decode("utf-8", errors="replace")
    return {"logs": "\n".join(text.splitlines()[-tail:])}
