"""Docker images: search, download, and a look inside (settings, layers, files) without running them."""
import json
import re
import subprocess
import tarfile
import threading
import time
import uuid
from collections import OrderedDict
from typing import Any, Dict, List

from app.services import jobs
from app.services.dockliner_service import DockLinerService

REF = re.compile(r"[a-z0-9][\w.\-/:]{0,250}(@sha256:[0-9a-f]{64})?")
LABEL = "dockliner.look=1"  # containers made only to read an image; they are never started
MAX_ENTRIES = 400_000
MAX_VIEW = 1024 * 1024


def _docker(*args: str, timeout: int = 60) -> str:
    r = DockLinerService._run(["docker", *args], timeout=timeout)
    if r.returncode != 0:
        raise ValueError((r.stderr or r.stdout or "Docker did not answer").strip()[-400:])
    return r.stdout


def _ref(ref: str) -> str:
    ref = ref.strip()
    if not REF.fullmatch(ref):
        raise ValueError("Write an image name such as nginx, nginx:1.27 or ghcr.io/owner/app:latest")
    return ref


def search(term: str) -> List[Dict[str, Any]]:
    term = term.strip()
    if not re.fullmatch(r"[\w][\w.\-/ ]{0,80}", term):
        raise ValueError("Search with letters and numbers")
    out = []
    for line in _docker("search", "--limit", "25", "--no-trunc", "--format", "{{json .}}", term, timeout=25).splitlines():
        i = json.loads(line)
        out.append({"name": i.get("Name"), "about": i.get("Description") or "", "stars": int(i.get("StarCount") or 0),
                    "official": str(i.get("IsOfficial")).lower() in ("true", "[ok]")})
    return out


# ---------- download ----------

_pulls: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()


def pulls() -> List[Dict[str, Any]]:
    return [{k: v for k, v in p.items() if k != "layers"} for p in reversed(list(_pulls.values()))]


def pull(ref: str) -> Dict[str, Any]:
    ref = _ref(ref)
    if ":" not in ref.rsplit("/", 1)[-1] and "@" not in ref:
        ref += ":latest"
    key = f"image-pull:{ref}"
    if jobs.claim(key, "An image download", "image", op_key=key):
        raise ValueError(f"{ref} is being downloaded already")
    _pulls.pop(ref, None)
    p = _pulls[ref] = {"ref": ref, "job": key, "state": "running", "done": 0, "total": 0, "line": "Asking the registry", "at": int(time.time()), "layers": {}}
    while len(_pulls) > 20:
        _pulls.popitem(last=False)

    def on_line(line: str) -> None:
        p["line"] = line[-300:]
        m = re.match(r"([0-9a-f]{12}): (.+)", line)
        if m:
            p["layers"][m[1]] = m[2].startswith(("Pull complete", "Already exists"))
            p["done"], p["total"] = sum(p["layers"].values()), len(p["layers"])

    def work() -> None:
        try:
            exe = DockLinerService._find_docker() or "docker"
            rc = jobs.stream([exe, "pull", ref], ".", on_line)
            p["state"] = "done" if rc == 0 else "error"
            if rc == 0:
                p.update(line="Downloaded", done=p["total"])
        except jobs.Stopped:
            p.update(state="stopped", line="Stopped")
            raise
        except Exception as e:
            p.update(state="error", line=str(e)[-300:])
    threading.Thread(target=jobs.do, args=(key, work), daemon=True).start()
    return {"ref": ref}


# ---------- what is inside ----------

def details(ref: str) -> Dict[str, Any]:
    i = json.loads(_docker("image", "inspect", _ref(ref)))[0]
    c = i.get("Config") or {}
    layers = []
    for line in _docker("history", "--no-trunc", "--format", "{{json .}}", i["Id"]).splitlines():
        h = json.loads(line)
        made = re.sub(r"^/bin/sh -c (#\(nop\)\s*)?", "", h.get("CreatedBy") or "")
        layers.append({"step": re.sub(r"\s+", " ", made).strip()[:2000], "size": h.get("Size") or "", "created": h.get("CreatedSince") or ""})
    return {"id": i["Id"], "tags": i.get("RepoTags") or [], "digests": i.get("RepoDigests") or [], "created": i.get("Created"),
            "size": i.get("Size") or 0, "os": i.get("Os"), "arch": i.get("Architecture"), "env": c.get("Env") or [],
            "entrypoint": c.get("Entrypoint") or [], "cmd": c.get("Cmd") or [], "workdir": c.get("WorkingDir") or "/", "user": c.get("User") or "root",
            "ports": sorted(c.get("ExposedPorts") or {}), "volumes": sorted(c.get("Volumes") or {}), "labels": c.get("Labels") or {},
            "layers": layers[::-1]}


