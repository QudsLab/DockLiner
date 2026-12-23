"""Backups and rollback for deployed projects.

What is stored, per project, in <backups>/projects/<project id>/:

  release/     config, settings and image ids of the last version that ran well
  pending/     the source files as they were before the current deploy changed them
  <backup id>/ code.tar.gz, data.tar.gz (the project folder), volumes/*.tar.gz, meta.json
  files/       copies of files that were edited, replaced or deleted
  off          present when automatic backups are switched off for the project

A backup folder is named <id>.part until its meta.json is complete, so a half-written
one is never offered for a restore. Backups hold .env files: the folder is private.

Volumes are copied with `docker cp` through a container that is created but never
started, so no extra image is needed and nothing of the app is run.
"""
from __future__ import annotations

import base64
import gzip
import hashlib
import json
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import threading
import time
import uuid
from datetime import datetime
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Set

from app.services import jobs
from app.core.config import settings
from app.core.db import SessionLocal
from app.models.project import AccessToken, Project

ROOT = Path(__file__).resolve().parent.parent.parent
BASE = Path(os.environ.get("DOCKLINER_BACKUP_DIR") or ROOT / "backups").resolve() / "projects"
MANIFEST = ".dockliner-manifest.json"
KEEP_TAG = "dockliner-keep"
HELPER_LABEL = "dockliner.helper=1"
MIN_FREE = 512 * 1024 * 1024
FILE_HISTORY = 100
MAX_KEPT_FILE = 500 * 1024 * 1024
FIELDS = ("branch", "release_tag", "env_content", "dockerfile_content", "compose_content", "compose_file",
          "command_mode", "deploy_method", "direct_command")
_ID_RE = re.compile(r"\d{8}-\d{6}-[0-9a-f]{8}\Z")

# How long a new version is watched before it counts as working (seconds).
STABLE_FOR = 10
WATCH_LIMIT = 60
HEALTH_LIMIT = 180
POLL = 2

Log = Callable[[str], None]


class BackupError(RuntimeError):
    """A problem to show as it is."""


# ---------- docker ----------

def _docker(*args: str, cwd: Optional[str] = None, timeout: int = 180, check: bool = True) -> str:
    try:
        r = jobs.run(["docker", *args], cwd=cwd, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout)
    except subprocess.TimeoutExpired:
        raise BackupError(f"docker {args[0]} did not answer in {timeout}s")
    except OSError as e:
        raise BackupError(f"docker can't be run: {e}")
    if check and r.returncode != 0:
        raise BackupError(f"docker {args[0]} failed: {(r.stderr or r.stdout).strip()[-600:]}")
    return r.stdout if r.returncode == 0 else ""


def _mode(project) -> str:
    return str(project.command_mode or project.deploy_method or "compose")


def _compose_file(project) -> str:
    return str(project.compose_file or "compose.yml")


def _has_compose(project) -> bool:
    return _mode(project) == "compose" and (Path(project.deploy_path) / _compose_file(project)).is_file()


def _compose(project, *args: str, **kw) -> str:
    return _docker("compose", "-f", _compose_file(project), *args, cwd=str(project.deploy_path), **kw)


def containers(project) -> List[Dict[str, Any]]:
    """The project's containers, stopped ones included."""
    ids: Set[str] = set()
    folder = str(Path(str(project.deploy_path)).resolve())
    ids |= set(_docker("ps", "-a", "-q", "--no-trunc", "--filter", f"label=com.docker.compose.project.working_dir={folder}").split())
    if _has_compose(project):
        ids |= set(_compose(project, "ps", "-a", "-q", "--no-trunc", check=False).split())
    if _mode(project) != "compose":
        ids |= set(_docker("ps", "-a", "-q", "--no-trunc", "--filter", f"name=^/?{re.escape(str(project.name))}$").split())
    if not ids:
        return []
    for attempt in range(3):  # one may be removed between the two commands
        raw = _docker("inspect", "--type", "container", *sorted(ids), check=attempt == 2)
        if raw:
            break
        time.sleep(0.5)
    out = []
    for c in json.loads(raw or "[]"):
        labels = (c.get("Config") or {}).get("Labels") or {}
        if str(labels.get("com.docker.compose.oneoff")).lower() == "true":
            continue
        state = c.get("State") or {}
        out.append({
            "id": c["Id"], "name": str(c.get("Name") or "").lstrip("/"),
            "service": labels.get("com.docker.compose.service") or str(c.get("Name") or "").lstrip("/"),
            "compose_project": labels.get("com.docker.compose.project"),
            "image_name": (c.get("Config") or {}).get("Image") or "", "image_id": c.get("Image") or "",
            "status": state.get("Status"), "exit_code": state.get("ExitCode"), "started_at": state.get("StartedAt"),
            "health": (state.get("Health") or {}).get("Status"),
            "restart": ((c.get("HostConfig") or {}).get("RestartPolicy") or {}).get("Name") or "no",
            "mounts": [{"type": m.get("Type"), "name": m.get("Name"), "source": m.get("Source"), "dest": m.get("Destination"),
                        "rw": m.get("RW", True)} for m in c.get("Mounts") or []],
        })
    return out


def _fine(c: Dict[str, Any]) -> bool:
    return (c["status"] == "running" and c["health"] != "unhealthy") or (c["status"] == "exited" and c["exit_code"] == 0)


