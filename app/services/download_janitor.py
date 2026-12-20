"""Automatic disposal of download garbage.

Runs shortly after startup and then every hour (and on demand from the
Downloads page). It only ever deletes things inside DOWNLOADS_DIR, and never
anything a project points at (Project.source_path) or a download in progress.

What counts as garbage:
  * failed downloads (status "error") older than 1 hour
  * downloads stuck in "pending"/"downloading" for more than 6 hours
  * leftover .zip archives older than 1 hour (extraction normally removes them)
  * superseded snapshots: an older copy of the same repo@ref that no project
    uses, once a newer finished copy exists
  * git working copies of projects that were deleted, or that their project
    no longer uses (repo changed) for over a day
Opt-in (off by default):
  * unused finished downloads older than DOWNLOAD_RETENTION_DAYS (0 = keep)
  * untracked folders older than 1 day (CLEANUP_UNTRACKED_FOLDERS=true)
"""
from __future__ import annotations

import os
import shutil
import threading
import time
from datetime import datetime, timedelta
from pathlib import Path
from typing import Any, Dict, List, Optional, Set

from app.core.config import settings
from app.core.db import SessionLocal

INTERVAL_SECONDS = 3600
FIRST_RUN_DELAY = 90


def _size(path: Path) -> int:
    if path.is_file():
        try:
            return path.stat().st_size
        except OSError:
            return 0
    total = 0
    for root, _dirs, files in os.walk(str(path)):
        for f in files:
            try:
                total += os.path.getsize(os.path.join(root, f))
            except OSError:
                pass
    return total


def _age(path: Path) -> timedelta:
    try:
        return datetime.now() - datetime.fromtimestamp(path.stat().st_mtime)
    except OSError:
        return timedelta(0)