class _Look:
    """A container of the image that is never started, only to read its files; removed at the end."""

    def __init__(self, image: str):
        self.image = image

    def __enter__(self) -> str:
        # The command is never run, but some images have none and Docker wants one.
        self.id = _docker("create", "--pull", "never", "--network", "none", "--label", LABEL, "--name", f"dockliner-look-{uuid.uuid4().hex[:8]}",
                          self.image, "look").strip().splitlines()[-1]
        return self.id

    def __exit__(self, *_):
        DockLinerService._run(["docker", "rm", "-f", "-v", self.id], timeout=60)


_indexes: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
_index_lock = threading.Lock()


def _index(image: str, into: Dict[str, Any]) -> None:
    try:
        folders: Dict[str, Dict[str, Any]] = {"": {}}
        n = 0
        with _Look(image) as cid:
            p = subprocess.Popen([DockLinerService._find_docker() or "docker", "export", cid], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            try:
                with tarfile.open(fileobj=p.stdout, mode="r|", bufsize=1024 * 1024) as tar:
                    for m in tar:
                        tar.members = []  # tarfile keeps every entry it saw
                        path = m.name.strip("/").removeprefix("./")
                        if not path or path == ".":
                            continue
                        parent, _, name = path.rpartition("/")
                        kind = "dir" if m.isdir() else "link" if m.issym() else "file"
                        folders.setdefault(parent, {})[name] = {"name": name, "kind": kind, "size": m.size, "mode": oct(m.mode)[2:],
                                                                "to": m.linkname if m.issym() or m.islnk() else ""}
                        if m.isdir():
                            folders.setdefault(path, {})
                        n += 1
                        into["seen"] = n
                        if n >= MAX_ENTRIES:
                            into["cut"] = True
                            break
            finally:
                p.kill()
                p.wait()
        sizes: Dict[str, int] = {}
        for folder, items in folders.items():
            own = sum(i["size"] for i in items.values() if i["kind"] == "file")
            parts = folder.split("/") if folder else []
            for depth in range(len(parts) + 1):
                key = "/".join(parts[:depth])
                sizes[key] = sizes.get(key, 0) + own
        into.update(folders=folders, sizes=sizes, state="ready")
    except Exception as e:
        into.update(state="error", error=str(e)[:400])


def files(ref: str, path: str = "") -> Dict[str, Any]:
    """The files in one folder. The first time all of the image is read: `state` is then "reading"."""
    image = json.loads(_docker("image", "inspect", _ref(ref)))[0]["Id"]
    with _index_lock:
        entry = _indexes.get(image)
        if not entry or entry["state"] == "error" and time.monotonic() - entry["at"] > 5:
            entry = _indexes[image] = {"state": "reading", "seen": 0, "at": time.monotonic()}
            while len(_indexes) > 3:
                _indexes.popitem(last=False)
            threading.Thread(target=_index, args=(image, entry), daemon=True).start()
        _indexes.move_to_end(image)
    if entry["state"] != "ready":
        return {"state": entry["state"], "seen": entry["seen"], "error": entry.get("error", "")}
    path = path.strip("/")
    items = entry["folders"].get(path)
    if items is None:
        raise ValueError("This folder is not in the image")
    out = [{**i, "size": entry["sizes"].get(f"{path}/{i['name']}".strip("/"), 0)} if i["kind"] == "dir" else i for i in items.values()]
    return {"state": "ready", "path": path, "cut": bool(entry.get("cut")), "total": entry["seen"],
            "items": sorted(out, key=lambda i: (i["kind"] != "dir", i["name"].lower()))}


def read(ref: str, path: str) -> Dict[str, Any]:
    image = json.loads(_docker("image", "inspect", _ref(ref)))[0]["Id"]
    if not path.strip("/") or "\0" in path:
        raise ValueError("Choose a file")
    with _Look(image) as cid:
        p = subprocess.Popen([DockLinerService._find_docker() or "docker", "cp", "-L", f"{cid}:/{path.strip('/')}", "-"],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            with tarfile.open(fileobj=p.stdout, mode="r|") as tar:
                m = tar.next()
                if m is None or not m.isreg():
                    raise ValueError("This is not a file")
                data = tar.extractfile(m).read(MAX_VIEW)
                size = m.size
        except tarfile.TarError:
            raise ValueError("The file could not be read")
        finally:
            p.kill()
            p.communicate()
    binary = b"\0" in data[:8000]
    return {"path": path, "size": size, "binary": binary, "cut": size > len(data), "text": "" if binary else data.decode("utf-8", "replace")}


def sweep() -> None:
    """Containers of a look that was cut short by a restart."""
    try:
        old = _docker("ps", "-a", "-q", "--filter", f"label={LABEL}").split()
        if old:
            _docker("rm", "-f", "-v", *old)
    except Exception:
        pass