def _volumes(project, found: List[Dict[str, Any]]) -> Dict[str, Dict[str, Any]]:
    """Every volume the project uses, also when its containers were removed by Stop."""
    vols: Dict[str, Dict[str, Any]] = {}
    for c in found:
        for m in c["mounts"]:
            if m["type"] == "volume" and m["name"]:
                vols.setdefault(m["name"], {"service": c["service"], "dest": m["dest"]})
    names = {c["compose_project"] for c in found if c["compose_project"]}
    if _has_compose(project):
        try:
            cfg = json.loads(_compose(project, "config", "--format", "json", check=False) or "{}")
        except ValueError:
            cfg = {}
        if cfg.get("name"):
            names.add(cfg["name"])
        for v in (cfg.get("volumes") or {}).values():
            if v and v.get("name"):
                vols.setdefault(v["name"], {"service": None, "dest": None})
    for name in names:
        for v in _docker("volume", "ls", "-q", "--filter", f"label=com.docker.compose.project={name}").split():
            vols.setdefault(v, {"service": None, "dest": None})
    out = {}
    for name, where in vols.items():
        try:
            info = json.loads(_docker("volume", "inspect", name, check=False) or "[]")
        except ValueError:
            info = []
        if info:
            labels = info[0].get("Labels") or {}
            out[name] = {**where, "labels": labels, "driver": info[0].get("Driver") or "local", "options": info[0].get("Options") or {},
                         "anonymous": "com.docker.volume.anonymous" in labels or bool(re.fullmatch(r"[0-9a-f]{64}", name))}
    return out


def _any_image(preferred: Iterable[str] = ()) -> str:
    """An image that exists here, for a helper container that is never started."""
    for ref in [*preferred, *_docker("image", "ls", "-q", "--no-trunc").split()]:
        if ref and _docker("image", "inspect", "--format", "{{.Id}}", ref, check=False).strip():
            return ref
    raise BackupError("There is no Docker image on this server to copy the volumes with")


class _Helper:
    """A created, never started container with one volume mounted at /dockliner/v."""

    def __init__(self, image: str, volume: str, read_only: bool):
        self.args = ("create", "--pull", "never", "--network", "none", "--label", HELPER_LABEL,
                     "-v", f"{volume}:/dockliner/v" + (":ro" if read_only else ""), image, "x")

    def __enter__(self) -> str:
        jobs.check()
        with jobs.shield("preparing the copy"):
            self.cid = _docker(*self.args).strip().splitlines()[-1]
        return self.cid

    def __exit__(self, *exc) -> None:
        # -v removes only the unnamed volumes the image itself declares, never the one we mounted.
        with jobs.shield("tidying up"):
            _docker("rm", "-f", "-v", self.cid, check=False)


# ---------- files ----------

def _free(path: Path) -> int:
    while not path.exists():
        path = path.parent
    return shutil.disk_usage(str(path)).free


class _Guarded:
    """File for writing that stops before the disk is full."""

    def __init__(self, path: Path):
        self.path, self.f, self.since = path, open(path, "wb"), 0

    def write(self, data: bytes) -> int:
        jobs.check()
        self.since += len(data)
        if self.since > 32 * 1024 * 1024:
            self.since = 0
            if _free(self.path.parent) < MIN_FREE:
                raise BackupError("Not enough free disk space for the backup")
        return self.f.write(data)

    def flush(self) -> None:
        self.f.flush()

    def close(self) -> None:
        self.f.close()


def _private(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(path, 0o700)
    except OSError:
        pass
    return path


def _write_json(path: Path, data: Any) -> None:
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, default=str), encoding="utf-8")
    os.replace(tmp, path)


def _read_json(path: Path) -> Optional[Dict[str, Any]]:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def _rmtree(path: Path) -> None:
    if path.exists():
        from app.services.deploy_service import DeployService
        DeployService._remove_tree(path)


def _entries(folder: Path, skip_dirs: Set[str] = frozenset()) -> Iterable[str]:
    """Relative paths of everything in folder, without following links."""
    def fail(e: OSError) -> None:
        raise BackupError(f"Can't read {e.filename}: {e.strerror}")
    for root, dirs, files in os.walk(str(folder), onerror=fail):
        base = Path(root).relative_to(folder)
        dirs[:] = sorted(d for d in dirs if (base / d).as_posix() not in skip_dirs)
        for name in [*dirs, *sorted(files)]:
            yield (base / name).as_posix()


def _tar(folder: Path, names: Iterable[str], out: Path) -> None:
    raw = _Guarded(out)
    try:
        with gzip.GzipFile(fileobj=raw, mode="wb", compresslevel=1) as gz, tarfile.open(fileobj=gz, mode="w|", format=tarfile.PAX_FORMAT) as tar:
            for rel in names:
                try:
                    tar.add(str(folder / rel), arcname=rel, recursive=False)
                except FileNotFoundError:
                    continue  # removed meanwhile
                except OSError as e:
                    raise BackupError(f"Can't back up {rel}: {e.strerror or e}")
    finally:
        raw.close()


def _extract(archive: Path, folder: Path, only: Optional[Set[str]] = None) -> None:
    """Unpack our own archive. The "tar" filter refuses anything that would land outside folder,
    also through a link an app left there."""
    if not archive.exists():
        return
    options: Dict[str, Any] = {"numeric_owner": True}
    if hasattr(tarfile, "tar_filter"):
        # the filter's checks, but with the original permissions (it would clear group write)
        options["filter"] = lambda m, dest: tarfile.tar_filter(m, dest).replace(mode=m.mode, deep=False)
    with tarfile.open(str(archive), "r:gz") as tar:
        for m in tar:
            if only is None or m.name in only:
                target = folder / m.name
                if not m.isdir() and (target.is_symlink() or target.is_file()):
                    target.unlink()
                tar.extract(m, str(folder), **options)


