import base64
import hashlib
import json
import os
import shutil
import subprocess
import uuid
import threading
from pathlib import Path
from typing import Optional, Callable, Dict, Any
from urllib.parse import urlparse
from app.core.config import settings
from app.services import jobs
from app.services.dockliner_service import DockLinerService
from app.services.github_download_service import GitHubDownloadService
from app.models.project import Deployment, Download, AccessToken, OperationLog
from app.core.db import SessionLocal

def _human_size(num) -> str:
    size = float(num or 0)
    for unit in ("B", "KB", "MB", "GB"):
        if size < 1024 or unit == "GB":
            return f"{size:.1f} {unit}"
        size /= 1024
    return f"{size:.1f} GB"


# Written into each deploy_path: which files came from the source, so syncs can
# copy only what changed and delete only files the source removed (never data
# the app itself wrote there, such as bind-mounted volumes).
MANIFEST_NAME = ".dockliner-manifest.json"
SKIP_DIRS = {".git"}


def _sha1(path: Path) -> str:
    h = hashlib.sha1()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def _write_if_changed(path: Path, text: str) -> bool:
    """Write only when the content differs, so unchanged files keep their mtime."""
    data = text.encode("utf-8")
    try:
        if path.read_bytes() == data:
            return False
    except OSError:
        pass
    path.write_bytes(data)
    return True


# What was last deployed successfully, per project: a fingerprint of the deploy
# inputs (source files, edited compose/.env/Dockerfile, commands). Kept outside the
# deploy folder so it never ends up in a Docker build context.
_DEPLOY_STATE_LOCK = threading.Lock()


def _deploy_state_file() -> Path:
    return Path(settings.LOGS_DIR) / "deploy_state.json"


# One build/deploy/update/pull per project at a time. Two at once (Projects list +
# project page, two tabs, a double click) would race on the same files and on
# `docker compose up`, leaving half-recreated containers behind.
_ACTIVE = jobs._jobs


def claim_project(pid: int, what: str, op_type: str = "", op_key: str = "") -> Optional[str]:
    """Reserve the project; returns what is already running if it is busy."""
    return jobs.claim(pid, what, op_type, op_key, pid)


def release_project(pid: int) -> None:
    jobs.release(pid)


def run_claimed(pid: int, fn, *args) -> None:
    """Thread target: run fn(*args) and free the project afterwards, whatever happens."""
    jobs.do(pid, fn, *args)


