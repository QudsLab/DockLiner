"""What the Dashboard, Projects and project pages show. The pages load first and then ask for
this as JSON, so nothing here can hold up opening a page."""
import json
import socket
import threading
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from typing import Any, Dict, List

from sqlalchemy import func

from app.models.project import OperationLog, Project
from app.services.cleanup_service import CleanupService
from app.services.dockliner_service import DockLinerService
from app.services.project_status_service import ProjectStatusService

_ips = {"public": "", "private": "", "at": 0.0}
_ips_lock = threading.Lock()
_pool = ThreadPoolExecutor(max_workers=8, thread_name_prefix="overview")


def _look_up_ips() -> None:
    try:
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
                s.settimeout(2)
                s.connect(("8.8.8.8", 53))
                _ips["private"] = s.getsockname()[0]
        except Exception:
            pass
        try:
            with urllib.request.urlopen("https://api.ipify.org?format=json", timeout=5) as r:
                _ips["public"] = json.loads(r.read().decode()).get("ip") or ""
        except Exception:
            pass
        # Look again in an hour, or in a minute when there was no answer.
        _ips["at"] = time.time() - (0 if _ips["public"] else 3540)
    finally:
        _ips_lock.release()


def addresses() -> Dict[str, Any]:
    """The last known addresses. They are looked up in the background: nothing waits for
    another website. `pending` says that an answer is on its way."""
    if time.time() - _ips["at"] > 3600 and _ips_lock.acquire(blocking=False):
        threading.Thread(target=_look_up_ips, daemon=True).start()
    return {"public": _ips["public"], "private": _ips["private"], "pending": _ips_lock.locked()}


def dashboard(db) -> Dict[str, Any]:
    return {
        "projects": db.query(func.count(Project.id)).scalar(),
        "orphan_downloads": len(CleanupService.scan_downloads(sizes=False)),
        "ips": addresses(),
    }


def docker() -> Dict[str, Any]:
    if not DockLinerService.docker_installed():
        return {"installed": False, "running": False, "version": "", "containers": 0, "active": 0, "images": 0}
    images = _pool.submit(DockLinerService.list_images)
    version = _pool.submit(DockLinerService.docker_version)
    containers = DockLinerService.list_containers()
    running = DockLinerService.docker_running()
    return {
        "installed": True, "running": running,
        "version": version.result() if running else "",
        "containers": len(containers),
        "active": sum(1 for c in containers if str(c.get("State", "")).lower() == "running"),
        "images": len(images.result()),
    }


def _build_states(db) -> Dict[int, str]:
    """The last build of every project, in one query."""
    last = (db.query(func.max(OperationLog.id))
            .filter(OperationLog.op_type.in_(("build", "deploy", "update")))
            .group_by(OperationLog.project_id))
    rows = db.query(OperationLog.project_id, OperationLog.status).filter(OperationLog.id.in_(last)).all()
    return {pid: ProjectStatusService.build_label(status) for pid, status in rows}


def projects(db, live: bool = True) -> List[Dict[str, Any]]:
    """live=False gives the last saved container states without asking Docker."""
    items = db.query(Project).all()
    if live and items:
        for p in items:
            label = ProjectStatusService.container_status_label(p)
            if p.status != label:
                p.status = label
        db.commit()
    builds = _build_states(db)
    return [{
        "id": p.id, "name": p.name, "labels": p.labels or "", "repo": p.github_repo_url or "",
        "branch": p.branch or "", "locked": bool(p.locked), "status": p.status or "idle",
        "build_status": builds.get(p.id, "not_built"),
    } for p in items]


def project_status(db, p: Project) -> Dict[str, Any]:
    return {**ProjectStatusService.sync_status(db, p), "name": p.name, "locked": bool(p.locked),
            "path": str(p.deploy_path or ""), "mode": p.command_mode or "compose"}