def _check_archive(archive: Path) -> None:
    try:
        with gzip.open(archive, "rb") as gz:
            while gz.read(1024 * 1024):
                pass
    except (OSError, EOFError) as e:
        raise BackupError(f"This backup is damaged ({archive.name}: {e}); nothing was changed")


def _tree(folder: Path) -> Dict[str, Any]:
    return (_read_json(folder / MANIFEST) or {}).get("files") or {}


def _config_names(project) -> List[str]:
    return [".env", _compose_file(project), "Dockerfile", "run.sh", ".dockerignore"]


def _read_config(project) -> Dict[str, Optional[str]]:
    out: Dict[str, Optional[str]] = {}
    for name in _config_names(project):
        try:
            out[name] = base64.b64encode((Path(project.deploy_path) / name).read_bytes()).decode()
        except OSError:
            out[name] = None
    return out


# ---------- store ----------

def home(pid: int) -> Path:
    return BASE / str(int(pid))


def keep_count() -> int:
    try:
        return max(1, min(50, int(os.environ.get("DOCKLINER_BACKUP_KEEP", "1"))))
    except ValueError:
        return 1


def auto_enabled(pid: int) -> bool:
    return not (home(pid) / "off").exists()


def set_auto(pid: int, on: bool) -> None:
    marker = _private(home(pid)) / "off"
    marker.unlink(missing_ok=True) if on else marker.touch()


def _new_id() -> str:
    return datetime.now().strftime("%Y%m%d-%H%M%S-%f") + uuid.uuid4().hex[:2]  # sorts by time


def _metas(folder: Path) -> List[Dict[str, Any]]:
    if not folder.is_dir():
        return []
    found = (_read_json(d / "meta.json") for d in folder.iterdir() if _ID_RE.match(d.name))
    return sorted((m for m in found if m), key=lambda m: m["id"], reverse=True)


def _public(m: Dict[str, Any]) -> Dict[str, Any]:
    return {k: m.get(k) for k in ("id", "kind", "note", "created_at", "ref", "size", "was_running", "not_included")} | {
        "volumes": [v["name"] for v in m.get("volumes") or []]}


def list_backups(pid: int) -> List[Dict[str, Any]]:
    return [_public(m) for m in _metas(home(pid))]


def get_meta(folder: Path, backup_id: str) -> Dict[str, Any]:
    meta = _read_json(folder / backup_id / "meta.json") if _ID_RE.match(backup_id or "") else None
    if not meta:
        raise BackupError("Backup not found")
    return meta


def delete_backup(pid: int, backup_id: str) -> None:
    get_meta(home(pid), backup_id)
    _rmtree(home(pid) / backup_id)
    _prune_images()


def _prune(pid: int) -> None:
    """Keep the newest automatic backup (or as many as set); the ones made by hand stay until deleted."""
    automatic = [m for m in _metas(home(pid)) if m["kind"] in ("deploy", "before-restore")]
    for m in automatic[keep_count():]:
        _rmtree(home(pid) / m["id"])
    _prune_images()


def prune_all() -> None:
    """At startup: a lower limit counts for every project at once, not only after its next deploy."""
    for d in BASE.glob("*"):
        if d.name.isdigit() and d.is_dir():
            try:
                _prune(int(d.name))
            except (BackupError, OSError):
                pass  # its next deploy tries again


def _tag(image_id: str) -> str:
    return f"{KEEP_TAG}:{image_id.split(':')[-1][:16]}"


def _keep_images(images: List[Dict[str, str]]) -> None:
    for i in images:
        _docker("tag", i["id"], _tag(i["id"]), check=False)


def _prune_images() -> None:
    """Untag kept images that no release or backup needs any more."""
    needed = set()
    for path in [*BASE.glob("*/*/meta.json"), *BASE.glob("deleted/*/*/meta.json")]:
        m = _read_json(path) or {}
        for i in (m.get("release") or m).get("images") or []:
            needed.add(_tag(i["id"]))
    try:
        for tag in _docker("image", "ls", KEEP_TAG, "--format", "{{.Repository}}:{{.Tag}}", timeout=30, check=False).split():
            if tag not in needed:
                _docker("rmi", tag, check=False)
    except BackupError:
        pass  # Docker is down: next time


def _images(found: List[Dict[str, Any]]) -> List[Dict[str, str]]:
    seen, out = set(), []
    for c in found:
        name = c["image_name"]
        if c["image_id"] and name not in seen and "@" not in name and not re.fullmatch(r"(sha256:)?[0-9a-f]{12,64}", name):
            seen.add(name)
            out.append({"name": name, "id": c["image_id"]})
    return out


def _retag(images: List[Dict[str, str]]) -> bool:
    """Point the image names back at the old images. False when one is gone."""
    ok = True
    for i in images:
        if not _docker("image", "inspect", "--format", "{{.Id}}", i["id"], check=False).strip():
            ok = False
        else:
            _docker("tag", i["id"], i["name"])
    return ok


def _release_of(project, found: List[Dict[str, Any]]) -> Dict[str, Any]:
    return {"at": datetime.utcnow().isoformat() + "Z", "fields": {f: getattr(project, f, None) for f in FIELDS},
            "config": _read_config(project), "images": _images(found)}


# ---------- pausing ----------

_PAUSE_LOCK = threading.Lock()


