"""Keeps the files an upgrade is about to change, and puts them back when it fails.

    python upgrade_tools.py save <install dir> <backup dir> <new commit>
    python upgrade_tools.py restore <install dir> <backup dir>

upgrade.sh, upgrade.ps1 and the web UI's update run a copy of this file from the backup
folder, so it has to work alone (standard library only, plain ASCII).
"""
import json
import os
import subprocess
import sys
import tarfile
import time
from datetime import datetime
from pathlib import Path


def git(root, *args):
    return subprocess.run(["git", *args], cwd=str(root), capture_output=True, text=True, encoding="utf-8", errors="replace")


def packages():
    r = subprocess.run([sys.executable, "-m", "pip", "list", "--format=freeze", "--disable-pip-version-check"],
                       capture_output=True, text=True)
    return sorted(line.strip() for line in r.stdout.splitlines() if "==" in line)


def save(root, backup, target):
    """Every file the update may write or delete, as it is on disk now, local edits included.
    .env is left out: the upgrade keeps its own copy and never writes the original."""
    listed = git(root, "ls-tree", "-r", "--name-only", "-z", target)
    if listed.returncode != 0:
        raise RuntimeError("git can't list the new version: " + listed.stderr.strip())
    names = set(listed.stdout.split("\0")) | set(git(root, "ls-files", "-z").stdout.split("\0"))
    names = sorted(names - {"", ".env"})
    there = [n for n in names if os.path.lexists(root / n) and not (root / n).is_dir()]
    archive = backup / "code.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        for name in there:
            tar.add(str(root / name), arcname=name, recursive=False)
    with tarfile.open(archive) as tar:  # a backup that can't be read back is no backup
        for m in tar:
            if m.isfile() and tar.extractfile(m).read() != (root / m.name).read_bytes():
                raise RuntimeError(m.name + " was not saved correctly")
    head = git(root, "rev-parse", "-q", "--verify", "HEAD").stdout.strip()
    (backup / "code.json").write_text(json.dumps(
        {"head": head, "absent": sorted(set(names) - set(there)), "packages": packages()}), encoding="utf-8")
    return len(there)


def _write(path, data, mode, mtime):
    if path.is_file() and not path.is_symlink() and path.read_bytes() == data:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + ".restore")
    tmp.write_bytes(data)
    os.chmod(tmp, mode)
    os.utime(tmp, (mtime, mtime))
    for attempt in range(20):  # on Windows this fails while something reads the file
        try:
            os.replace(tmp, path)
            return
        except PermissionError:
            time.sleep(0.25)
    os.replace(tmp, path)


def restore(root, backup):
    info = json.loads((backup / "code.json").read_text(encoding="utf-8"))
    with tarfile.open(backup / "code.tar.gz") as tar:
        for m in tar:
            path = root / m.name
            if m.issym():
                if path.is_symlink() or path.exists():
                    path.unlink()
                path.parent.mkdir(parents=True, exist_ok=True)
                os.symlink(m.linkname, path)
            elif m.isfile():
                _write(path, tar.extractfile(m).read(), m.mode, m.mtime)
    for name in info["absent"]:  # files only the new version has
        path = root / name
        try:
            path.unlink()
            for parent in path.parents:
                if parent == root:
                    break
                parent.rmdir()
        except OSError:
            pass
    if info["head"]:
        for attempt in range(5):
            r = git(root, "reset", "-q", info["head"])  # HEAD and index only, no files
            if r.returncode == 0:
                break
            time.sleep(1)
        else:
            print("The files are back, but git still names the new version: " + r.stderr.strip())
    now = set(packages())
    changed = [p for p in info["packages"] if p not in now]
    if changed and now:
        base = [sys.executable, "-m", "pip", "install", "-q", "--disable-pip-version-check", "--no-deps"]
        r = subprocess.run(base + changed, capture_output=True, text=True)
        if r.returncode != 0 and "externally-managed" in r.stderr:
            r = subprocess.run(base + ["--break-system-packages"] + changed, capture_output=True, text=True)
        print(("Python packages put back: " if r.returncode == 0 else "Could not put these Python packages back: ") + " ".join(changed))


def server_output(root, service=""):
    """The end of what the server printed, startup errors included."""
    if service and os.name != "nt":
        try:
            return subprocess.run(["journalctl", "-u", service, "-n", "80", "--no-pager"],
                                  capture_output=True, text=True, timeout=20).stdout
        except Exception:
            pass
    try:
        text = (Path(root) / "logs" / "dockliner.out").read_text(encoding="utf-8", errors="replace")
        return "\n".join(text.splitlines()[-80:])
    except OSError:
        return ""


def write_log(root, lines, output=""):
    """Writes a failed update's log and returns its path."""
    path = Path(root) / "logs" / f"upgrade_{datetime.now().strftime('%Y%m%d_%H%M%S')}.log"
    path.parent.mkdir(parents=True, exist_ok=True)
    text = "\n".join(lines) + "\n"
    if output:
        text += "\n--- server output ---\n" + output.rstrip() + "\n"
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write(text)
    return str(path)


if __name__ == "__main__":
    try:
        here, there = Path(sys.argv[2]).resolve(), Path(sys.argv[3]).resolve()
        if sys.argv[1] == "save":
            print(save(here, there, sys.argv[4]))
        else:
            restore(here, there)
    except Exception as e:
        print(f"{type(e).__name__}: {e}", file=sys.stderr)
        sys.exit(1)
