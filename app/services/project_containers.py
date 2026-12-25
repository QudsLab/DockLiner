"""Which containers and images on this server belong to DockLiner projects, and which to others."""
import re
from pathlib import Path
from typing import Any, Dict, List, Optional

from app.core.db import SessionLocal
from app.models.project import Project
from app.services.dockliner_service import DockLinerService

_PORT = re.compile(r"(?:(?P<ip>.*):(?P<from>\d+)(?:-(?P<from2>\d+))?->)?(?P<to>\d+)(?:-(?P<to2>\d+))?/(?P<proto>\w+)$")


def ports(text: str) -> List[Dict[str, Any]]:
    """'0.0.0.0:50037->5000/tcp, [::]:50037->5000/tcp' -> one entry: {host, container, proto, local}.
    `local`: only this server itself can reach it. host is None when the port is not published."""
    out: Dict[tuple, Dict[str, Any]] = {}
    for part in (text or "").split(","):
        m = _PORT.match(part.strip())
        if not m:
            continue
        ip = (m["ip"] or "").strip("[]")
        local = ip.startswith("127.") or ip == "::1"
        first, last = int(m["to"]), int(m["to2"] or m["to"])
        for i in range(min(last - first, 99) + 1):
            host = int(m["from"]) + i if m["from"] else None
            entry = out.setdefault((host, first + i, m["proto"]), {"host": host, "container": first + i, "proto": m["proto"], "local": local})
            entry["local"] = entry["local"] and local
    published = {(p["container"], p["proto"]) for p in out.values() if p["host"]}
    return [p for p in out.values() if p["host"] or (p["container"], p["proto"]) not in published]


def _label(labels: str, key: str) -> str:
    m = re.search(rf"(?:^|,){re.escape(key)}=(.*?)(?=,[\w.\-/]+=|$)", labels or "")
    return m[1] if m else ""


def _projects() -> List[Dict[str, str]]:
    db = SessionLocal()
    try:
        return [{"name": n, "folder": str(Path(str(d or "")).resolve()), "mode": m or "compose", "id": i}
                for i, n, d, m in db.query(Project.id, Project.name, Project.deploy_path, Project.command_mode).all()]
    finally:
        db.close()


def _owner(c: Dict[str, Any], projects: List[Dict[str, str]]) -> Optional[Dict[str, str]]:
    folder = _label(c.get("Labels") or "", "com.docker.compose.project.working_dir")
    names = str(c.get("Names") or "").split(",")
    for p in projects:
        if folder:
            if Path(folder) == Path(p["folder"]) or Path(p["folder"]) in Path(folder).parents:
                return p
        elif p["name"] in names:
            return p
    return None


def listed() -> List[Dict[str, Any]]:
    projects, out = _projects(), []
    for c in DockLinerService.list_containers():
        if "dockliner.look=1" in (c.get("Labels") or ""):  # made for a moment to read an image
            continue
        p = _owner(c, projects)
        out.append({"id": c.get("ID") or "", "name": str(c.get("Names") or "").split(",")[0], "image": c.get("Image") or "",
                    "state": str(c.get("State") or "").lower(), "status": c.get("Status") or "", "ports": ports(c.get("Ports") or ""),
                    "project": p["name"] if p else "", "project_id": p["id"] if p else None})
    return sorted(out, key=lambda c: (not c["project"], c["state"] != "running", c["name"].lower()))


def images() -> List[Dict[str, Any]]:
    """`use`: project, others (only containers DockLiner didn't make use it), rollback or free."""
    found = listed()
    mine: Dict[str, set] = {}
    others: Dict[str, set] = {}
    for c in found:
        into = mine if c["project"] else others
        ref = c["image"]
        for key in {ref, ref if ":" in ref.rsplit("/", 1)[-1] or "@" in ref else ref + ":latest", ref.replace("sha256:", "")[:12]}:
            into.setdefault(key, set()).add(c["project"] or c["name"])
    kept = _rollbacks()
    out = []
    for i in DockLinerService.list_images():
        repo, tag, iid = i.get("Repository") or "<none>", i.get("Tag") or "<none>", str(i.get("ID") or "").replace("sha256:", "")[:12]
        name = f"{repo}:{tag}"
        by = mine.get(name, set()) | mine.get(iid, set())
        foreign = others.get(name, set()) | others.get(iid, set())
        use = "rollback" if repo == "dockliner-keep" else "project" if by else "others" if foreign else "free"
        out.append({"id": iid, "name": name, "repo": repo, "tag": tag, "size": i.get("Size") or "", "created": i.get("CreatedSince") or "",
                    "use": use, "by": sorted(kept.get(tag, set()) if use == "rollback" else by or foreign)})
    order = {"project": 0, "free": 1, "rollback": 2, "others": 3}
    return sorted(out, key=lambda i: (order[i["use"]], i["name"].lower()))


def _rollbacks() -> Dict[str, set]:
    """The tag of a kept image -> the projects that can go back to it."""
    from app.services import backup_service as b
    names = {str(p["id"]): p["name"] for p in _projects()}
    out: Dict[str, set] = {}
    for path in b.BASE.glob("*/*/meta.json"):
        m = b._read_json(path) or {}
        for i in (m.get("release") or m).get("images") or []:
            out.setdefault(b._tag(i["id"]).split(":")[1], set()).add(names.get(path.parent.parent.name, "deleted project"))
    return out