class DeployService:
    DEBUG = True  # always keep verbose debug logs for deployments

    @staticmethod
    def _debug(logs: list, msg: str) -> None:
        if DeployService.DEBUG:
            logs.append(f"[DEBUG] {msg}")

    @staticmethod
    def _parse_github_url(url: str) -> tuple:
        """Parse https://github.com/owner/repo.git or https://github.com/owner/repo into (owner, repo)."""
        parsed = urlparse(str(url or ""))
        if parsed.netloc.lower() != "github.com":
            return None, None
        parts = [p for p in parsed.path.strip("/").split("/") if p]
        if len(parts) < 2:
            return None, None
        owner = parts[0]
        repo = parts[1].replace(".git", "")
        return owner, repo

    @staticmethod
    def _ensure_github_source(project, token: Optional[str] = None) -> str:
        """For a github project, materialize the source once into downloads/ and return the extracted path."""
        if project.source_path:
            src = Path(project.source_path)
            if src.exists():
                return str(src)
        owner, repo = DeployService._parse_github_url(project.github_repo_url)
        if not owner or not repo:
            raise RuntimeError(f"invalid github repo url: {project.github_repo_url}")
        ref = project.branch or project.release_tag or "main"
        db = SessionLocal()
        try:
            # Find an existing successful download for this repo/ref.
            dl = (
                db.query(Download)
                .filter(Download.owner == owner, Download.repo == repo, Download.ref == ref, Download.status == "done")
                .order_by(Download.created_at.desc())
                .first()
            )
            if not dl:
                token_id = project.token_id
                if not token_id:
                    tok = db.query(AccessToken).first()
                    token_id = tok.id if tok else None
                dl = GitHubDownloadService.create_download(db, token_id or 0, owner, repo, ref)
                GitHubDownloadService.start_download(dl, token or "", db=db)
            if not dl.extracted_path or not Path(dl.extracted_path).exists():
                raise RuntimeError("github source download missing")
            return str(dl.extracted_path)
        finally:
            db.close()

    @staticmethod
    def refresh_github_source(project, token: Optional[str] = None, log: Optional[Callable[[str], None]] = None) -> str:
        """Download the latest snapshot of the project's repo/ref and point the project at it.

        The previous snapshot folder is removed when no other project uses it, so
        repeated pulls don't pile up stale copies in downloads/.
        """
        from app.models.project import Project
        say = log or (lambda _m: None)
        owner, repo = DeployService._parse_github_url(project.github_repo_url)
        if not owner or not repo:
            raise RuntimeError(f"invalid github repo url: {project.github_repo_url}")
        ref = project.branch or project.release_tag or "main"
        db = SessionLocal()
        try:
            token_id = project.token_id
            if not token_id:
                tok = db.query(AccessToken).first()
                token_id = tok.id if tok else None
            say(f"[PULL] downloading latest {owner}/{repo}@{ref} ...")
            dl = GitHubDownloadService.create_download(db, token_id or 0, owner, repo, ref)
            try:
                GitHubDownloadService.start_download(dl, token or "", db=db)
            except Exception as e:
                dl.status = "error"
                dl.error_message = str(e)
                db.commit()
                raise RuntimeError(f"download failed: {e}")
            if not dl.extracted_path or not Path(dl.extracted_path).exists():
                raise RuntimeError("github source download missing")

            old_path = project.source_path
            row = db.query(Project).filter(Project.id == project.id).first()
            if row:
                row.source_path = dl.extracted_path
            db.commit()
            project.source_path = dl.extracted_path
            say(f"[PULL] snapshot ready ({_human_size(dl.size_bytes)})")

            # Drop the old snapshot if nobody else references it.
            if old_path and old_path != dl.extracted_path:
                in_use = db.query(Project).filter(Project.source_path == old_path).count()
                if not in_use:
                    for old in db.query(Download).filter(Download.extracted_path == old_path).all():
                        db.delete(old)
                    db.commit()
                    shutil.rmtree(old_path, ignore_errors=True)
            return str(dl.extracted_path)
        finally:
            db.close()

    # ---------- incremental GitHub source (git) ----------

    @staticmethod
    def _git_env(token: Optional[str]) -> dict:
        """Auth for private repos via env-provided config, so the token never lands
        in .git/config or on the command line (visible in `ps`)."""
        env = os.environ.copy()
        env["GIT_TERMINAL_PROMPT"] = "0"
        env["GCM_INTERACTIVE"] = "never"
        # Never use stored credentials (Windows Credential Manager, macOS keychain, ...):
        # DockLiner runs without a console, so a helper can only fail or hang.
        config = [("credential.helper", "")]
        if token:
            basic = base64.b64encode(f"x-access-token:{token}".encode()).decode()
            config.append(("http.https://github.com/.extraheader", f"AUTHORIZATION: basic {basic}"))
        env["GIT_CONFIG_COUNT"] = str(len(config))
        for i, (key, value) in enumerate(config):
            env[f"GIT_CONFIG_KEY_{i}"] = key
            env[f"GIT_CONFIG_VALUE_{i}"] = value
        return env

    @staticmethod
    def _set_source_path(project, new_path: str) -> None:
        """Point the project at a new source folder and drop the old download snapshot
        if nothing else uses it."""
        from app.models.project import Project
        old_path = project.source_path
        if old_path == new_path:
            return
        db = SessionLocal()
        try:
            row = db.query(Project).filter(Project.id == project.id).first()
            if row:
                row.source_path = new_path
            db.commit()
            project.source_path = new_path
            if old_path:
                in_use = db.query(Project).filter(Project.source_path == old_path).count()
                root = Path(settings.DOWNLOADS_DIR).resolve()
                try:
                    old_resolved = Path(old_path).resolve()
                except OSError:
                    old_resolved = None
                if not in_use and old_resolved and root in old_resolved.parents:
                    for old in db.query(Download).filter(Download.extracted_path == old_path).all():
                        db.delete(old)
                    db.commit()
                    shutil.rmtree(old_path, ignore_errors=True)
        finally:
            db.close()

    @staticmethod
    def git_pull_source(project, token: Optional[str], say: Callable[[str], None]) -> Dict[str, Any]:
        """Keep a shallow git checkout per project; fetch only new commits.

        Returns {"changed": bool, "from": sha, "to": sha}.
        """
        owner, repo = DeployService._parse_github_url(project.github_repo_url)
        if not owner or not repo:
            raise RuntimeError(f"invalid github repo url: {project.github_repo_url}")
        ref = project.branch or project.release_tag or "main"
        # Absolute: git runs with other working folders, so a relative path would land elsewhere.
        gdir = (Path(settings.DOWNLOADS_DIR) / "_git" / f"{project.id}_{owner}_{repo}").resolve()
        envs = [DeployService._git_env(token)]
        if token:
            envs.append(DeployService._git_env(None))  # public repo + rejected/expired token
        env = envs[0]

        def git(*args, cwd=None, timeout=600):
            r = jobs.run(["git", *args], cwd=str(cwd or gdir), env=env, capture_output=True,
                         text=True, encoding="utf-8", errors="replace", timeout=timeout)
            if r.returncode != 0:
                raise RuntimeError((r.stderr or r.stdout).strip().splitlines()[-1] if (r.stderr or r.stdout).strip() else f"git {args[0]} failed")
            return r.stdout.strip()

        def git_network(*args, cwd=None):
            """clone/fetch: if the saved token is rejected, try once more without it."""
            nonlocal env
            try:
                return git(*args, cwd=cwd)
            except RuntimeError as e:
                if len(envs) > 1 and env is envs[0] and any(k in str(e).lower() for k in ("authentication", "401", "403", "could not read username")):
                    say("[PULL] the saved GitHub token was rejected; retrying without it (works for public repos)")
                    env = envs[1]
                    if args[0] == "clone":
                        DeployService._remove_tree(gdir)
                    return git(*args, cwd=cwd)
                raise

        if not (gdir / ".git").exists():
            gdir.parent.mkdir(parents=True, exist_ok=True)
            DeployService._remove_tree(gdir)
            say(f"[PULL] first run: shallow clone of {owner}/{repo}@{ref}")
            try:
                git_network("clone", "--depth", "1", "--branch", ref, "--single-branch",
                            f"https://github.com/{owner}/{repo}.git", str(gdir), cwd=gdir.parent)
            except jobs.Stopped:
                DeployService._remove_tree(gdir)  # half a clone can't be fetched into later
                raise
            new = git("rev-parse", "HEAD")
            old = ""
        else:
            old = git("rev-parse", "HEAD")
            say(f"[PULL] git fetch {ref} (downloads only what changed)")
            try:
                git_network("fetch", "--depth", "1", "--force", "origin", ref)
            except jobs.Stopped:
                for lock in (gdir / ".git").glob("*.lock"):  # would make the next fetch fail
                    lock.unlink(missing_ok=True)
                raise
            with jobs.shield("updating the source files"):
                new = git("rev-parse", "FETCH_HEAD")
                if new != old:
                    git("reset", "--hard", "FETCH_HEAD")
                    git("clean", "-fdxq")
        subject = git("log", "-1", "--format=%s")
        if old and old == new:
            say(f"[PULL] already at the latest commit {new[:7]} ({subject})")
        else:
            say(f"[PULL] {old[:7] or 'new'} -> {new[:7]}: {subject}")
        DeployService._set_source_path(project, str(gdir))
        return {"changed": old != new, "from": old[:7], "to": new[:7]}

    @staticmethod
    def pull_latest(project, token: Optional[str] = None, log: Optional[Callable[[str], None]] = None) -> Dict[str, Any]:
        """Fetch the newest source and sync only the changed files into deploy_path.

        Returns {"changed": bool, "copied": n, "removed": n, ...}. "changed" is
        False when neither the source nor the deployed files changed, so callers
        can skip rebuilding.
        """
        say = log or (lambda _m: None)
        result: Dict[str, Any] = {"changed": False}
        if project.source_type == "github" and project.github_repo_url:
            try:
                result.update(DeployService.git_pull_source(project, token, say))
            except FileNotFoundError:
                say("[PULL] git is not installed; downloading the full archive instead")
                DeployService.refresh_github_source(project, token, say)
            except Exception as e:
                say(f"[PULL] git fetch failed ({e}); downloading the full archive instead")
                DeployService.refresh_github_source(project, token, say)
        elif project.source_type in ("local", "download") and project.source_path:
            src = Path(project.source_path)
            if (src / ".git").exists():
                head = lambda: subprocess.run(["git", "rev-parse", "HEAD"], cwd=str(src), capture_output=True, text=True).stdout.strip()
                before = head()
                say("$ git pull --ff-only")
                r = jobs.run(["git", "pull", "--ff-only"], cwd=str(src), capture_output=True, text=True, timeout=180)
                for line in (r.stdout + r.stderr).splitlines():
                    if line.strip():
                        say(line)
                if r.returncode != 0:
                    raise RuntimeError("git pull failed")
                after = head()
                result.update({"from": before[:7], "to": after[:7]})
            else:
                say("[PULL] source folder is not a git repo; syncing files as they are")
        sync = DeployService._sync_source(project, token) or {}
        DeployService._persist_edited_files(project)
        result.update(sync)
        result["changed"] = bool(result.get("changed") or sync.get("copied") or sync.get("removed"))
        if sync:
            say(f"[SYNC] {sync.get('copied', 0)} file(s) updated, {sync.get('removed', 0)} removed, {sync.get('total', 0)} tracked")
        return result

    @staticmethod
    def _remove_tree(path: Path) -> None:
        """Remove a directory tree on Windows, handling read-only files and retries."""
        if not path.exists():
            return
        # Make everything writable first (Windows blocks deleting read-only files)
        for root, dirs, files in os.walk(str(path)):
            for d in dirs:
                try:
                    os.chmod(os.path.join(root, d), 0o777)
                except Exception:
                    pass
            for f in files:
                try:
                    os.chmod(os.path.join(root, f), 0o777)
                except Exception:
                    pass
        try:
            shutil.rmtree(str(path), ignore_errors=False, onerror=None)
        except Exception:
            shutil.rmtree(str(path), ignore_errors=True)
        # If still present, rename and schedule deletion
        if path.exists():
            stale = path.parent / (path.name + ".stale")
            try:
                os.rename(str(path), str(stale))
                shutil.rmtree(str(stale), ignore_errors=True)
            except Exception:
                pass

    @staticmethod
    def _mirror(src: Path, dst: Path) -> Dict[str, Any]:
        """Copy only changed files from src into dst; delete files that src no
        longer has, but only those a previous sync put there (see MANIFEST_NAME)."""
        dst.mkdir(parents=True, exist_ok=True)
        mpath = dst / MANIFEST_NAME
        try:
            old_files = json.loads(mpath.read_text(encoding="utf-8")).get("files", {})
        except Exception:
            old_files = {}
        new_files: Dict[str, Any] = {}
        copied = removed = 0
        for root, dirs, files in os.walk(str(src)):
            dirs[:] = [d for d in dirs if d not in SKIP_DIRS]
            for name in files:
                sp = Path(root) / name
                rel = sp.relative_to(src).as_posix()
                if rel == MANIFEST_NAME:
                    continue
                try:
                    st = sp.stat()
                except OSError:
                    continue
                dp = dst / rel
                prev = old_files.get(rel)
                if prev and dp.exists() and prev.get("size") == st.st_size:
                    if prev.get("mtime") == st.st_mtime_ns:
                        new_files[rel] = prev
                        continue
                    digest = _sha1(sp)
                    if digest == prev.get("sha1"):
                        new_files[rel] = {"size": st.st_size, "mtime": st.st_mtime_ns, "sha1": digest}
                        continue
                else:
                    digest = _sha1(sp)
                dp.parent.mkdir(parents=True, exist_ok=True)
                if dp.is_dir():
                    DeployService._remove_tree(dp)
                elif dp.exists():
                    try:
                        os.chmod(str(dp), 0o666)
                    except OSError:
                        pass
                shutil.copy2(str(sp), str(dp))
                new_files[rel] = {"size": st.st_size, "mtime": st.st_mtime_ns, "sha1": digest}
                copied += 1
        for rel in old_files:
            if rel in new_files:
                continue
            dp = dst / rel
            if dp.is_file():
                try:
                    dp.unlink()
                    removed += 1
                except OSError:
                    pass
                parent = dp.parent
                while parent != dst and parent.exists():
                    try:
                        parent.rmdir()  # only succeeds when empty
                    except OSError:
                        break
                    parent = parent.parent
        mpath.write_text(json.dumps({"source": str(src), "files": new_files}), encoding="utf-8")
        return {"copied": copied, "removed": removed, "total": len(new_files), "first_sync": not old_files}

    @staticmethod
    def _sync_source(project, token: Optional[str] = None) -> Dict[str, Any]:
        deploy_path = Path(project.deploy_path)

        if project.source_type == "github":
            src = Path(DeployService._ensure_github_source(project, token))
        elif project.source_type == "download" and project.source_path:
            src = Path(project.source_path)
        elif project.source_type == "local" and project.source_path:
            src = Path(project.source_path)
        else:
            # No source to sync; leave deploy_path empty so edited files are the only content.
            deploy_path.mkdir(parents=True, exist_ok=True)
            return {}

        if not src.exists():
            raise RuntimeError(f"source missing: {src}")
        jobs.check()
        with jobs.shield("copying the source files"):  # half a copy would mix two versions
            return DeployService._mirror(src, deploy_path)

    @staticmethod
    def _persist_edited_files(project) -> None:
        deploy_path = Path(project.deploy_path)
        deploy_path.mkdir(parents=True, exist_ok=True)
        if project.env_content:
            _write_if_changed(deploy_path / ".env", str(project.env_content))
        if str(project.command_mode or project.deploy_method or "compose") == "compose" and project.compose_content:
            _write_if_changed(deploy_path / str(project.compose_file or "compose.yml"), str(project.compose_content))
        if str(project.command_mode or project.deploy_method or "compose") == "dockerfile" and project.dockerfile_content:
            _write_if_changed(deploy_path / "Dockerfile", str(project.dockerfile_content))
        if str(project.command_mode or "") == "direct" and project.direct_command:
            _write_if_changed(deploy_path / "run.sh", str(project.direct_command))

    @staticmethod
    def inputs_fingerprint(project) -> str:
        """Fingerprint of everything a deploy is built from: the files a source sync
        put in deploy_path (size + mtime; edits in the file editor change these),
        the edited compose/.env/Dockerfile/run.sh (by content) and the commands.
        Files the running app writes itself (data volumes) are not included."""
        deploy_path = Path(project.deploy_path)
        try:
            tracked = json.loads((deploy_path / MANIFEST_NAME).read_text(encoding="utf-8")).get("files", {})
        except Exception:
            tracked = {}
        compose_file = str(project.compose_file or "compose.yml")
        by_content = {".env", compose_file, "Dockerfile", "run.sh", ".dockerignore"}
        h = hashlib.sha256()
        for rel in sorted(set(tracked) | by_content):
            p = deploy_path / rel
            try:
                if rel in by_content:
                    if not p.is_file():
                        continue
                    h.update(f"{rel}\0{_sha1(p)}\n".encode())
                else:
                    st = p.stat()
                    h.update(f"{rel}\0{st.st_size}\0{st.st_mtime_ns}\n".encode())
            except OSError:
                h.update(f"{rel}\0missing\n".encode())
        h.update(json.dumps([
            str(project.command_mode or project.deploy_method or "compose"), compose_file,
            list(project.build_commands or []), list(project.deploy_commands or []),
            str(project.direct_command or ""), getattr(project, "port", None),
        ], default=str).encode())
        return h.hexdigest()

    @staticmethod
    def _deployed_inputs(project) -> Optional[str]:
        try:
            state = json.loads(_deploy_state_file().read_text(encoding="utf-8"))
            return (state.get(str(project.id)) or {}).get("inputs")
        except Exception:
            return None

    @staticmethod
    def remember_deployed(project) -> None:
        """Call after a deploy that built and started the current files."""
        import datetime
        try:
            fp = DeployService.inputs_fingerprint(project)
            with _DEPLOY_STATE_LOCK:
                path = _deploy_state_file()
                try:
                    state = json.loads(path.read_text(encoding="utf-8"))
                except Exception:
                    state = {}
                state[str(project.id)] = {"inputs": fp, "at": datetime.datetime.utcnow().isoformat() + "Z"}
                path.parent.mkdir(parents=True, exist_ok=True)
                tmp = path.with_suffix(".tmp")
                tmp.write_text(json.dumps(state), encoding="utf-8")
                os.replace(tmp, path)
        except Exception:
            pass

    @staticmethod
    def preview_commands(project, mode: str = "deploy") -> list:
        """Return the shell commands that Quick Deploy (mode='deploy') or Build Image (mode='build') will execute."""
        if mode == "deploy" and project.deploy_commands:
            return list(project.deploy_commands)
        if mode == "build" and project.build_commands:
            return list(project.build_commands)

        deploy_path = Path(project.deploy_path)
        method = str(project.command_mode or project.deploy_method or "compose")
        cmds = []

        # Source sync step
        if project.source_type == "github":
            cmds.append(f"# sync source to {deploy_path}")
        elif project.source_type in ("download", "local") and project.source_path:
            cmds.append(f"cp -r {project.source_path} {deploy_path}")
        else:
            cmds.append(f"# no source configured; deploy_path left empty")

        cmds.append("# write .env")

        # Build step
        if method == "compose":
            compose_file = project.compose_file or "compose.yml"
            cmds.append(f"cd {deploy_path}")
            cmds.append(f"docker compose -f {compose_file} build")
        elif method == "dockerfile":
            cmds.append(f"cd {deploy_path}")
            cmds.append(f"docker build -t {project.name} .")
        elif method == "direct":
            cmds.append(f"cd {deploy_path}")
            cmd = project.direct_command or ""
            cmds.append(f"{cmd}" if cmd.strip() else "# no direct command provided")
        else:
            cmds.append("# unknown command mode")

        if mode == "build":
            return cmds

        # Up/Run step for deploy mode
        if method == "compose":
            compose_file = project.compose_file or "compose.yml"
            cmds.append(f"docker compose -f {compose_file} up -d --build")
        elif method == "dockerfile":
            cmds.append(f"docker run -d --name {project.name} {project.name}")
        return cmds

    @staticmethod
    def _make_logger(project_id: int, op_type: str, op_key: str):
        def _log_line(line: str):
            db = SessionLocal()
            try:
                db.add(OperationLog(project_id=project_id, op_type=op_type, op_key=op_key, status="running", line=line))
                db.commit()
            finally:
                db.close()
        def _log_status(status: str, line: str = ""):
            db = SessionLocal()
            try:
                db.add(OperationLog(project_id=project_id, op_type=op_type, op_key=op_key, status=status, line=line))
                db.commit()
            finally:
                db.close()
        job = jobs.current()
        if job:
            job.log_status, job.op_type, job.op_key = _log_status, op_type, op_key
        return _log_line, _log_status

    @staticmethod
    def _run_with_stream(cmd: list, cwd: str, log_line: Callable[[str], None]) -> int:
        return jobs.stream(cmd, cwd, log_line)

    @staticmethod
    def _tidy(guard, stop: jobs.Stopped) -> None:
        """The user stopped a deploy. Unless that was dealt with where it happened, nothing was replaced yet."""
        if not stop.tidy:
            with jobs.shield("tidying up"):
                if guard:
                    guard.cancel()
            stop.note, stop.tidy = "Nothing was replaced; the app keeps running the version it had.", True

    @staticmethod
    def build_stream(project, op_key: str, token: Optional[str] = None):
        log_line, log_status = DeployService._make_logger(project.id, "build", op_key)
        try:
            log_status("running", "[BUILD] preparing source...")
            from app.services.backup_service import Guard
            Guard(project, log_line).begin()  # keeps the source from before for a later rollback
            try:
                DeployService._sync_source(project, token)
                DeployService._persist_edited_files(project)
            except Exception as e:
                log_status("error", f"[DEBUG] prepare error: {type(e).__name__}: {e}")
                return

            deploy_path = Path(project.deploy_path)
            method = str(project.command_mode or project.deploy_method or "compose")
            DeployService._debug([], f"command_mode={method} compose_file={project.compose_file} deploy_path={deploy_path}")

            if project.build_commands:
                log_status("running", "[BUILD] running custom build commands...")
                for cmd in project.build_commands:
                    cmd = str(cmd).strip()
                    if not cmd or cmd.startswith('#'):
                        continue
                    log_line(f"$ {cmd}")
                    rc = DeployService._run_with_stream(["bash", "-c", cmd], str(deploy_path), log_line)
                    if rc != 0:
                        log_status("error", f"command failed: {cmd}")
                        return
                log_status("success", "[BUILD] done")
                return

            rc = 0
            if method == "direct":
                log_status("running", "[BUILD] running direct command...")
                rc = DeployService._run_with_stream(["bash", "-c", str(project.direct_command or "")], str(deploy_path), log_line)
            elif method == "compose":
                log_status("running", "[BUILD] docker compose build...")
                rc = DeployService._run_with_stream(["docker", "compose", "-f", str(project.compose_file or "compose.yml"), "build"], str(deploy_path), log_line)
            else:
                log_status("running", "[BUILD] docker build...")
                rc = DeployService._run_with_stream(["docker", "build", "-t", project.name, "."], str(deploy_path), log_line)
            if rc != 0:
                log_status("error", "[BUILD] failed")
                return
            log_status("success", "[BUILD] done")
        except jobs.Stopped as stop:
            stop.note = "The app keeps running the version it had."
            raise
        except Exception as e:
            log_status("error", f"[BUILD] unhandled exception: {type(e).__name__}: {e}")

    @staticmethod
    def quick_deploy_stream(project, op_key: str, token: Optional[str] = None):
        log_line, log_status = DeployService._make_logger(project.id, "deploy", op_key)
        guard = None
        try:
            from app.services.backup_service import Guard
            guard = Guard(project, log_line)
            guard.begin()
            log_status("running", "[DEPLOY] preparing source...")
            try:
                DeployService._sync_source(project, token)
                DeployService._persist_edited_files(project)
            except Exception as e:
                log_status("error", f"[DEBUG] prepare error: {type(e).__name__}: {e}")
                return

            problem = DeployService._start_project(project, guard, log_line)
            if problem:
                log_status("error", f"[DEPLOY] {problem}")
                return
            from app.services.project_status_service import ProjectStatusService
            ProjectStatusService.record_deployed(project)
            log_status("success", "[DEPLOY] done")
        except jobs.Stopped as stop:
            DeployService._tidy(guard, stop)
            raise
        except Exception as e:
            log_status("error", f"[DEPLOY] unhandled exception: {type(e).__name__}: {e}")

    @staticmethod
    def _start_project(project, guard, log_line) -> Optional[str]:
        """Build what is needed and start; returns None on success, else what went wrong."""
        method = str(project.command_mode or project.deploy_method or "compose")
        cwd = str(project.deploy_path)
        if project.deploy_commands:
            problem = DeployService._custom(project, guard, log_line, lambda: DeployService._run_commands(
                project.deploy_commands, Path(cwd), log_line, lambda _s, m: log_line(m)))
        elif method == "direct":
            problem = DeployService._custom(project, guard, log_line, lambda: DeployService._run_with_stream(
                ["bash", "-c", str(project.direct_command or "")], cwd, log_line) == 0)
        else:
            if method == "compose" and DeployService._run_with_stream(
                    ["docker", "compose", "-f", str(project.compose_file or "compose.yml"), "build"], cwd, log_line) != 0:
                guard.cancel()
                return "build failed; the previous version is still running"
            problem = DeployService._replace(project, guard, log_line)
        if not problem and (project.deploy_commands or method != "dockerfile"):  # `docker run` reuses the last built image
            DeployService.remember_deployed(project)
        return problem

    @staticmethod
    def _run_commands(cmds, deploy_path: Path, log_line, log_status) -> bool:
        for cmd in cmds or []:
            cmd = str(cmd).strip()
            if not cmd or cmd.startswith('#'):
                continue
            log_line(f"$ {cmd}")
            rc = DeployService._run_with_stream(["bash", "-c", cmd], str(deploy_path), log_line)
            if rc != 0:
                log_status("error", f"command failed: {cmd}")
                return False
        return True

    @staticmethod
    def _is_running(project) -> Optional[bool]:
        """True/False when Docker can tell, None when unknown (custom/direct commands)."""
        method = str(project.command_mode or project.deploy_method or "compose")
        if project.deploy_commands or method == "direct":
            return None
        try:
            if method == "compose":
                r = jobs.run(["docker", "compose", "-f", str(project.compose_file or "compose.yml"), "ps", "-q", "--status", "running"],
                                   cwd=str(project.deploy_path), capture_output=True, text=True, timeout=30)
            else:
                r = subprocess.run(["docker", "ps", "-q", "--filter", f"name=^{project.name}$", "--filter", "status=running"],
                                   capture_output=True, text=True, timeout=30)
            if r.returncode != 0:
                return None
            return bool(r.stdout.strip())
        except Exception:
            return None

    @staticmethod
    def _own_copy(project):
        """A detached, fully loaded copy for use in a background thread. The object
        from the web request belongs to a session that is closed (and expired by its
        commits) once the response is sent."""
        from sqlalchemy import inspect as sa_inspect
        from app.models.project import Project
        pid = sa_inspect(project).identity[0]
        db = SessionLocal()
        try:
            fresh = db.query(Project).filter(Project.id == pid).first()
            if fresh is None:
                raise RuntimeError(f"project {pid} not found")
            db.expunge(fresh)
            return fresh
        finally:
            db.close()

    @staticmethod
    def _swap_container(name: str, cwd: str, log_line) -> tuple:
        """`docker run` again under the same name. The old container is set aside, not removed,
        and its volumes and folders are attached to the new one, so no data is left behind."""
        def docker(*args) -> subprocess.CompletedProcess:
            return subprocess.run(["docker", *args], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=120)
        aside = f"{name}-previous"
        exists = lambda n: docker("container", "inspect", n).returncode == 0
        if exists(aside):  # left by an interrupted deploy
            if exists(name):
                docker("rm", "-f", aside)
            else:
                docker("rename", aside, name)
        had_old = exists(name)
        if had_old:
            log_line(f"$ docker stop {name}")
            docker("stop", name)
            r = docker("rename", name, aside)
            if r.returncode != 0:
                docker("start", name)
                log_line(r.stderr.strip())
                return 1, had_old
        cmd = ["docker", "run", "-d", "--name", name] + (["--volumes-from", aside] if had_old else []) + [name]
        return DeployService._run_with_stream(cmd, cwd, log_line), had_old

    @staticmethod
    def _swap_back(name: str) -> bool:
        for args in (["rm", "-f", name], ["rename", f"{name}-previous", name], ["start", name]):
            r = subprocess.run(["docker", *args], capture_output=True, timeout=120)
            if r.returncode != 0 and args[0] != "rm":
                return False
        return True

    @staticmethod
    def _replace(project, guard, log_line, force: bool = False) -> Optional[str]:
        """Back up the data, start the new containers and watch them. When they fail, the
        previous version is put back. Returns None on success, else what happened."""
        from app.services.backup_service import BackupError, watch
        method = str(project.command_mode or project.deploy_method or "compose")
        cwd = str(project.deploy_path)
        try:
            guard.save_data()
        except (BackupError, OSError) as e:
            guard.cancel()
            return f"backup failed: {e}. Nothing was replaced; the previous version is still in place"
        had_old = stopped = False
        rc = 1
        if method == "compose":
            cmd = ["docker", "compose", "-f", str(project.compose_file or "compose.yml"), "up", "-d", "--remove-orphans"]
            try:
                rc = DeployService._run_with_stream(cmd + (["--force-recreate"] if force else []), cwd, log_line)
            except jobs.Stopped:
                stopped = True
        else:
            jobs.check()
            with jobs.shield("exchanging the container"):
                rc, had_old = DeployService._swap_container(str(project.name), cwd, log_line)
        try:
            reason = "it was stopped" if stopped else "the containers could not be started" if rc != 0 else watch(project, log_line, guard.tolerate)
        except BackupError as e:  # Docker stopped answering: don't guess, change nothing more
            return f"the new version was started, but could not be checked: {e}"
        except jobs.Stopped:
            reason, stopped = "it was stopped", True
        if reason:
            with jobs.shield("putting the previous version back"):
                if stopped and not guard.was_running:
                    guard.halt()
                    text = "No version ran before this one, so the containers it started were stopped."
                else:
                    back = had_old and DeployService._swap_back(str(project.name))
                    text = guard.roll_back(reason, running=back)
            if stopped:
                raise jobs.Stopped(text, tidy=True)
            return f"{reason}. {text}"
        with jobs.shield("finishing"):  # the new version runs: too late to stop
            if had_old:
                subprocess.run(["docker", "rm", "-f", f"{project.name}-previous"], capture_output=True, timeout=120)
            guard.done()
        return None

    @staticmethod
    def _custom(project, guard, log_line, run) -> Optional[str]:
        """Custom commands: DockLiner can't know what they start, so the data is saved first
        but a failure is only reported, not rolled back."""
        from app.services.backup_service import BackupError
        try:
            guard.save_data()
        except (BackupError, OSError) as e:
            guard.cancel()
            return f"backup failed: {e}. Nothing was run"
        saved = f" Data from before is in backup {guard.backup_id}." if guard.backup_id else ""
        try:
            worked = run()
        except jobs.Stopped:
            raise jobs.Stopped("A command was cut short; what it already did stays." + saved, tidy=True)
        if not worked:
            return "a command failed." + (f" Data from before is in backup {guard.backup_id}" if guard.backup_id else "")
        with jobs.shield("finishing"):
            guard.done()
        return None

    @staticmethod
    def update_stream(project, op_key: str, token: Optional[str] = None, force: bool = False, ref: Optional[str] = None, backup: bool = True):
        """One-click update: pull the latest source, rebuild, and recreate the running app.

        The build runs before the old containers are touched, so a failed build
        leaves the current version running. Then the data is backed up, and a new
        version that doesn't stay up is replaced by the previous one.
        """
        project = DeployService._own_copy(project)
        log_line, log_status = DeployService._make_logger(project.id, "update", op_key)
        guard = None
        try:
            from app.services.backup_service import Guard, set_fields
            guard = Guard(project, log_line, backup)
            guard.begin()
            if ref:
                set_fields(project, {"branch": ref})
            log_status("running", "[UPDATE] 1/3 pulling latest source...")
            try:
                pulled = DeployService.pull_latest(project, token, log_line)
            except Exception as e:
                guard.cancel()
                log_status("error", f"[UPDATE] pull failed: {type(e).__name__}: {e}")
                return

            if not force:
                deployed = DeployService._deployed_inputs(project)
                if deployed is None:
                    # Never deployed by this version (or state lost): rebuild once to be sure.
                    changed = True
                    if not pulled.get("changed"):
                        log_line("[UPDATE] no record of the last deploy yet; rebuilding once to be safe")
                else:
                    changed = deployed != DeployService.inputs_fingerprint(project)
                    if changed and not pulled.get("changed"):
                        log_line("[UPDATE] no new commits, but the files or settings differ from the last successful deploy; rebuilding")
                if not changed:
                    running = DeployService._is_running(project)
                    if running is not False:
                        guard.cancel()
                        log_status("success", "[UPDATE] already up to date; nothing changed, so no rebuild or redeploy was needed")
                        return
                    log_line("[UPDATE] no new changes, but the app isn't running; starting it")

            deploy_path = Path(project.deploy_path)
            method = str(project.command_mode or project.deploy_method or "compose")

            if project.build_commands or project.deploy_commands:
                log_status("running", "[UPDATE] 2/3 running build commands...")
                if not DeployService._run_commands(project.build_commands, deploy_path, log_line, lambda _s, m: log_line(m)):
                    guard.cancel()
                    log_status("error", "[UPDATE] a build command failed; the deploy was not started")
                    return
                log_status("running", "[UPDATE] 3/3 running deploy commands...")
                problem = DeployService._custom(project, guard, log_line, lambda: DeployService._run_commands(
                    project.deploy_commands, deploy_path, log_line, lambda _s, m: log_line(m)))
            elif method in ("compose", "dockerfile"):
                build = (["docker", "compose", "-f", str(project.compose_file or "compose.yml"), "build", "--pull"] if method == "compose"
                         else ["docker", "build", "--pull", "-t", project.name, "."])
                log_status("running", f"[UPDATE] 2/3 {'docker compose build' if method == 'compose' else 'docker build'} --pull ...")
                if DeployService._run_with_stream(build, str(deploy_path), log_line) != 0:
                    guard.cancel()
                    log_status("error", "[UPDATE] build failed; the previous version is still running")
                    return
                log_status("running", "[UPDATE] 3/3 replacing the containers...")
                problem = DeployService._replace(project, guard, log_line, force)
            else:
                log_status("running", "[UPDATE] 2/3 running direct command...")
                problem = DeployService._custom(project, guard, log_line, lambda: DeployService._run_with_stream(
                    ["bash", "-c", str(project.direct_command or "")], str(deploy_path), log_line) == 0)
            if problem:
                log_status("error", f"[UPDATE] {problem}")
                return

            from app.services.project_status_service import ProjectStatusService
            ProjectStatusService.record_deployed(project)
            DeployService.remember_deployed(project)
            log_status("success", "[UPDATE] done, running the latest version")
        except jobs.Stopped as stop:
            DeployService._tidy(guard, stop)
            raise
        except Exception as e:
            log_status("error", f"[UPDATE] unhandled exception: {type(e).__name__}: {e}")

    @staticmethod
    def build(project, token: Optional[str] = None) -> list:
        logs = ["[BUILD] preparing source..."]
        try:
            DeployService._sync_source(project, token)
            DeployService._persist_edited_files(project)
        except Exception as e:
            logs.append(f"[DEBUG] prepare error: {type(e).__name__}: {e}")
            raise

        deploy_path = Path(project.deploy_path)
        method = str(project.command_mode or project.deploy_method or "compose")
        DeployService._debug(logs, f"command_mode={method} compose_file={project.compose_file} deploy_path={deploy_path}")

        if method == "direct":
            logs.append("[BUILD] running direct command...")
            rc, out = DockLinerService.run_shell_command(str(deploy_path), str(project.direct_command or ""))
        elif method == "compose":
            logs.append("[BUILD] docker compose build...")
            rc, out = DockLinerService.compose_build(str(deploy_path), project.compose_file)
        else:
            logs.append("[BUILD] docker build...")
            rc, out = DockLinerService.docker_build(str(deploy_path), project.name)
        logs.append(out)
        DeployService._debug(logs, f"build rc={rc}")
        if rc != 0:
            raise RuntimeError("build failed: " + out)
        logs.append("[BUILD] done")
        return logs

    @staticmethod
    def up(project, guard) -> list:
        logs = ["[DEPLOY] starting container..."]
        problem = DeployService._start_project(project, guard, logs.append)
        if problem:
            raise RuntimeError("\n".join(logs) + "\ndeploy failed: " + problem)
        logs.append("[DEPLOY] container started")
        return logs

    @staticmethod
    def quick_deploy(project, token: Optional[str] = None) -> list:
        from app.services.backup_service import Guard
        logs: list = []
        guard = Guard(project, logs.append)
        guard.begin()
        method = str(project.command_mode or project.deploy_method or "compose")
        if project.deploy_commands or method == "direct":  # these build and start in one go
            DeployService._sync_source(project, token)
            DeployService._persist_edited_files(project)
        else:
            try:
                logs += DeployService.build(project, token)
            except Exception:
                guard.cancel()
                raise
        return logs + DeployService.up(project, guard)

    @staticmethod
    def deploy_project(project, token: Optional[str], db) -> Deployment:
        dep = Deployment(project_id=project.id, status="started")
        db.add(dep)
        db.commit()
        db.refresh(dep)
        logs = []
        try:
            logs = DeployService.quick_deploy(project, token)
            from app.services.project_status_service import ProjectStatusService
            ProjectStatusService.record_deployed(project)
            dep.status = "success"
        except Exception as e:
            dep.status = "error"
            logs.append(f"ERROR: {type(e).__name__}: {e}")
        dep.logs = "\n".join(logs)
        db.commit()
        return dep
