"""Tools offered by the remote MCP endpoint. Each one needs a permission (scope).

There is deliberately no shell on the host, no project deletion, and no way to read DockLiner's
own .env, database, saved GitHub tokens or MCP keys.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path
from typing import Any, Callable, Dict, List, Literal, Optional, Tuple, Union

import yaml
from pydantic import BaseModel, ConfigDict, Field

from app.core.config import is_port_free, settings
from app.core.db import PENDING_MIGRATION_OPS, SessionLocal
from app.models.project import AccessToken, OperationLog, Project
from app.services import backup_service as backups
from app.services import jobs
from app.services.deploy_service import DeployService, claim_project, release_project, run_claimed
from app.services.dockliner_service import DockLinerService
from app.services.file_scanner import scan_local_dir
from app.services.project_status_service import ProjectStatusService
from app.services.self_update_service import SelfUpdateService

MAX_FILE = 1024 * 1024
MAX_LIST = 1000
MANIFEST = ".dockliner-manifest.json"


class ToolError(Exception):
    """A problem to report to the caller as it is."""


# ---------- arguments ----------

class Args(BaseModel):
    model_config = ConfigDict(extra="forbid")


class ProjectArg(Args):
    project: Union[int, str] = Field(description="Project id or exact name")


class LogsArgs(ProjectArg):
    tail: int = Field(200, ge=1, le=2000, description="Lines per service")


class OperationArgs(ProjectArg):
    op_key: str = Field(max_length=64, description="op_key returned by deploy, start, stop, restart or create_project")
    after_id: int = Field(0, ge=0, description="Return only lines after this id (last_id of the previous call)")
    wait_seconds: int = Field(0, ge=0, le=20, description="Wait up to this long for the operation to finish")


class StopArgs(ProjectArg):
    op_key: str = Field(max_length=64, description="op_key of the running operation")


class PathArgs(ProjectArg):
    path: str = Field(min_length=1, max_length=1000, description="Path relative to the project folder")


class ListArgs(ProjectArg):
    path: str = Field(".", max_length=1000)
    recursive: bool = False


class ReadArgs(PathArgs):
    offset: int = Field(1, ge=1, description="First line, from 1")
    limit: int = Field(2000, ge=1, le=10000, description="Number of lines")


class WriteArgs(PathArgs):
    content: str
    overwrite: bool = Field(False, description="Must be true to replace an existing file")


class EditArgs(PathArgs):
    old_text: str = Field(min_length=1, description="Exact text; must occur once unless replace_all")
    new_text: str
    replace_all: bool = False


class DeleteArgs(PathArgs):
    recursive: bool = Field(False, description="Must be true to delete a folder that isn't empty")


class MoveArgs(ProjectArg):
    source: str = Field(min_length=1, max_length=1000)
    destination: str = Field(min_length=1, max_length=1000)


class DeployArgs(ProjectArg):
    ref: Optional[str] = Field(None, max_length=200, description="Branch, tag or full commit SHA. Omit to keep the current one")
    force: bool = Field(False, description="Rebuild and recreate even when nothing changed")
    backup: bool = Field(True, description="Back up the volumes and the project folder before the containers are replaced. Only pass false when the user agrees")


class BackupArgs(ProjectArg):
    note: str = Field("", max_length=200)


class RestoreArgs(ProjectArg):
    backup_id: str = Field(max_length=40, description="id from list_backups")


class HistoryArgs(ProjectArg):
    path: str = Field("", max_length=1000, description="Only copies of this path")


class RestoreFileArgs(ProjectArg):
    copy_id: str = Field(max_length=40, description="id from file_history")


class CreateArgs(Args):
    repo_url: str = Field(max_length=300, description="https://github.com/owner/repo")
    ref: Optional[str] = Field(None, max_length=200, description="Branch, tag or full commit SHA. Defaults to the repository's default branch")
    name: Optional[str] = Field(None, max_length=100, description="Defaults to the repository name")
    compose_file: Optional[str] = Field(None, max_length=200, description="Detected when omitted")
    env: str = Field("", max_length=MAX_FILE, description=".env content the app needs")
    host_port: Optional[int] = Field(None, ge=1, le=65535, description="Only for a repository with a Dockerfile and no compose file. A free port is chosen when omitted")
    container_port: Optional[int] = Field(None, ge=1, le=65535, description="Same case: the port the app listens on. Defaults to the Dockerfile's EXPOSE")
    deploy: bool = Field(True, description="Build and start it right away")


class ReposArgs(Args):
    search: str = Field("", max_length=100, description="Part of owner/name")


class CheckArgs(ProjectArg):
    path: str = Field("/", max_length=500, pattern=r"^/[!-~]*$")
    port: Optional[int] = Field(None, ge=1, le=65535, description="Published port; every published port is tried when omitted")
    wait_seconds: int = Field(10, ge=0, le=20, description="Keep trying this long while the app starts")


class ComposeArgs(Args):
    name: str = Field(max_length=100)
    compose: str = Field(min_length=1, max_length=MAX_FILE, description="docker-compose.yml content")
    env: str = Field("", max_length=MAX_FILE, description=".env content")


class ContainerArgs(Args):
    container: str = Field(max_length=200, description="Container name or id")


class ContainerLogsArgs(ContainerArgs):
    tail: int = Field(200, ge=1, le=2000)


class ContainerActionArgs(ContainerArgs):
    action: Literal["start", "stop", "restart", "remove"]
    force: bool = Field(False, description="For remove: also when it is running")


class ExecArgs(ContainerArgs):
    command: List[str] = Field(min_length=1, max_length=100, description='Program and arguments, e.g. ["sh", "-c", "ls /app"]')
    timeout: int = Field(60, ge=1, le=120, description="Seconds to wait; the command itself may keep running after that")


class ImageArgs(Args):
    image: str = Field(max_length=300, description="Image name:tag or id")


# ---------- helpers ----------

_REF_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9._/+-]*$")
_REPO_PART = re.compile(r"^[A-Za-z0-9_.-]+$")


def _check_ref(ref: str) -> str:
    # A leading "-" would be read by git as an option.
    if not _REF_RE.match(ref) or ".." in ref or ref.endswith(("/", ".lock")):
        raise ToolError("Invalid branch, tag or commit")
    return ref


def _find(db, which: Union[int, str]) -> Project:
    p = None
    if isinstance(which, str):
        p = db.query(Project).filter(Project.name == which).first()
    if p is None and str(which).isdigit():
        p = db.query(Project).filter(Project.id == int(which)).first()
    if p is None:
        raise ToolError(f"Project not found: {which}")
    return p


def _unlocked(p: Project) -> Project:
    if p.locked:
        raise ToolError("Project is locked; unlock it in DockLiner first")
    return p


def _token(db, p: Optional[Project] = None) -> Tuple[Optional[int], Optional[str]]:
    tok = None
    if p is not None and p.token_id:
        tok = db.query(AccessToken).filter(AccessToken.id == p.token_id).first()
    tok = tok or db.query(AccessToken).first()
    return (tok.id, str(tok.token)) if tok else (None, None)


def _github(path: str, token: Optional[str]) -> Any:
    """GET api.github.com with a token saved in DockLiner. The token is never returned."""
    req = urllib.request.Request("https://api.github.com" + path, headers={
        "Accept": "application/vnd.github+json", "User-Agent": "DockLiner", **({"Authorization": f"Bearer {token}"} if token else {})})
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read())


def _repo_access(db, owner: str, repo: str) -> Tuple[Optional[int], Optional[str], Optional[str]]:
    """(token id, token, default branch) using the first saved token that can read the repo."""
    for tok in [*db.query(AccessToken).order_by(AccessToken.id).all(), None]:
        secret = str(tok.token) if tok else None
        try:
            return (tok.id if tok else None), secret, _github(f"/repos/{owner}/{repo}", secret).get("default_branch")
        except urllib.error.HTTPError as e:
            if e.code in (403, 429) and tok is None:  # anonymous API limit: ask with git instead
                try:
                    r = subprocess.run(["git", "ls-remote", "--symref", f"https://github.com/{owner}/{repo}.git", "HEAD"], capture_output=True, text=True,
                                       timeout=30, env={**os.environ, "GIT_TERMINAL_PROMPT": "0", "GCM_INTERACTIVE": "never"})
                except (OSError, subprocess.TimeoutExpired):
                    return None, None, None
                head = re.search(r"^ref: refs/heads/(\S+)\s+HEAD", r.stdout, re.M)
                return None, None, head[1] if head else None
        except (OSError, ValueError):
            raise ToolError("GitHub can't be reached from the server")
    raise ToolError("Repository not found, or none of the GitHub tokens saved in DockLiner can read it")


def _repo_url(url: Optional[str]) -> str:
    return re.sub(r"//[^/@]*@", "//", url or "")  # never show credentials saved in a URL


def _root(p: Project) -> Path:
    root, base = Path(str(p.deploy_path)).resolve(), Path(settings.PROJECTS_DIR).resolve()
    if base not in root.parents:
        raise ToolError("This project's folder is outside the DockLiner projects folder; edit it in the web UI")
    return root


def _path(p: Project, rel: str, write: bool = False) -> Tuple[Path, str]:
    """Resolve rel inside the project. resolve() follows links, so a link that leads
    out of the project is refused as well."""
    root = _root(p)
    if "\0" in rel:
        raise ToolError("Invalid path")
    target = (root / rel).resolve()
    if target != root and root not in target.parents:
        raise ToolError("Path is outside the project folder")
    name = target.relative_to(root).as_posix()
    parts = [x.lower().rstrip(". ") for x in target.relative_to(root).parts]
    if write and (target == root or ".git" in parts or parts[-1:] == [MANIFEST]):
        raise ToolError("That path can't be changed")
    return target, name


def _mirror_field(p: Project, name: str) -> Optional[str]:
    """DockLiner keeps the edited .env/compose/Dockerfile in its database and writes
    them back on each deploy, so an edit must be saved there too."""
    if name == ".env":
        return "env_content"
    if name == "Dockerfile":
        return "dockerfile_content"
    if name == str(p.compose_file or ""):
        return "compose_content"
    return None


def _keep(p: Project, target: Path, action: str) -> Optional[str]:
    try:
        return backups.keep_file(p, target, action)
    except (backups.BackupError, OSError) as e:
        raise ToolError(f"Not changed: {e}")


def _save(db, p: Project, target: Path, name: str, data: bytes) -> None:
    if len(data) > MAX_FILE:
        raise ToolError("File is larger than 1 MB")
    if target.is_file() and target.read_bytes() != data:
        _keep(p, target, "edit")
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(data)  # in place: replacing the inode would detach bind-mounted files
    field = _mirror_field(p, name)
    if field:
        setattr(p, field, data.decode("utf-8"))
        db.commit()


def _text(target: Path) -> str:
    if not target.is_file():
        raise ToolError("File not found")
    if target.stat().st_size > MAX_FILE:
        raise ToolError("File is larger than 1 MB")
    data = target.read_bytes()
    try:
        if b"\0" in data:
            raise ValueError
        return data.decode("utf-8")
    except ValueError:
        raise ToolError("Not a UTF-8 text file")


def _start(p: Project, what: str, fn: Callable, *args, **kwargs) -> Dict[str, Any]:
    """Run fn(project copy, op_key, ...) in the background, one operation per project."""
    pid, op_key = p.id, uuid.uuid4().hex[:12]
    busy = claim_project(pid, what, op_key=op_key)
    if busy:
        raise ToolError(f"{busy} is already running for this project; wait for it to finish, or stop it with stop_operation")
    try:
        copy = DeployService._own_copy(p)

        def run() -> None:
            try:
                fn(copy, op_key, *args, **kwargs)
            except Exception as e:  # always leave a final status, or the caller waits forever
                DeployService._make_logger(pid, "update", op_key)[1]("error", f"failed: {type(e).__name__}: {e}")

        threading.Thread(target=run_claimed, args=(pid, run), daemon=True).start()
    except Exception:
        release_project(pid)
        raise
    return {"project_id": pid, "op_key": op_key, "next": "Call get_operation with this op_key to follow it"}


# ---------- read ----------

def server_status(db, a: Args) -> Any:
    info = SelfUpdateService.info()
    return {
        "version": settings.VERSION, "commit": info.get("commit"), "branch": info.get("branch"),
        "docker_running": DockLinerService.docker_running(), "projects": db.query(Project).count(),
        "disk_free_gb": round(shutil.disk_usage(settings.PROJECTS_DIR).free / 1e9, 1),
        "pending_migrations": len(PENDING_MIGRATION_OPS),
    }


def _summary(db, p: Project) -> Dict[str, Any]:
    deployed = ProjectStatusService.last_deployed(db, p)
    return {
        "id": p.id, "name": p.name, "status": p.status, "build_status": p.build_status,
        "source_type": p.source_type, "repo": _repo_url(p.github_repo_url), "ref": p.branch or p.release_tag,
        "locked": bool(p.locked), "last_deployed": deployed.isoformat() if deployed else None,
    }


def list_projects(db, a: Args) -> Any:
    projects = db.query(Project).order_by(Project.name).all()
    try:
        for p in projects:
            ProjectStatusService.sync_status(db, p, commit=False)
        db.commit()
    except Exception:
        db.rollback()
    return [_summary(db, p) for p in projects]


def get_project(db, a: ProjectArg) -> Any:
    p = _find(db, a.project)
    try:
        ProjectStatusService.sync_status(db, p, commit=True)
    except Exception:
        db.rollback()
    out = _summary(db, p)
    out.update(mode=p.command_mode or p.deploy_method, compose_file=p.compose_file)
    rows = (db.query(OperationLog.op_key, OperationLog.op_type, OperationLog.status, OperationLog.created_at)
            .filter(OperationLog.project_id == p.id, OperationLog.status.in_(jobs.FINAL), OperationLog.op_key.isnot(None))
            .order_by(OperationLog.id.desc()).limit(5).all())
    out["recent_operations"] = [{"op_key": r[0], "type": r[1], "status": r[2], "at": r[3].isoformat() if r[3] else None} for r in rows]
    return out


def project_logs(db, a: LogsArgs) -> Any:
    p = _find(db, a.project)
    return {"logs": DockLinerService.compose_logs(str(p.deploy_path), p.compose_file, tail=a.tail)[-200_000:]}


def get_operation(db, a: OperationArgs) -> Any:
    pid = _find(db, a.project).id
    q = lambda: db.query(OperationLog).filter(OperationLog.project_id == pid, OperationLog.op_key == a.op_key)
    deadline = time.monotonic() + a.wait_seconds
    while True:
        final = q().filter(OperationLog.status.in_(jobs.FINAL)).order_by(OperationLog.id.desc()).first()
        if final or time.monotonic() >= deadline:
            break
        db.rollback()  # end the read transaction, or some databases keep showing the old snapshot
        time.sleep(1)
    rows = q().filter(OperationLog.id > a.after_id).order_by(OperationLog.id).limit(500).all()
    return {
        "status": final.status if final else ("running" if rows or a.after_id else "no output yet"),
        "lines": [(r.line or "")[:2000] for r in rows],
        "last_id": rows[-1].id if rows else a.after_id, "more": len(rows) == 500,
    }


def stop_operation(db, a: StopArgs) -> Any:
    job = jobs.get(_find(db, a.project).id)
    if not job or job.op_key != a.op_key:
        raise ToolError("This operation is not running")
    job.stop("an MCP client")
    return {"stopping": True, "effect": job.public()["effect"], "next": "Call get_operation with this op_key until its status is stopped, success or error"}


def list_versions(db, a: ProjectArg) -> Any:
    p = _find(db, a.project)
    owner, repo = DeployService._parse_github_url(p.github_repo_url)
    if not owner or not _REPO_PART.match(owner) or not _REPO_PART.match(repo or ""):
        raise ToolError("Not a GitHub project")
    token = _token(db, p)[1]
    r = None
    for t in ([token, None] if token else [None]):  # public repo + expired token
        r = subprocess.run(["git", "ls-remote", "--heads", "--tags", "--refs", f"https://github.com/{owner}/{repo}.git"],
                           env=DeployService._git_env(t), capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=45)
        if r.returncode == 0:
            break
    if r.returncode != 0:
        raise ToolError("Could not read the repository; check that it exists and the saved GitHub token can access it")
    heads, tags = [], []
    for line in r.stdout.splitlines():
        sha, _, ref = line.partition("\t")
        if ref.startswith("refs/heads/"):
            heads.append({"name": ref[11:], "commit": sha})
        elif ref.startswith("refs/tags/"):
            tags.append({"name": ref[10:], "commit": sha})
    tags.sort(key=lambda t: [(1, int(x), "") if x.isdigit() else (0, 0, x) for x in re.findall(r"\d+|\D+", t["name"])], reverse=True)
    return {"current": p.branch or p.release_tag, "tags": tags[:100], "branches": heads[:100]}


# ---------- files ----------

def list_files(db, a: ListArgs) -> Any:
    p = _find(db, a.project)
    start, _ = _path(p, a.path)
    if not start.is_dir():
        raise ToolError("Folder not found")
    root, out = _root(p), []
    for folder, dirs, files in os.walk(start):
        dirs[:] = sorted(d for d in dirs if d != ".git")
        for n in dirs + sorted(files):
            if n == MANIFEST:
                continue
            f = Path(folder) / n
            try:
                is_dir = f.is_dir()
                out.append({"path": f.relative_to(root).as_posix(), "dir": is_dir, "size": 0 if is_dir else f.lstat().st_size})
            except OSError:
                continue
            if len(out) >= MAX_LIST:
                return {"files": out, "truncated": True}
        if not a.recursive:
            break
    return {"files": out, "truncated": False}


def read_file(db, a: ReadArgs) -> Any:
    target, name = _path(_find(db, a.project), a.path)
    lines = _text(target).splitlines(keepends=True)
    part = lines[a.offset - 1:a.offset - 1 + a.limit]
    return {"path": name, "total_lines": len(lines), "content": "".join(part)}


def write_file(db, a: WriteArgs) -> Any:
    p = _unlocked(_find(db, a.project))
    target, name = _path(p, a.path, write=True)
    if target.is_dir():
        raise ToolError("That is a folder")
    if target.exists() and not a.overwrite:
        raise ToolError("File exists; pass overwrite=true to replace it")
    _save(db, p, target, name, a.content.encode("utf-8"))
    return {"path": name, "bytes": target.stat().st_size}


def edit_file(db, a: EditArgs) -> Any:
    p = _unlocked(_find(db, a.project))
    target, name = _path(p, a.path, write=True)
    text, old, new = _text(target), a.old_text, a.new_text
    if old not in text and "\r\n" in text:
        old, new = (s.replace("\r\n", "\n").replace("\n", "\r\n") for s in (old, new))
    count = text.count(old)
    if not count:
        raise ToolError("old_text was not found")
    if count > 1 and not a.replace_all:
        raise ToolError(f"old_text occurs {count} times; add context or pass replace_all=true")
    _save(db, p, target, name, text.replace(old, new).encode("utf-8"))
    return {"path": name, "replaced": count}


def delete_file(db, a: DeleteArgs) -> Any:
    p = _unlocked(_find(db, a.project))
    target, name = _path(p, a.path, write=True)
    if target.is_dir():
        if any(target.iterdir()) and not a.recursive:
            raise ToolError("Folder is not empty; pass recursive=true to delete everything in it")
        copy = _keep(p, target, "delete")
        shutil.rmtree(target)
    elif target.exists():
        copy = _keep(p, target, "delete")
        target.unlink()
        field = _mirror_field(p, name)
        if field:
            setattr(p, field, "")
            db.commit()
    else:
        raise ToolError("File not found")
    return {"deleted": name, "copy_id": copy, "undo": "restore_file with this copy_id"}


def file_history(db, a: HistoryArgs) -> Any:
    return backups.file_history(_find(db, a.project).id, a.path)


def restore_file(db, a: RestoreFileArgs) -> Any:
    p = _unlocked(_find(db, a.project))
    _root(p)
    try:
        return {"restored": backups.restore_file(db, p, a.copy_id)}
    except (backups.BackupError, OSError) as e:
        raise ToolError(str(e))


def move_file(db, a: MoveArgs) -> Any:
    p = _unlocked(_find(db, a.project))
    src, sname = _path(p, a.source, write=True)
    dst, dname = _path(p, a.destination, write=True)
    if _mirror_field(p, sname) or _mirror_field(p, dname):
        raise ToolError("Use write_file and delete_file for .env, Dockerfile and the compose file")
    if not src.exists():
        raise ToolError("Source not found")
    if dst.exists():
        raise ToolError("Destination already exists")
    if src in dst.parents:
        raise ToolError("Can't move a folder into itself")
    dst.parent.mkdir(parents=True, exist_ok=True)
    src.replace(dst)
    return {"from": sname, "to": dname}


# ---------- deploy ----------

def deploy(db, a: DeployArgs) -> Any:
    p = _unlocked(_find(db, a.project))
    previous = p.branch or p.release_tag
    if a.ref and a.ref != previous:
        if p.source_type != "github" or not p.github_repo_url:
            raise ToolError("Only GitHub projects can switch version")
        ref = _check_ref(a.ref)
    else:
        ref = None
    out = _start(p, "An update", DeployService.update_stream, _token(db, p)[1], a.force, ref=ref, backup=a.backup)
    out.update(ref=a.ref or previous, previous_ref=previous)
    return out


def list_backups(db, a: ProjectArg) -> Any:
    p = _find(db, a.project)
    return {"automatic": backups.auto_enabled(p.id), "backups": backups.list_backups(p.id)}


def create_backup(db, a: BackupArgs) -> Any:
    return _start(_unlocked(_find(db, a.project)), "A backup", backups.operation, "backup", a.note or "over MCP")


def restore_backup(db, a: RestoreArgs) -> Any:
    p = _unlocked(_find(db, a.project))
    try:
        backups.get_meta(backups.home(p.id), a.backup_id)
    except backups.BackupError as e:
        raise ToolError(str(e))
    return _start(p, "A restore", backups.operation, "restore", a.backup_id)


def _lifecycle(what: str, fn_name: str, **kwargs) -> Callable:
    def tool(db, a: ProjectArg) -> Any:
        p = _unlocked(_find(db, a.project))
        if (p.command_mode or p.deploy_method or "compose") != "compose":
            raise ToolError("Only Docker Compose projects support this; use deploy instead")
        return _start(p, what, getattr(DockLinerService, fn_name), p.compose_file, **kwargs)
    return tool


def _dockerfile_compose(folder: Path, host_port: Optional[int], container_port: Optional[int]) -> Tuple[str, str]:
    """Compose text for a repository that only has a Dockerfile, so its port is published."""
    if not container_port:
        exposed = re.findall(r"^\s*EXPOSE\s+(\d+)(?!\S*/udp)", (folder / "Dockerfile").read_text(encoding="utf-8", errors="replace"), re.M | re.I)
        container_port = int(exposed[-1]) if exposed else None
    service: Dict[str, Any] = {"build": ".", "restart": "unless-stopped", "env_file": [".env"]}
    note = "no EXPOSE in the Dockerfile and no container_port given, so no port is published"
    if container_port:
        if host_port and not is_port_free("0.0.0.0", host_port):
            raise ToolError(f"Port {host_port} is already in use")
        choices = [host_port] if host_port else [c for c in (container_port, *range(8100, 9000)) if c >= 1024]
        host_port = next((c for c in choices if is_port_free("0.0.0.0", c)), None)
        if not host_port:
            raise ToolError("No free port found; pass host_port")
        service["ports"] = [f"{host_port}:{container_port}"]
        note = f"publishing port {host_port} -> {container_port}"
    return yaml.safe_dump({"services": {"app": service}}, sort_keys=False), note


def _first_deploy(p: Project, op_key: str, token: Optional[str], compose_file: Optional[str], start: bool,
                  host_port: Optional[int] = None, container_port: Optional[int] = None) -> None:
    log_line, log_status = DeployService._make_logger(p.id, "deploy" if start else "create", op_key)  # "deploy" counts as a build
    try:
        log_status("running", "[CREATE] fetching source...")
        DeployService.pull_latest(p, token, log_line)
        scan = scan_local_dir(str(p.deploy_path))
        generated = ""
        found = compose_file or (scan.get("compose_file") if scan.get("compose_exists") else None)
        if found:
            if not (Path(str(p.deploy_path)) / found).is_file():
                log_status("error", f"[CREATE] {found} is not in the repository")
                return
            mode, method = "compose", "compose"
        elif scan.get("dockerfile_exists"):
            mode, method, found = "compose", "compose", "docker-compose.yml"
            folder = Path(str(p.deploy_path))
            generated, note = _dockerfile_compose(folder, host_port, container_port)
            (folder / found).write_text(generated, encoding="utf-8")
            (folder / ".env").touch()  # env_file must exist; write_file can fill it later
            log_line(f"[CREATE] no compose file; wrote one: {note}")
        else:
            log_status("error", "[CREATE] no compose file or Dockerfile found in the repository")
            return
        s = SessionLocal()
        try:
            s.query(Project).filter(Project.id == p.id).update(
                {"command_mode": mode, "deploy_method": method, "compose_file": found,
                 **({"compose_content": generated} if generated else {})})
            s.commit()
        finally:
            s.close()
        log_line(f"[CREATE] mode: {mode} {found}")
        if start:
            DeployService.update_stream(p, op_key, token, True)
        else:
            log_status("success", "[CREATE] ready; not deployed")
    except ToolError as e:
        log_status("error", f"[CREATE] {e}")
    except Exception as e:
        log_status("error", f"[CREATE] failed: {type(e).__name__}: {e}")


def list_github_repos(db, a: ReposArgs) -> Any:
    tokens = db.query(AccessToken).order_by(AccessToken.id).all()
    if not tokens:
        raise ToolError("No GitHub token is saved in DockLiner (Settings, Access Tokens)")
    repos: Dict[str, Any] = {}
    failed, truncated = [], False
    for tok in tokens:
        try:
            for page in range(1, 6):
                batch = _github(f"/user/repos?per_page=100&sort=pushed&page={page}", str(tok.token))
                for r in batch:
                    repos.setdefault(r["full_name"], {
                        "repo": r["full_name"], "url": r["html_url"], "private": r["private"], "default_branch": r["default_branch"],
                        "language": r.get("language"), "pushed_at": r.get("pushed_at"), "description": (r.get("description") or "")[:200]})
                if len(batch) < 100:
                    break
            else:
                truncated = True
        except urllib.error.HTTPError as e:
            failed.append(f"{tok.name}: {'rejected by GitHub' if e.code == 401 else f'HTTP {e.code}'}")
        except (OSError, ValueError):
            raise ToolError("GitHub can't be reached from the server")
    if failed and len(failed) == len(tokens):
        raise ToolError("Saved GitHub token failed: " + "; ".join(failed))
    found = [r for r in repos.values() if a.search.lower() in r["repo"].lower()]
    return {"repos": found, "truncated": truncated, "failed_tokens": failed}


def create_project(db, a: CreateArgs) -> Any:
    owner, repo = DeployService._parse_github_url(a.repo_url)
    if not owner or not _REPO_PART.match(owner) or not _REPO_PART.match(repo or ""):
        raise ToolError("repo_url must look like https://github.com/owner/repo")
    ref = _check_ref(a.ref) if a.ref else None
    name = re.sub(r"[^A-Za-z0-9_-]+", "_", a.name or repo).strip("_-")[:100]
    if not name:
        raise ToolError("Invalid name")
    folder = Path(settings.PROJECTS_DIR) / name
    if db.query(Project).filter(Project.name == name).first() or folder.exists():
        raise ToolError(f"A project or folder named {name} already exists")
    if a.compose_file and (Path(a.compose_file).is_absolute() or ".." in Path(a.compose_file).parts or a.compose_file.startswith("-")):
        raise ToolError("Invalid compose_file")
    token_id, token, default = _repo_access(db, owner, repo)
    ref = ref or _check_ref(default or "main")
    p = Project(name=name, env_content=a.env, github_repo_url=f"https://github.com/{owner}/{repo}.git", branch=ref, deploy_path=str(folder),
                compose_file=a.compose_file or "docker-compose.yml", source_type="github", token_id=token_id)
    db.add(p)
    db.commit()
    db.refresh(p)
    return {"name": name, "ref": ref, **_start(p, "A deploy", _first_deploy, token, a.compose_file, a.deploy, a.host_port, a.container_port)}


def create_compose_project(db, a: ComposeArgs) -> Any:
    name = re.sub(r"[^A-Za-z0-9_-]+", "_", a.name).strip("_-")
    folder = Path(settings.PROJECTS_DIR) / name
    if not name:
        raise ToolError("Invalid name")
    if db.query(Project).filter(Project.name == name).first() or folder.exists():
        raise ToolError(f"A project or folder named {name} already exists")
    p = Project(name=name, github_repo_url="", deploy_path=str(folder), compose_file="docker-compose.yml", source_type="local",
                command_mode="compose", deploy_method="compose", compose_content=a.compose, env_content=a.env)
    db.add(p)
    db.commit()
    db.refresh(p)
    return {"name": name, **_start(p, "A deploy", DeployService.update_stream, None, True)}


# ---------- docker ----------

_CONTAINER_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$")
_IMAGE_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.:/@-]*$")  # neither can start with "-", so never an option


def _docker(*args: str, timeout: int = 60, check: bool = True) -> subprocess.CompletedProcess:
    exe = DockLinerService._find_docker()
    if not exe:
        raise ToolError("Docker is not installed on the server")
    try:
        r = subprocess.run([exe, *args], stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout)
    except subprocess.TimeoutExpired:
        raise ToolError(f"Docker did not finish within {timeout}s")
    if check and r.returncode != 0:
        raise ToolError((r.stderr or r.stdout).strip()[-2000:] or "Docker command failed")
    return r


def _container(name: str) -> str:
    if not _CONTAINER_RE.match(name):
        raise ToolError("Invalid container name")
    return name


def _rows(out: str, keys: Tuple[str, ...]) -> List[Dict[str, Any]]:
    return [{k.lower(): row.get(k) for k in keys} for row in (json.loads(x) for x in out.splitlines() if x.strip())]


def list_containers(db, a: Args) -> Any:
    return _rows(_docker("ps", "-a", "--format", "{{json .}}").stdout, ("ID", "Names", "Image", "State", "Status", "Ports"))


def list_images(db, a: Args) -> Any:
    return _rows(_docker("images", "--format", "{{json .}}").stdout, ("ID", "Repository", "Tag", "Size", "CreatedSince"))


def container_logs(db, a: ContainerLogsArgs) -> Any:
    r = _docker("logs", "--tail", str(a.tail), _container(a.container))
    return {"logs": (r.stdout + r.stderr)[-200_000:]}


def container_action(db, a: ContainerActionArgs) -> Any:
    verb = {"remove": "rm"}.get(a.action, a.action)
    _docker(verb, *(["-f"] if a.action == "remove" and a.force else []), _container(a.container), timeout=120)
    return {"container": a.container, "done": a.action}


def container_inspect(db, a: ContainerArgs) -> Any:
    return json.loads(_docker("container", "inspect", _container(a.container)).stdout)[0]


def container_exec(db, a: ExecArgs) -> Any:
    r = _docker("exec", _container(a.container), *a.command, timeout=a.timeout, check=False)
    return {"exit_code": r.returncode, "stdout": r.stdout[-100_000:], "stderr": r.stderr[-100_000:]}


def remove_image(db, a: ImageArgs) -> Any:
    if not _IMAGE_RE.match(a.image):
        raise ToolError("Invalid image name")
    return {"output": _docker("rmi", a.image, timeout=120).stdout[-5000:]}


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None  # report the redirect: following it could reach other hosts


def check_app(db, a: CheckArgs) -> Any:
    p = _find(db, a.project)
    folder = str(Path(str(p.deploy_path)).resolve())
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect)
    deadline = time.monotonic() + a.wait_seconds
    while True:
        rows = _rows(_docker("ps", "-a", "--filter", f"label=com.docker.compose.project.working_dir={folder}", "--format", "{{json .}}").stdout,
                     ("Names", "State", "Status", "Ports"))
        targets = sorted({(int(m[1]), "127.0.0.1" if m[0] in ("0.0.0.0", "[::]", "::", "") else m[0])
                          for r in rows for m in re.findall(r"([\d.]+|\[?::\]?|):(\d+)->\d+/tcp", r["ports"] or "")})
        if a.port:
            targets = [t for t in targets if t[0] == a.port]
        results = []
        for port, host in targets[:5]:
            out: Dict[str, Any] = {"port": port}
            try:
                try:
                    r = opener.open(f"http://{host}:{port}{a.path}", timeout=5)
                except urllib.error.HTTPError as e:
                    r = e
                with r:
                    out.update(http_status=r.status, content_type=r.headers.get("Content-Type"), location=r.headers.get("Location"),
                               body=r.read(3000).decode("utf-8", "replace"))
            except Exception as e:  # refused, reset, timeout, or not HTTP
                out["error"] = f"{type(e).__name__}: {e}"[:300]
            results.append(out)
        running = bool(rows) and all(r["state"] == "running" for r in rows)
        ok = running and any((r.get("http_status") or 599) < 400 for r in results)
        if ok or time.monotonic() >= deadline:
            break
        time.sleep(2)
    note = None
    if not rows:
        note = "No containers found for this project"
    elif not targets:
        note = "No matching published port, so the app can't be reached over HTTP"
    return {"ok": ok, "containers": rows, "checks": results, "note": note}


# ---------- system ----------

def check_update(db, a: Args) -> Any:
    keep = ("git", "branch", "commit", "remote_commit", "behind", "ahead", "update_available", "commits", "requirements_changed", "fetch_error", "message")
    return {k: v for k, v in SelfUpdateService.check(max_age=0).items() if k in keep}


def upgrade_dockliner(db, a: Args) -> Any:
    res = SelfUpdateService.start()
    if not res.get("ok"):
        raise ToolError(res.get("detail") or "Update could not start")
    return {"started": True, "next": "DockLiner restarts during the upgrade. Call upgrade_status until state is done or error"}


def upgrade_status(db, a: Args) -> Any:
    st = SelfUpdateService.status()
    return {k: st.get(k) for k in ("state", "result", "error", "current_commit", "log")}


# name: (scope, arguments, function, description, read-only, destructive)
TOOLS: Dict[str, Tuple[str, Any, Callable, str, bool, bool]] = {
    "server_status": ("read", Args, server_status, "DockLiner version, Docker state and free disk space.", True, False),
    "list_projects": ("read", Args, list_projects, "All projects with their status and deployed version.", True, False),
    "get_project": ("read", ProjectArg, get_project, "One project's current status and recent operations.", True, False),
    "project_logs": ("read", LogsArgs, project_logs, "Recent container logs of a compose project.", True, False),
    "get_operation": ("read", OperationArgs, get_operation, "Progress and output of a deploy, start, stop or restart.", True, False),
    "list_versions": ("read", ProjectArg, list_versions, "Tags and branches that can be deployed.", True, False),
    "list_files": ("files", ListArgs, list_files, "List a project folder.", True, False),
    "read_file": ("files", ReadArgs, read_file, "Read a text file in a project. .env files contain secrets.", True, False),
    "write_file": ("files", WriteArgs, write_file, "Create or replace a text file. Takes effect on the next deploy. .env, Dockerfile and the compose file keep the edit across deploys; other files are replaced when the repository changes them.", False, True),
    "edit_file": ("files", EditArgs, edit_file, "Replace exact text in a file. Same rules as write_file.", False, True),
    "delete_file": ("files", DeleteArgs, delete_file, "Delete a file or folder in a project. A copy is kept; undo with restore_file.", False, True),
    "move_file": ("files", MoveArgs, move_file, "Move or rename a file or folder in a project.", False, False),
    "file_history": ("files", HistoryArgs, file_history, "Copies kept of project files before they were edited, deleted or rolled back.", True, False),
    "restore_file": ("files", RestoreFileArgs, restore_file, "Put a kept copy of a file or folder back. The current one is kept too.", False, True),
    "list_backups": ("deploy", ProjectArg, list_backups, "Backups of a project's folder and volumes.", True, False),
    "create_backup": ("deploy", BackupArgs, create_backup, "Back up a project's folder and volumes. The app is paused while copying.", False, False),
    "restore_backup": ("deploy", RestoreArgs, restore_backup, "Put a project's files, volumes and version back as in a backup. Data written since then is replaced; it is saved as a new backup first. Confirm with the user.", False, True),
    "deploy": ("deploy", DeployArgs, deploy, "Pull, build and start a project, optionally at another version. Data is backed up first, and a new version that does not stay up is rolled back by itself. To go back later, deploy previous_ref (keeps current data) or use restore_backup.", False, True),
    "start": ("deploy", ProjectArg, _lifecycle("A start", "compose_up_stream"), "Start a compose project.", False, False),
    "stop": ("deploy", ProjectArg, _lifecycle("A stop", "compose_down_stream"), "Stop a compose project (volumes are kept).", False, True),
    "restart": ("deploy", ProjectArg, _lifecycle("A restart", "compose_up_stream", down_first=True), "Stop and start a compose project.", False, True),
    "stop_operation": ("deploy", StopArgs, stop_operation, "Stop a running build, deploy, start, restart, backup or restore. A deploy that was already replacing the app puts the previous version back. Ask the user first.", False, True),
    "list_github_repos": ("deploy", ReposArgs, list_github_repos, "Repositories, private ones included, that the GitHub tokens saved in DockLiner can read.", True, False),
    "create_project": ("deploy", CreateArgs, create_project, "Add a GitHub repository as a project and deploy it. DockLiner uses its own saved GitHub token. A repository with only a Dockerfile gets a compose file that publishes its port. Afterwards call get_operation, then check_app.", False, False),
    "check_app": ("deploy", CheckArgs, check_app, "Test a deployed project: container state and a real HTTP request to its published ports. If not ok, read project_logs.", True, False),
    "create_compose_project": ("deploy", ComposeArgs, create_compose_project, "Add a project from compose file text (no repository) and deploy it.", False, False),
    "list_containers": ("read", Args, list_containers, "Every container on the server, not only DockLiner projects.", True, False),
    "list_images": ("read", Args, list_images, "Docker images on the server.", True, False),
    "container_logs": ("read", ContainerLogsArgs, container_logs, "Logs of any container.", True, False),
    "container_action": ("docker", ContainerActionArgs, container_action, "Start, stop, restart or remove any container.", False, True),
    "container_inspect": ("docker", ContainerArgs, container_inspect, "Full configuration of any container. Includes its environment, which may hold secrets.", True, False),
    "container_exec": ("docker", ExecArgs, container_exec, "Run a command inside a running container.", False, True),
    "remove_image": ("docker", ImageArgs, remove_image, "Delete an image that no container uses.", False, True),
    "check_update": ("system", Args, check_update, "Check whether a newer DockLiner is available.", True, False),
    "upgrade_dockliner": ("system", Args, upgrade_dockliner, "Upgrade DockLiner itself to the latest version and restart it.", False, True),
    "upgrade_status": ("system", Args, upgrade_status, "Progress of a DockLiner upgrade.", True, False),
}


def describe(scopes: List[str]) -> List[Dict[str, Any]]:
    return [{
        "name": n, "description": desc, "inputSchema": args.model_json_schema(),
        "annotations": {"readOnlyHint": ro, "destructiveHint": destructive},
    } for n, (scope, args, _fn, desc, ro, destructive) in TOOLS.items() if scope in scopes]
