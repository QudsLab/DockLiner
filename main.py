#!/usr/bin/env python3
"""Starts DockLiner. The server is one program written in Rust (src/); this file only fetches the one
that belongs to this version, checks it, and hands over to it. Python's standard library is enough.

    python3 main.py              start the server
    python3 main.py COMMAND      migrate, backup-db, use-local-db ... (python3 main.py help)
"""
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = os.path.dirname(os.path.abspath(__file__))
EXE = ".exe" if os.name == "nt" else ""


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for part in iter(lambda: f.read(1 << 20), b""):
            h.update(part)
    return h.hexdigest()


def fetch(url, want, path):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path))
    try:
        for attempt in range(3):
            try:
                with urllib.request.urlopen(url, timeout=60) as r, open(tmp, "wb") as f:
                    shutil.copyfileobj(r, f)
                break
            except OSError as e:
                if attempt == 2:
                    raise SystemExit(f"[DockLiner] {url} could not be downloaded: {e}")
                time.sleep(3)
        if sha256(tmp) != want:
            raise SystemExit(f"[DockLiner] {url} is not the file this version names; it is not used")
        os.chmod(tmp, 0o755)
        os.close(fd)
        fd = None
        os.replace(tmp, path)
    finally:
        if fd is not None:
            os.close(fd)
        if os.path.exists(tmp):
            os.unlink(tmp)


def program(listing=None):
    """The path of the program for this computer, downloaded when it isn't here yet."""
    own = os.environ.get("DOCKLINER_BIN") or os.path.join(ROOT, "target", "release", "dockliner" + EXE)
    if not listing and os.path.isfile(own):
        return own  # built here with `cargo build --release`
    with open(listing or os.path.join(ROOT, "bin.json"), encoding="utf-8") as f:
        info = json.load(f)
    machine = {"amd64": "x86_64", "x86_64": "x86_64", "arm64": "arm64", "aarch64": "arm64"}.get(platform.machine().lower(), platform.machine().lower())
    name = f"{platform.system().lower()}-{machine}"
    if name not in info["files"]:
        raise SystemExit(f"[DockLiner] There is no ready program for {name}. Install Rust and run: cargo build --release")
    f = info["files"][name]
    folder = os.path.join(ROOT, "bin")
    path = os.path.join(folder, f"dockliner-{info['version']}-{f['sha256'][:12]}{EXE}")
    if not os.path.isfile(path) or sha256(path) != f["sha256"]:
        print(f"[DockLiner] Downloading DockLiner {info['version']} for {name}...", flush=True)
        fetch(f["url"], f["sha256"], path)
        old = sorted((os.path.join(folder, n) for n in os.listdir(folder) if n.startswith("dockliner-")), key=os.path.getmtime)
        for p in old[:-4]:  # the versions before stay, to go back without a network
            try:
                os.unlink(p)
            except OSError:
                pass
    return path


def main(args):
    if args[:1] == ["--get"]:  # an upgrade fetches and tries the next version before it changes anything
        subprocess.run([program(args[1] if args[1:] else None), "--version"], check=True, timeout=30)
        return 0
    path = program()
    os.chdir(ROOT)
    os.environ["DOCKLINER_PYTHON"] = sys.executable
    # The scripts that restart and upgrade DockLiner find it by "<folder>/main.py" in its command line.
    argv = ["dockliner", os.path.join(ROOT, "main.py"), *args]
    if os.name != "nt":
        os.execv(path, argv)
    # Windows can't replace a running program, so this one waits for it.
    try:
        return subprocess.run(argv, executable=path).returncode
    except KeyboardInterrupt:
        return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