class _Paused:
    """Freeze the containers while copying, so databases are copied at one single moment.
    The ids are written down first: if DockLiner is killed meanwhile, the next start resumes them."""

    def __init__(self, found: List[Dict[str, Any]], log: Log):
        self.ids = [c["id"] for c in found if c["status"] == "running"]
        self.log = log

    @staticmethod
    def _note(add: Iterable[str] = (), remove: Iterable[str] = ()) -> None:
        with _PAUSE_LOCK:
            path = _private(BASE) / "paused.json"
            ids = (set((_read_json(path) or {}).get("ids") or []) | set(add)) - set(remove)
            if ids:
                _write_json(path, {"ids": sorted(ids)})
            else:
                path.unlink(missing_ok=True)

    def __enter__(self):
        self.started = time.monotonic()
        self.done: List[str] = []
        self._note(add=self.ids)
        try:
            for cid in self.ids:
                self.done.append(cid)
                try:
                    _docker("pause", cid)
                except BackupError:
                    if _docker("inspect", "--format", "{{.State.Running}}", cid, check=False).strip() == "true":
                        raise
                    # it stopped by itself meanwhile: nothing to freeze
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *exc) -> None:
        with jobs.shield("resuming the app"):
            self._resume()

    def _resume(self) -> None:
        stuck = []
        for cid in self.done:
            for _ in range(3):
                try:
                    _docker("unpause", cid, check=False)
                    if _docker("inspect", "--format", "{{.State.Paused}}", cid, check=False).strip() != "true":
                        break
                except BackupError:
                    pass
                time.sleep(1)
            else:
                stuck.append(cid)
        self._note(remove=set(self.ids) - set(stuck))
        if stuck:
            self.log(f"[BACKUP] WARNING: could not resume {', '.join(s[:12] for s in stuck)}; run: docker unpause <id>")
        elif self.ids:
            self.log(f"[BACKUP] app was paused for {time.monotonic() - self.started:.1f}s")


def recover_interrupted() -> None:
    """On start: resume containers a killed backup left paused, drop half-written backups."""
    if not BASE.is_dir():
        return
    try:
        for cid in (_read_json(BASE / "paused.json") or {}).get("ids") or []:
            _docker("unpause", cid, check=False)
        (BASE / "paused.json").unlink(missing_ok=True)
        old = _docker("ps", "-a", "-q", "--filter", f"label={HELPER_LABEL}", check=False).split()
        if old:
            _docker("rm", "-f", "-v", *old, check=False)
    except BackupError:
        pass
    for part in BASE.glob("*/*.part"):
        _rmtree(part)


# ---------- volumes ----------

def _save_volume(image: str, name: str, out: Path) -> None:
    raw = _Guarded(out)
    try:
        with _Helper(image, name, True) as cid, tempfile.TemporaryFile() as err, gzip.GzipFile(fileobj=raw, mode="wb", compresslevel=1) as gz:
            p = subprocess.Popen(["docker", "cp", f"{cid}:/dockliner/v", "-"], stdout=subprocess.PIPE, stderr=err)
            try:
                with jobs.stoppable(p):
                    shutil.copyfileobj(p.stdout, gz, 1024 * 1024)
                jobs.check()
            except BaseException:
                p.kill()
                raise
            finally:
                p.stdout.close()
                rc = p.wait()
            if rc != 0:
                err.seek(0)
                raise BackupError(f"Volume {name} could not be copied: {err.read().decode('utf-8', 'replace').strip()[-300:]}")
    finally:
        raw.close()


