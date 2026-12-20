#!/usr/bin/env python3
import sys
from pathlib import Path

# If .env is missing, create a default one from env_maker before any config import.
env_path = Path(".env")
if not env_path.exists():
    try:
        from app.env_maker import refine_env
        env_path.write_text(refine_env(""), encoding="utf-8")
        print("[DockLiner] .env was missing. Created default .env.")
    except Exception as e:
        print(f"[DockLiner] Could not create default .env: {e}")

# Import app after env check.
from app.main import create_app

app = create_app()

import uvicorn
from app.core.config import settings, resolve_port, resolve_hosts

def _reload_excludes() -> list:
    """Folders the auto-reloader must ignore.

    uvicorn always watches the whole working folder, and on Windows the watcher
    reports absolute paths, so relative names like "projects" never match. Without
    the absolute paths below, every deploy that writes project files (.py/.html)
    restarted DockLiner mid-deploy and killed the running operation.
    """
    names = ["downloads", "github-cache", "projects", "doc", "__pycache__", "logs", "backups", ".git"]
    data_dirs = {settings.PROJECTS_DIR, settings.DOWNLOADS_DIR, settings.LOGS_DIR, *names}
    absolute = []
    for d in data_dirs:
        p = Path(d).resolve()
        p.mkdir(parents=True, exist_ok=True) if d in (settings.PROJECTS_DIR, settings.DOWNLOADS_DIR, settings.LOGS_DIR) else None
        if p.is_dir():
            absolute.append(str(p))
    return names + absolute + ["*.db", "*.log"]


if __name__ == "__main__":
    port = resolve_port()
    host = resolve_hosts()[0]
    uvicorn.run(
        "main:app",
        host=host,
        port=port,
        reload=True,
        reload_dirs=["app"],
        reload_includes=["*.py", "*.html", "*.css"],
        reload_excludes=_reload_excludes(),
        # Don't let an open live-log stream hold up a reload or a restart.
        timeout_graceful_shutdown=3,
    )