class DownloadJanitor:
    _lock = threading.Lock()
    _thread: Optional[threading.Thread] = None
    last_report: Dict[str, Any] = {}

    @staticmethod
    def _root() -> Path:
        return Path(settings.DOWNLOADS_DIR).resolve()

    @classmethod
    def _inside_root(cls, p: Path) -> bool:
        root = cls._root()
        try:
            rp = p.resolve()
        except OSError:
            return False
        return rp != root and root in rp.parents

    @classmethod
    def _protected(cls, db) -> Set[Path]:
        """Paths that projects depend on: never delete these or anything above them."""
        from app.models.project import Project
        keep: Set[Path] = set()
        for p in db.query(Project).all():
            for raw in (p.source_path, p.deploy_path):
                if raw:
                    try:
                        keep.add(Path(raw).resolve())
                    except OSError:
                        pass
        return keep

    @classmethod
    def _is_protected(cls, path: Path, protected: Set[Path]) -> bool:
        rp = path.resolve()
        for k in protected:
            if rp == k or rp in k.parents or k in rp.parents:
                return True
        return False

    @classmethod
    def run(cls, dry_run: bool = False) -> Dict[str, Any]:
        """Delete (or with dry_run, list) download garbage. Returns a report."""
        from app.models.project import Download

        if not cls._lock.acquire(blocking=False):
            return {"skipped": "cleanup already running"}
        removed: List[Dict[str, Any]] = []
        db = SessionLocal()
        try:
            root = cls._root()
            if not root.exists():
                return {"removed": [], "freed_bytes": 0, "dry_run": dry_run}
            protected = cls._protected(db)
            now = datetime.utcnow()
            retention = int(getattr(settings, "DOWNLOAD_RETENTION_DAYS", 0) or 0)
            untracked_ok = bool(getattr(settings, "CLEANUP_UNTRACKED_FOLDERS", False))

            def drop_row(dl, reason: str) -> None:
                all_paths = [Path(x) for x in (dl.extracted_path, dl.download_path) if x]
                # Never touch a download a project still uses, whether or not its files exist,
                # and leave alone records whose files live outside DOWNLOADS_DIR.
                if any(cls._is_protected(p, protected) for p in all_paths):
                    return
                if any(not cls._inside_root(p) for p in all_paths):
                    return
                paths = [p for p in all_paths if p.exists()]
                freed = sum(_size(p) for p in paths)
                removed.append({"name": f"{dl.owner}/{dl.repo}@{dl.ref}", "reason": reason, "bytes": freed, "id": dl.id})
                if dry_run:
                    return
                for p in paths:
                    if p.is_dir():
                        shutil.rmtree(p, ignore_errors=True)
                    else:
                        try:
                            p.unlink()
                        except OSError:
                            pass
                db.delete(dl)

            rows = db.query(Download).order_by(Download.created_at.desc()).all()
            handled: Set[int] = set()

            for dl in rows:
                updated = dl.updated_at or dl.created_at or now
                age = now - updated
                if dl.status == "error" and age > timedelta(hours=1):
                    drop_row(dl, "failed download"); handled.add(dl.id)
                elif dl.status in ("pending", "downloading") and age > timedelta(hours=6):
                    drop_row(dl, "stuck download"); handled.add(dl.id)

            # Superseded snapshots: keep the newest finished copy per repo@ref.
            newest: Dict[tuple, Any] = {}
            for dl in rows:
                if dl.id in handled or dl.status != "done":
                    continue
                key = (dl.owner, dl.repo, dl.ref)
                if key not in newest:
                    newest[key] = dl
                    continue
                drop_row(dl, "superseded by a newer copy"); handled.add(dl.id)

            if retention > 0:
                cutoff = timedelta(days=retention)
                for dl in rows:
                    if dl.id in handled or dl.status != "done":
                        continue
                    if now - (dl.updated_at or dl.created_at or now) > cutoff:
                        drop_row(dl, f"unused for {retention}+ days"); handled.add(dl.id)

            if not dry_run:
                db.commit()

            # Files and folders on disk that nothing tracks.
            tracked: Set[Path] = set()
            for dl in db.query(Download).all():
                for raw in (dl.extracted_path, dl.download_path):
                    if raw:
                        try:
                            tracked.add(Path(raw).resolve())
                        except OSError:
                            pass
            from app.models.project import Project
            project_ids = {pid for (pid,) in db.query(Project.id).all()}
            entries = []
            for entry in root.iterdir():
                if entry.is_dir() and entry.name == "_git":
                    # Per-project git checkouts: drop the ones whose project is gone.
                    entries.extend(sub for sub in entry.iterdir() if sub.is_dir())
                else:
                    entries.append(entry)
            for entry in entries:
                rp = entry.resolve()
                if rp in tracked or any(rp in t.parents for t in tracked):
                    continue
                if cls._is_protected(entry, protected):
                    continue
                if entry.is_file() and entry.suffix.lower() == ".zip" and _age(entry) > timedelta(hours=1):
                    reason = "leftover archive"
                elif entry.is_dir() and entry.parent.name == "_git" and entry.parent.parent.resolve() == root:
                    # git working copy named "<project id>_owner_repo": drop it only once that
                    # project is gone (and not mid-clone: the copy must be an hour old).
                    # (A copy its project still points at is protected above.)
                    pid = entry.name.split("_", 1)[0]
                    if not pid.isdigit():
                        continue
                    if int(pid) not in project_ids:
                        if _age(entry) < timedelta(hours=1):
                            continue
                        reason = "git copy of a deleted project"
                    else:
                        # The project moved to another repo or source; keep the copy a day
                        # in case it switches back (saves a full re-clone).
                        if _age(entry) < timedelta(days=1):
                            continue
                        reason = "git copy no longer used by its project"
                elif entry.is_dir() and untracked_ok and _age(entry) > timedelta(days=1):
                    reason = "untracked folder"
                else:
                    continue
                freed = _size(entry)
                removed.append({"name": entry.name, "reason": reason, "bytes": freed})
                if dry_run:
                    continue
                if entry.is_dir():
                    shutil.rmtree(entry, ignore_errors=True)
                else:
                    try:
                        entry.unlink()
                    except OSError:
                        pass

            report = {
                "removed": removed,
                "count": len(removed),
                "freed_bytes": sum(r["bytes"] for r in removed),
                "dry_run": dry_run,
                "ran_at": datetime.utcnow().isoformat() + "Z",
            }
            if not dry_run:
                cls.last_report = report
                if removed:
                    try:
                        from app.services.log_service import LogService
                        LogService.add("cleanup", f"auto-cleanup removed {len(removed)} item(s), freed {report['freed_bytes']} bytes", "info")
                    except Exception:
                        pass
            return report
        except Exception as e:
            db.rollback()
            return {"error": f"{type(e).__name__}: {e}", "removed": removed}
        finally:
            db.close()
            cls._lock.release()

    @classmethod
    def start_background(cls) -> None:
        if not getattr(settings, "AUTO_CLEANUP", True):
            return
        if cls._thread and cls._thread.is_alive():
            return

        def loop() -> None:
            time.sleep(FIRST_RUN_DELAY)
            while True:
                try:
                    cls.run()
                except Exception:
                    pass
                time.sleep(INTERVAL_SECONDS)

        cls._thread = threading.Thread(target=loop, name="download-janitor", daemon=True)
        cls._thread.start()