def _fill_volume(image: str, name: str, archive: Path) -> None:
    with _Helper(image, name, False) as cid, tempfile.TemporaryFile() as err, gzip.open(archive, "rb") as gz:
        p = subprocess.Popen(["docker", "cp", "-", f"{cid}:/dockliner"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=err)
        try:
            shutil.copyfileobj(gz, p.stdin, 1024 * 1024)
            p.stdin.close()
        except BrokenPipeError:
            pass
        except BaseException:
            p.kill()
            raise
        if p.wait() != 0:
            err.seek(0)
            raise BackupError(f"Volume {name} could not be restored: {err.read().decode('utf-8', 'replace').strip()[-300:]}")


# ---------- watching a new version ----------

def watch(project, log: Log, ignore: Set[str] = frozenset()) -> Optional[str]:
    """None when the containers stay up, else what is wrong. ignore: services that were
    already failing before the deploy."""
    log(f"[CHECK] watching the containers for at least {STABLE_FOR}s...")
    begun, since, failed_since = time.monotonic(), {}, {}
    while True:
        now, waiting, only_health = time.monotonic(), [], True
        found = [c for c in containers(project) if c["service"] not in ignore]
        if not found:
            if ignore:
                return None
            waiting, only_health = ["no container was started"], False
        for c in found:
            seen = since.setdefault((c["id"], c["started_at"]), now)
            if c["status"] == "exited" and c["exit_code"] == 0 and c["restart"] in ("no", "on-failure"):
                continue  # a one-time job that finished
            if c["status"] == "running":
                if c["health"] == "starting":
                    waiting.append(f"{c['service']} is still starting (health check)")
                elif c["health"] == "unhealthy":
                    waiting.append(f"{c['service']} is unhealthy")
                    only_health = False
                elif now - seen < STABLE_FOR:
                    waiting.append(f"{c['service']} keeps restarting")
                    only_health = False
                continue
            waiting.append(f"{c['service']} stopped with exit code {c['exit_code']}" if c["status"] in ("exited", "dead", "restarting")
                           else f"{c['service']} is {c['status']}")
            only_health = False
            if c["status"] in ("exited", "dead") and c["restart"] == "no":
                if now - failed_since.setdefault(c["id"], now) >= 3 * POLL:
                    return waiting[-1]
        if not waiting:
            log("[CHECK] the containers are up and stable")
            return None
        if now - begun >= (HEALTH_LIMIT if only_health else WATCH_LIMIT):
            if only_health:
                log(f"[CHECK] {waiting[0]}; not waiting any longer")
                return None
            return waiting[0]
        jobs.sleep(POLL)


# ---------- one deploy ----------

class Guard:
    """Protects one deploy: begin() before the files change, save_data() right before the
    containers are replaced, then done(), cancel() or roll_back()."""

    def __init__(self, project, log: Log, data: bool = True):
        self.p, self.log = project, log
        self.data = data and auto_enabled(project.id)
        self.home = home(project.id)
        self.folder = Path(str(project.deploy_path))
        self.backup_id: Optional[str] = None
        self.before: List[Dict[str, Any]] = []
        self.previous_ref = project.branch

    # -- phases --

    def begin(self) -> None:
        self.before = containers(self.p)
        self.tolerate = {c["service"] for c in self.before if not _fine(c)}
        self.was_running = any(c["status"] == "running" for c in self.before)
        _private(self.home)
        self.release = _read_json(self.home / "release" / "meta.json")
        started = _read_json(self.home / "started.json")
        if started and self.was_running and not self.tolerate:  # restarted with edited settings, and that works
            self.release = {**started, "images": _images(self.before) or started["images"]}
            self._save_release(self.release)
        (self.home / "started.json").unlink(missing_ok=True)
        if not self.release:
            self.release = _release_of(self.p, self.before)
            self._save_release(self.release)
        pending = self.home / "pending"
        if not (pending / "meta.json").exists():
            _rmtree(pending)
            _private(pending)
            files = _tree(self.folder)
            if files:
                names = [r for r in files if (self.folder / r).is_file()] + [MANIFEST]
            elif self.folder.is_dir():  # never synced yet: everything but the app's data folders
                mounted = set()
                for c in self.before:
                    for m in c["mounts"]:
                        try:
                            mounted.add(Path(m["source"]).resolve().relative_to(self.folder.resolve()).as_posix())
                        except (ValueError, TypeError, OSError):
                            pass
                names = [r for r in _entries(self.folder, mounted | {".git"}) if (self.folder / r).is_file() and r not in mounted]
                files = {r: {"sha1": self._sha1(self.folder / r)} for r in names}
            else:
                names = []
            _tar(self.folder, dict.fromkeys(names), pending / "code.tar.gz")
            _write_json(pending / "meta.json", {"files": {r: {"sha1": f.get("sha1")} for r, f in files.items()}})

    def save_data(self, kind: str = "deploy", note: str = "") -> Optional[str]:
        """Copy the folder and the volumes while the app is paused. None when there is nothing yet."""
        if kind == "deploy" and not self.data:
            self.log("[BACKUP] skipped: backups are switched off for this deploy")
            return None
        vols = _volumes(self.p, self.before)
        if not self.before and not vols and kind == "deploy" and not self._was_deployed():
            return None  # first deploy
        self._check_space()
        bid = _new_id()
        part = _private(self.home / f"{bid}.part")
        try:
            self.log("[BACKUP] saving the project folder and volumes...")
            usable = {n: v for n, v in vols.items() if v["driver"] == "local" and not v["options"]}
            skipped = [f"volume {n} (driver {v['driver']} with its own storage)" for n, v in vols.items() if n not in usable]
            inside = self.folder.resolve()
            for c in self.before:
                for m in c["mounts"]:
                    src = str(m["source"] or "")
                    if m["type"] == "bind" and m["rw"] and not src.endswith(".sock") and inside not in [Path(src), *Path(src).parents]:
                        skipped.append(f"server folder {src}")
            image = _any_image(c["image_id"] for c in self.before) if usable else ""
            changed = self._changed()
            saved = []
            _private(part / "volumes")
            with _Paused(self.before, self.log):
                if self.folder.is_dir():
                    _tar(self.folder, (r for r in _entries(self.folder) if r not in changed), part / "data.tar.gz")
                for i, (name, v) in enumerate(usable.items()):
                    _save_volume(image, name, part / "volumes" / f"{i}.tar.gz")
                    saved.append({"name": name, "file": f"volumes/{i}.tar.gz", "labels": v["labels"], "anonymous": v["anonymous"],
                                  "service": v["service"], "dest": v["dest"]})
            shutil.copy2(self.home / "pending" / "code.tar.gz", part / "code.tar.gz")
            size = sum(f.stat().st_size for f in part.rglob("*") if f.is_file())
            _write_json(part / "meta.json", {
                "id": bid, "kind": kind, "note": note, "created_at": datetime.utcnow().isoformat() + "Z", "size": size,
                "ref": self.release["fields"].get("branch"), "mode": _mode(self.p), "was_running": self.was_running,
                "changed": sorted(changed), "volumes": saved, "not_included": sorted(set(skipped)), "release": self.release,
                "mounts": self.before[0]["mounts"] if self.before else [],
                "project": {c.name: getattr(self.p, c.name) for c in Project.__table__.columns}})
            part.rename(self.home / bid)
        except BaseException:
            _rmtree(part)
            raise
        self.backup_id = bid
        self.log(f"[BACKUP] saved {bid} ({size / 1048576:.1f} MB, {len(saved)} volume(s))")
        for s in sorted(set(skipped)):
            self.log(f"[BACKUP] not included: {s}")
        return bid

    def done(self) -> None:
        """The new version works: it becomes the one to go back to."""
        try:
            self._save_release(_release_of(self.p, containers(self.p)))
            _rmtree(self.home / "pending")
            _prune(self.p.id)
        except (BackupError, OSError) as e:
            self.log(f"[BACKUP] warning: could not record this version for a rollback: {e}")

    def cancel(self) -> None:
        """Nothing was replaced (up to date, failed pull or build): the old version still runs."""
        try:
            if self.before:
                _retag(_images(self.before))
            if self.p.branch != self.previous_ref:
                set_fields(self.p, {"branch": self.previous_ref})
            if not self._changed():
                _rmtree(self.home / "pending")
        except (BackupError, OSError) as e:
            self.log(f"[BACKUP] warning: {e}")

    def halt(self) -> None:
        """Stop what a first deploy started, keeping its containers and data."""
        try:
            ids = [c["id"] for c in containers(self.p) if c["status"] in ("running", "restarting")]
            if ids:
                _docker("stop", *ids, check=False)
        except BackupError as e:
            self.log(f"[BACKUP] warning: {e}")

    def roll_back(self, reason: str, running: bool = False) -> str:
        """Put the previous version back. Data is left as it is; only when the previous
        version doesn't run with it either, the data from before the deploy is restored.
        running: the previous container itself was already put back."""
        self.log(f"[ROLLBACK] the new version is taken back: {reason}")
        if not self.was_running:
            return "There was no running version to go back to."
        try:
            problem = self._code_back(running)
        except (BackupError, OSError) as e:
            problem = str(e)
        if not problem:
            _rmtree(self.home / "pending")
            return f"Rolled back: the previous version ({self.previous_name()}) is running again."
        self.log(f"[ROLLBACK] the previous version doesn't run with the current data: {problem}")
        if not self.backup_id:
            return f"The rollback did not work ({problem}) and there is no data backup of this deploy."
        try:
            restore(self.p, self.backup_id, self.log)
            return f"Rolled back: the previous version and its data from backup {self.backup_id} are running again."
        except (BackupError, OSError) as e:
            return f"The rollback did not work: {e}. Backup {self.backup_id} is kept; restore it from the Backups list."

    # -- helpers --

    def previous_name(self) -> str:
        return str(self.release["fields"].get("branch") or "last working one")

    def _code_back(self, running: bool) -> Optional[str]:
        self.log(f"[ROLLBACK] going back to {self.previous_name()}...")
        changed, old = self._changed(), (_read_json(self.home / "pending" / "meta.json") or {}).get("files") or {}
        for rel in changed - set(old):
            target = self.folder / rel
            if target.is_file() or target.is_symlink():
                target.unlink()
        _extract(self.home / "pending" / "code.tar.gz", self.folder, (changed & set(old)) | {MANIFEST})
        apply_release(self.p, self.release, keep=True)
        have = _retag(self.release["images"])
        if not running:
            run_containers(self.p, self.log, build=not have, mounts=self.before[0]["mounts"])
        return watch(self.p, self.log, self.tolerate)

    @staticmethod
    def _sha1(path: Path) -> str:
        h = hashlib.sha1()
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1024 * 1024), b""):
                h.update(chunk)
        return h.hexdigest()

    def _changed(self) -> Set[str]:
        """Source files that differ between the version before this deploy and the folder now."""
        old = (_read_json(self.home / "pending" / "meta.json") or {}).get("files") or {}
        new = _tree(self.folder)
        if not new:
            return set()
        return {r for r in set(old) | set(new) if (old.get(r) or {}).get("sha1") != (new.get(r) or {}).get("sha1")}

    def _was_deployed(self) -> bool:
        return bool(self.release.get("images")) or any(_metas(self.home))

    def _save_release(self, release: Dict[str, Any]) -> None:
        _keep_images(release["images"])
        _write_json(_private(self.home / "release") / "meta.json", release)

    def _check_space(self) -> None:
        last = next((m.get("size") or 0 for m in _metas(self.home)), 0)
        if _free(self.home) < MIN_FREE + int(last * 1.2):
            raise BackupError("Not enough free disk space for a backup")


