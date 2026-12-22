from fastapi import APIRouter, Depends, HTTPException
from sqlalchemy.orm import Session

from app.core.auth import require_auth
from app.core.db import get_db
from app.models.project import Project
from app.services import overview_service as overview
from app.services.cleanup_service import CleanupService
from app.services.dockliner_service import DockLinerService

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
