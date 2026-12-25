"""The files of the whole server, for the administrator in the browser. There is no MCP tool for this."""
import errno
import json
import os
import shutil
import stat
import tempfile
import time
import uuid
import zipfile
from pathlib import Path
from typing import Any, Dict, List

from app.core.config import settings

MAX_EDIT = 3 * 1024 * 1024
MAX_ZIP = 4 * 1024 ** 3
MAX_LIST = 5000
ROOT = Path(__file__).resolve().parents[2]
TRASH = ROOT / "backups" / "trash"
# Without these the server, or DockLiner, does not start again.
_KEEP = {"/", "/bin", "/boot", "/dev", "/etc", "/home", "/lib", "/lib32", "/lib64", "/opt", "/proc", "/root", "/run", "/sbin", "/srv", "/sys",
         "/tmp", "/usr", "/var", "/usr/bin", "/usr/lib", "/usr/sbin", "/var/lib", "/var/lib/docker", "/etc/ssh", "/www", "/www/server", "/www/wwwroot"}
if os.name == "nt":
    _KEEP |= {str(Path(p)).lower() for p in (os.environ.get("SystemRoot"), os.environ.get("ProgramFiles"), os.environ.get("ProgramData"),
                                             os.environ.get("ProgramFiles(x86)"), os.environ.get("USERPROFILE"), "C:\\Users") if p}


class Conflict(ValueError):
    pass


def resolve(path: str) -> Path:
    """Links in the folders are followed, the last part is not: a link is handled as a link."""
    p = Path(path)
    if "\0" in path or not p.is_absolute():
        raise ValueError("Give the full path")
    p = Path(os.path.normpath(path))
    try:
        return p.parent.resolve(strict=True) / p.name if p.name else p
    except (OSError, RuntimeError):
        raise ValueError("That folder does not exist")


def _guard(p: Path) -> None:
    text = str(p).lower() if os.name == "nt" else str(p)
    if p == Path(p.anchor) or text in _KEEP or p == ROOT or p in ROOT.parents or os.path.ismount(p) or p.parts[:2] in (('/', 'proc'), ('/', 'sys'), ('/', 'dev')):
        raise ValueError(f"{p} is needed by the server, so it can't be moved or deleted here")


def _name(name: str) -> str:
    if not name or name in (".", "..") or any(c in name for c in "/\\\0") or len(name.encode()) > 255:
        raise ValueError("This name can't be used")
    return name


def _owner(st: os.stat_result) -> str:
    if os.name == "nt":
        return ""
    import grp
    import pwd
    try:
        user = pwd.getpwuid(st.st_uid).pw_name
    except KeyError:
        user = str(st.st_uid)
    try:
        return f"{user}:{grp.getgrgid(st.st_gid).gr_name}"
    except KeyError:
        return f"{user}:{st.st_gid}"


def _entry(p: Path) -> Dict[str, Any]:
    st = p.lstat()
    link = stat.S_ISLNK(st.st_mode)
    is_dir = p.is_dir() if link else stat.S_ISDIR(st.st_mode)
    to = os.readlink(p) if link else ""
    return {"name": p.name, "path": str(p), "kind": "dir" if is_dir else "file" if link or stat.S_ISREG(st.st_mode) else "other", "link": to,
            "size": 0 if is_dir else st.st_size, "changed": int(st.st_mtime), "mode": f"{stat.S_IMODE(st.st_mode):03o}", "owner": _owner(st)}


def places() -> List[Dict[str, str]]:
    out = [{"name": "Projects", "path": str(Path(settings.PROJECTS_DIR).resolve())}, {"name": "DockLiner", "path": str(ROOT)}]
    if os.name == "nt":
        import psutil
        return out + [{"name": d.device, "path": d.device} for d in psutil.disk_partitions(all=False)]
    out.append({"name": "Server", "path": "/"})
    return out + [{"name": n, "path": p} for n, p in (("Home", str(Path.home())), ("Sites", "/www/wwwroot"), ("Logs", "/var/log"), ("Settings", "/etc")) if Path(p).is_dir()]


def listing(path: str) -> Dict[str, Any]:
    p = Path(path) if path else Path(places()[0]["path"])
    p = resolve(str(p))
    p = p.resolve()
    if not p.is_dir():
        raise ValueError("This folder does not exist")
    items, more = [], 0
    with os.scandir(p) as found:
        for e in found:
            if len(items) >= MAX_LIST:
                more += 1
                continue
            try:
                items.append(_entry(Path(e.path)))
            except OSError:
                continue
    items.sort(key=lambda i: (i["kind"] != "dir", i["name"].lower()))
    disk = shutil.disk_usage(p)
    return {"path": str(p), "parent": str(p.parent) if p.parent != p else "", "items": items, "more": more, "sep": os.sep, "free": disk.free, "total": disk.total}