def note_started(project) -> None:
    """After Start/Restart, which can apply edited settings: the next deploy may treat them as good."""
    try:
        _write_json(_private(home(project.id)) / "started.json", _release_of(project, []))
    except OSError:
        pass


def keep_source(project, log: Log) -> None:
    """Before source files change without a deploy (Pull only): keep the deployed ones."""
    try:
        Guard(project, log).begin()
    except (BackupError, OSError) as e:
        log(f"[BACKUP] warning: the current source could not be kept for a rollback: {e}")


def set_fields(project, values: Dict[str, Any]) -> None:
    db = SessionLocal()
    try:
        db.query(Project).filter(Project.id == project.id).update(values)
        db.commit()
    finally:
        db.close()
    for k, v in values.items():
        setattr(project, k, v)


def apply_release(project, release: Dict[str, Any], keep: bool) -> None:
    """Put back config files and settings; edits that get replaced stay in the file history."""
    folder = Path(str(project.deploy_path))
    for name, content in release["config"].items():
        target = folder / name
        data = base64.b64decode(content) if content is not None else None
        now = target.read_bytes() if target.is_file() else None
        if now == data:
            continue
        if keep and now is not None:
            keep_file(project, target, "rollback")
        if data is None:
            target.unlink()
        else:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
    set_fields(project, release["fields"])


def run_containers(project, log: Log, build: bool = False, mounts: List[Dict[str, Any]] = ()) -> None:
    from app.services.deploy_service import DeployService
    cwd = str(project.deploy_path)
    if _mode(project) == "compose":
        cmd = ["docker", "compose", "-f", _compose_file(project), "up", "-d", "--remove-orphans"] + (["--build"] if build else ["--no-build"])
    else:
        if build and DeployService._run_with_stream(["docker", "build", "-t", project.name, "."], cwd, log) != 0:
            raise BackupError("The image could not be built again")
        _docker("rm", "-f", str(project.name), check=False)
        cmd = ["docker", "run", "-d", "--name", project.name]
        for m in mounts:
            cmd += ["-v", f"{m['name'] if m['type'] == 'volume' else m['source']}:{m['dest']}" + ("" if m["rw"] else ":ro")]
        cmd.append(project.name)
    if DeployService._run_with_stream(cmd, cwd, log) != 0:
        raise BackupError("The containers could not be started")


# ---------- backup and restore on request ----------

def create(project, log: Log, kind: str = "manual", note: str = "") -> str:
    g = Guard(project, log)
    g.begin()
    current = _release_of(project, g.before)  # as it is now, not as last deployed
    g.release = {**current, "images": current["images"] or g.release["images"]}
    _keep_images(g.release["images"])
    try:
        return g.save_data(kind, note)
    finally:
        if not g._changed():
            _rmtree(g.home / "pending")


def restore(project, backup_id: str, log: Log) -> None:
    """Put the project folder, volumes, settings and images back as they were in a backup."""
    base = home(project.id)
    src = base / backup_id
    meta = get_meta(base, backup_id)
    folder = Path(str(project.deploy_path))
    log(f"[RESTORE] checking backup {backup_id}...")
    archives = [p for p in (src / "code.tar.gz", src / "data.tar.gz") if p.exists()] + [src / v["file"] for v in meta["volumes"]]
    for a in archives:
        _check_archive(a)
    own = containers(project)
    ids = {c["id"] for c in own}
    for v in meta["volumes"]:
        users = set(_docker("ps", "-a", "-q", "--no-trunc", "--filter", f"volume={v['name']}").split()) - ids
        if users and not v["anonymous"]:
            raise BackupError(f"Volume {v['name']} is also used by a container of another app ({sorted(users)[0][:12]}); nothing was changed")

    safety = create(project, log, "before-restore", f"before restoring {backup_id}")
    log(f"[RESTORE] the state from now is saved as {safety}")

    fresh, old = folder.with_name(folder.name + ".restore"), folder.with_name(folder.name + ".before-restore")
    for d in (fresh, old):
        _rmtree(d)
    fresh.mkdir(parents=True)
    try:
        _extract(src / "data.tar.gz", fresh)
        jobs.check()
        _extract(src / "code.tar.gz", fresh, set(meta["changed"]) | {MANIFEST})
        if folder.is_dir():
            st = folder.stat()
            os.chmod(fresh, st.st_mode & 0o7777)
            if hasattr(os, "chown"):
                os.chown(fresh, st.st_uid, st.st_gid)
    except Exception as e:
        _rmtree(fresh)
        raise BackupError(f"The files could not be unpacked ({e}); nothing was changed")
    except jobs.Stopped:
        _rmtree(fresh)
        raise

    try:
        with jobs.shield("finishing the restore, because half a restore would damage the data"):
            log("[RESTORE] stopping the containers...")
            if own and _has_compose(project):
                _compose(project, "down", check=False)
            left = [c["id"] for c in containers(project)]
            if left:
                _docker("rm", "-f", *left)
            if folder.exists():
                folder.rename(old)
            fresh.rename(folder)
            project_mode = meta["mode"]
            image = _any_image(i["id"] for i in meta["release"]["images"]) if meta["volumes"] else ""
            later = []
            for v in meta["volumes"]:
                if v["anonymous"] and project_mode == "compose":
                    later.append(v)  # Compose gives these a new name: filled once the containers exist
                    continue
                log(f"[RESTORE] volume {v['name']}...")
                if _docker("volume", "ls", "-q", "--filter", f"name=^{re.escape(v['name'])}$").split():
                    _docker("volume", "rm", v["name"])
                labels = [x for k, val in (v["labels"] or {}).items() for x in ("--label", f"{k}={val}")]
                _docker("volume", "create", *labels, v["name"])
                _fill_volume(image, v["name"], src / v["file"])
            apply_release(project, meta["release"], keep=False)
            have = _retag(meta["release"]["images"])
            if later and _has_compose(project):
                _compose(project, "up", "--no-start", *([] if have else ["--build"]), timeout=1800)
                now = containers(project)
                for v in later:
                    name = next((m["name"] for c in now if c["service"] == v["service"] for m in c["mounts"]
                                 if m["type"] == "volume" and m["dest"] == v["dest"]), None)
                    if name:
                        _fill_volume(image, name, src / v["file"])
            problem = None
            if meta["was_running"]:
                log("[RESTORE] starting the containers...")
                run_containers(project, log, build=not have, mounts=meta["mounts"])
                problem = watch(project, log)
            _rmtree(old)
            _rmtree(base / "pending")
    except (BackupError, OSError) as e:
        if not folder.exists() and old.exists():
            old.rename(folder)
        _rmtree(fresh)
        raise BackupError(f"Restore stopped: {e}. The state from before it is backup {safety}")
    _write_json(_private(base / "release") / "meta.json", meta["release"])
    if problem:
        raise BackupError(f"Everything was restored, but {problem}. The state from before is backup {safety}")
    log("[RESTORE] done")