def _regular(path: str) -> Path:
    p = resolve(path).resolve()
    if os.name != "nt" and str(p).startswith(("/proc/", "/sys/", "/dev/")):
        raise ValueError("Files of the running kernel can't be opened here")  # some never end
    if not p.exists():
        raise ValueError("This file does not exist")
    if not p.is_file():
        raise ValueError("This is not a file")
    return p


def read(path: str) -> Dict[str, Any]:
    p = _regular(path)
    st = p.stat()
    with p.open("rb") as f:
        data = f.read(MAX_EDIT + 1)
    if b"\0" in data[:8000]:
        return {"path": str(p), "size": st.st_size, "binary": True, "text": "", "version": "", "cut": False}
    cut = len(data) > MAX_EDIT
    try:
        text, exact = data[:MAX_EDIT].decode("utf-8"), not cut
    except UnicodeDecodeError:
        text, exact = data[:MAX_EDIT].decode("utf-8", "replace"), False
    return {"path": str(p), "size": st.st_size, "binary": False, "text": text, "cut": cut, "version": str(st.st_mtime_ns),
            "readonly": "" if exact else "This file is too big to edit here." if cut else "This file is not UTF-8 text, so saving it here would damage it."}


def write(path: str, text: str, version: str, new: bool = False) -> Dict[str, Any]:
    """`version` is what read() gave: a file that changed since then is not overwritten."""
    p = resolve(path)
    if p.is_symlink():
        p = p.resolve()
    data = text.encode("utf-8")
    if len(data) > MAX_EDIT:
        raise ValueError("This is too big to save here")
    if new:
        _name(p.name)
        with p.open("xb") as f:
            f.write(data)
    else:
        p = _regular(str(p))
        old = p.stat()
        if version != str(old.st_mtime_ns):
            raise Conflict("This file changed on the server after you opened it. Open it again first.")
        fd, tmp = tempfile.mkstemp(prefix=".dl-", dir=p.parent)
        try:
            with os.fdopen(fd, "wb") as f:
                f.write(data)
                f.flush()
                os.fsync(f.fileno())
            os.chmod(tmp, stat.S_IMODE(old.st_mode))
            if os.name != "nt":
                os.chown(tmp, old.st_uid, old.st_gid)
            try:
                os.replace(tmp, p)
            except OSError as e:  # one file mounted into a container can't be replaced, only written
                if e.errno not in (errno.EBUSY, errno.EXDEV):
                    raise
                p.write_bytes(data)
        finally:
            Path(tmp).unlink(missing_ok=True)
    return {"path": str(p), "version": str(p.stat().st_mtime_ns), "size": len(data)}


def make_folder(folder: str, name: str) -> str:
    p = resolve(folder).resolve() / _name(name)
    p.mkdir()
    return str(p)


def rename(path: str, to: str) -> str:
    """`to`: a new name, or a full path to move it there. Nothing is overwritten."""
    p = resolve(path)
    if not os.path.lexists(p):
        raise ValueError("This does not exist any more")
    _guard(p)
    target = resolve(to) if os.path.isabs(to) else p.with_name(_name(to))
    if target.is_dir() and os.path.isabs(to) and target != p:
        target = target / p.name
    if os.path.lexists(target) and not (os.name == "nt" and str(target).lower() == str(p).lower()):
        raise Conflict(f"{target} exists already")
    if not p.is_symlink() and p.is_dir() and p.resolve() in target.resolve().parents:
        raise ValueError("A folder can't be moved into itself")
    shutil.move(str(p), str(target))
    return str(target)


def copy(path: str, to: str) -> str:
    p, folder = resolve(path), resolve(to).resolve()
    if not folder.is_dir():
        raise ValueError("The folder to copy to does not exist")
    if p.is_dir() and not p.is_symlink() and (p.resolve() == folder or p.resolve() in folder.parents):
        raise ValueError("A folder can't be copied into itself")
    target, n = folder / p.name, 1
    while os.path.lexists(target):
        n += 1
        target = folder / f"{p.stem} ({n}){p.suffix}"
    if p.is_dir() and not p.is_symlink():
        shutil.copytree(p, target, symlinks=True)
    else:
        shutil.copy2(p, target, follow_symlinks=False)
    return str(target)