def operation(project, op_key: str, what: str, *args) -> None:
    """Run create or restore as a followable operation."""
    from app.services.deploy_service import DeployService
    log, status = DeployService._make_logger(project.id, what, op_key)
    try:
        status("running", f"[{what.upper()}] started")
        if what == "restore":
            restore(project, args[0], log)
            DeployService.remember_deployed(project)
            status("success", f"[RESTORE] backup {args[0]} is restored")
        else:
            bid = create(project, log, "manual", *args)
            status("success", f"[BACKUP] {bid} is ready")
    except (BackupError, OSError) as e:
        status("error", f"[{what.upper()}] {e}")
    except jobs.Stopped as stop:
        stop.note = "Nothing was changed." if what == "restore" else "The unfinished backup was removed; the app goes on."
        raise
    except Exception as e:
        status("error", f"[{what.upper()}] failed: {type(e).__name__}: {e}")


# ---------- deleted projects ----------

def retire(project) -> None:
    """Move a deleted project's backups away: its id can be given to a new project."""
    src = home(project.id)
    if src.exists():
        _rmtree(src / "pending")
        target = _private(BASE / "deleted") / f"{_new_id()}-{re.sub(r'[^A-Za-z0-9_.-]', '_', str(project.name))[:80]}"
        src.rename(target)


def list_deleted() -> List[Dict[str, Any]]:
    out = []
    for d in sorted((BASE / "deleted").glob("*"), reverse=True) if (BASE / "deleted").is_dir() else []:
        metas = _metas(d)
        if metas:
            out.append({"key": d.name, "name": metas[0]["project"]["name"], "backup": _public(metas[0]),
                        "size": sum(m.get("size") or 0 for m in metas)})
    return out


def _deleted_dir(key: str) -> Path:
    d = BASE / "deleted" / key
    if not re.fullmatch(r"[A-Za-z0-9_.-]+", key or "") or key in (".", "..") or not d.is_dir():
        raise BackupError("Deleted project not found")
    return d


def purge_deleted(key: str) -> None:
    _rmtree(_deleted_dir(key))
    _prune_images()


def revive(db, key: str) -> tuple:
    """Bring a deleted project back into the list; returns (project, backup id to restore)."""
    d = _deleted_dir(key)
    metas = _metas(d)
    if not metas:
        raise BackupError("This project has no usable backup")
    row = dict(metas[0]["project"])
    row.pop("id")
    if db.query(Project).filter(Project.name == row["name"]).first() or Path(row["deploy_path"]).exists():
        raise BackupError(f"A project or folder named {row['name']} exists already")
    for col in Project.__table__.columns:  # dates were stored as text
        if row.get(col.name) and str(col.type) == "DATETIME":
            try:
                row[col.name] = datetime.fromisoformat(row[col.name])
            except ValueError:
                row[col.name] = None
    if row.get("token_id") and not db.query(AccessToken).filter(AccessToken.id == row["token_id"]).first():
        row["token_id"] = None
    p = Project(**{k: v for k, v in row.items() if k in Project.__table__.columns})
    db.add(p)
    db.commit()
    db.refresh(p)
    _rmtree(home(p.id))  # leftovers of an older project with this id
    d.rename(home(p.id))
    return p, metas[0]["id"]


# ---------- file history ----------

def keep_file(project, target: Path, action: str) -> Optional[str]:
    """Copy a file or folder before it is changed or deleted."""
    if not target.exists():
        return None
    folder = Path(str(project.deploy_path)).resolve()
    rel = target.resolve().relative_to(folder).as_posix()
    size = sum(f.stat().st_size for f in target.rglob("*") if f.is_file()) if target.is_dir() else target.stat().st_size
    if size > MAX_KEPT_FILE or _free(home(project.id)) < MIN_FREE // 16 + size:
        raise BackupError(f"{rel} is too large to keep a copy of ({size // 1048576} MB); make a backup and remove it with the project terminal")
    hist = _private(_private(home(project.id)) / "files")
    fid = _new_id()
    d = _private(hist / fid)
    try:
        if target.is_dir():
            _tar(target, _entries(target), d / "folder.tar.gz")
        else:
            shutil.copy2(target, d / "content")
        _write_json(d / "meta.json", {"id": fid, "path": rel, "action": action, "is_dir": target.is_dir(), "size": size,
                                      "created_at": datetime.utcnow().isoformat() + "Z"})
    except BaseException:
        _rmtree(d)
        raise
    for m in _metas(hist)[FILE_HISTORY:]:
        _rmtree(hist / m["id"])
    return fid


def file_history(pid: int, path: str = "") -> List[Dict[str, Any]]:
    return [m for m in _metas(home(pid) / "files") if not path or m["path"] == path]


def restore_file(db, project, fid: str) -> str:
    """Put an old copy back; what it replaces is kept as well."""
    hist = home(project.id) / "files"
    meta = get_meta(hist, fid)
    folder = Path(str(project.deploy_path)).resolve()
    target = (folder / meta["path"]).resolve()
    if folder not in target.parents:
        raise BackupError("That path now leads outside the project folder")
    if target.exists() and target.is_dir() != meta["is_dir"]:
        raise BackupError(f"{meta['path']} is now a {'folder' if target.is_dir() else 'file'}; move it first")
    keep_file(project, target, "restore")
    if meta["is_dir"]:
        target.mkdir(parents=True, exist_ok=True)
        _extract(hist / fid / "folder.tar.gz", target)
        return meta["path"]
    data = (hist / fid / "content").read_bytes()
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(data)  # in place: a new inode would detach a bind-mounted file
    field = {".env": "env_content", "Dockerfile": "dockerfile_content", str(project.compose_file or ""): "compose_content"}.get(meta["path"])
    if field:
        setattr(project, field, data.decode("utf-8", "replace"))
        db.commit()
    return meta["path"]