def chmod(path: str, mode: str) -> None:
    if os.name == "nt":
        raise ValueError("Windows has no such permissions")
    if len(mode) not in (3, 4) or any(c not in "01234567" for c in mode):
        raise ValueError("Write the permissions as numbers, such as 644 or 755")
    p = resolve(path)
    _guard(p)
    if p.is_symlink():
        raise ValueError("A link has no permissions of its own")
    os.chmod(p, int(mode, 8))


def folder_size(path: str, seconds: float = 20) -> Dict[str, Any]:
    end, total, n = time.monotonic() + seconds, 0, 0
    for root, dirs, names in os.walk(resolve(path)):
        for name in names:
            try:
                total += os.lstat(os.path.join(root, name)).st_size
                n += 1
            except OSError:
                pass
        if time.monotonic() > end:
            return {"size": total, "files": n, "complete": False}
    return {"size": total, "files": n, "complete": True}


# ---------- trash ----------

def _meta(folder: Path) -> Dict[str, Any]:
    try:
        return json.loads((folder / "meta.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}


def remove(path: str, forever: bool = False) -> None:
    p = resolve(path)
    if not os.path.lexists(p):
        raise ValueError("This does not exist any more")
    _guard(p)
    if p == TRASH or TRASH in p.parents:
        raise ValueError("Use the trash list for this")
    if not forever:
        TRASH.mkdir(parents=True, exist_ok=True)
        os.chmod(TRASH, 0o700)
        slot = TRASH / (time.strftime("%Y%m%d-%H%M%S-") + uuid.uuid4().hex[:6])
        slot.mkdir()
        (slot / "meta.json").write_text(json.dumps({"from": str(p), "at": int(time.time()), "dir": p.is_dir() and not p.is_symlink()}), encoding="utf-8")
        try:
            os.rename(p, slot / "item")
            return
        except OSError as e:
            shutil.rmtree(slot, ignore_errors=True)
            if e.errno == errno.EXDEV or getattr(e, "winerror", None) == 17:
                raise Conflict("This is on another disk, so it can't go to the trash. It can only be deleted for good.")
            raise
    _erase(p)


def _erase(p: Path) -> None:
    if p.is_dir() and not p.is_symlink():
        shutil.rmtree(p)
    else:
        p.unlink()


def trash() -> List[Dict[str, Any]]:
    if not TRASH.is_dir():
        return []
    return [{"id": d.name, **m} for d in sorted(TRASH.iterdir(), reverse=True) if (m := _meta(d))]


def _slot(item: str) -> Path:
    d = TRASH / _name(item)
    if not _meta(d):
        raise ValueError("This is not in the trash")
    return d


def restore(item: str) -> str:
    d = _slot(item)
    to = Path(_meta(d)["from"])
    if os.path.lexists(to):
        raise Conflict(f"{to} exists already")
    to.parent.mkdir(parents=True, exist_ok=True)
    os.rename(d / "item", to)
    shutil.rmtree(d, ignore_errors=True)
    return str(to)


def erase(item: str) -> None:
    shutil.rmtree(_slot(item))


# ---------- up and down ----------

def upload_target(folder: str, name: str, replace: bool) -> Path:
    p = resolve(folder).resolve() / _name(Path(name.replace("\\", "/")).name)
    if os.path.lexists(p) and (not replace or not p.is_file()):
        raise Conflict(f"{p.name} exists already")
    return p


def zipped(path: str) -> Path:
    """A folder as a temporary zip file; the caller deletes it."""
    p = resolve(path).resolve()
    size = folder_size(str(p))
    if not size["complete"] or size["size"] > MAX_ZIP:
        raise ValueError("This folder is too big to download in one piece")
    free = shutil.disk_usage(tempfile.gettempdir()).free
    if size["size"] * 1.1 > free:
        raise ValueError("There is not enough free space to pack this folder")
    fd, name = tempfile.mkstemp(suffix=".zip")
    os.close(fd)
    try:
        with zipfile.ZipFile(name, "w", zipfile.ZIP_DEFLATED, compresslevel=1, strict_timestamps=False) as z:
            for root, dirs, names in os.walk(p):
                for n in names:
                    f = Path(root) / n
                    if f.is_file() and not f.is_symlink():
                        try:
                            z.write(f, f.relative_to(p.parent))
                        except PermissionError:
                            continue
    except BaseException:
        Path(name).unlink(missing_ok=True)
        raise
    return Path(name)
