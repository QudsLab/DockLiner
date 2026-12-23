"""Deploy, crash, roll back and restore a small app with the real Docker.

Run from a throwaway copy of the repository (it creates projects/ and a database there):
    python tests/real_docker.py
"""
import os
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path

sys.path.insert(0, os.getcwd())
import app.main  # noqa: E402,F401  (creates the database)
from app.core.db import SessionLocal  # noqa: E402
from app.models.project import OperationLog, Project  # noqa: E402
from app.services import backup_service as B, jobs, mcp_tools  # noqa: E402
from app.routers import api  # noqa: E402
from app.services.deploy_service import DeployService, claim_project, release_project, run_claimed  # noqa: E402
from app.services.dockliner_service import DockLinerService  # noqa: E402
from app.services.project_status_service import ProjectStatusService  # noqa: E402

B.WATCH_LIMIT = 25
failed = []


def ok(name, cond, info=""):
    print(("ok   " if cond else "FAIL ") + name, flush=True)
    if not cond:
        failed.append(name)
        print(info, flush=True)


def sh(*cmd):
    r = subprocess.run(cmd, capture_output=True, text=True)
    return (r.stdout + r.stderr).strip()


def run(fn, project, *args, **kw):
    key = uuid.uuid4().hex[:8]
    fn(project, key, *args, **kw)
    db = SessionLocal()
    rows = db.query(OperationLog).filter(OperationLog.op_key == key).order_by(OperationLog.id).all()
    db.close()
    return rows[-1].status, "\n".join(r.line or "" for r in rows)


def wait(key):
    end = time.monotonic() + 180
    while True:
        db = SessionLocal()
        rows = db.query(OperationLog).filter(OperationLog.op_key == key).order_by(OperationLog.id).all()
        db.close()
        if (rows and rows[-1].status != "running" and not is_claimed()) or time.monotonic() > end:
            return rows[-1].status if rows else "none", "\n".join(r.line or "" for r in rows)
        time.sleep(1)


def is_claimed():
    if claim_project(p.id, "A test"):
        return True
    release_project(p.id)
    return False


def saved(column):
    db = SessionLocal()
    try:
        return getattr(db.get(Project, p.id), column)
    finally:
        db.close()


NAME = "rd" + uuid.uuid4().hex[:6]
SRC = Path("src-" + NAME)
SRC.mkdir()
START = "sleep 1; trap 'exit 0' TERM; while :; do sleep 1; done"
COMPOSE = """services:
  web:
    build: .
    restart: unless-stopped
    env_file: .env
    volumes: ["db:/data", "./files:/files", "/anon"]
volumes:
  db:
"""


def source(version, script):
    (SRC / "Dockerfile").write_text("FROM alpine:3.20\nRUN mkdir -p /data /anon && echo image > /data/from-image\nCOPY run.sh version /\nCMD [\"sh\", \"/run.sh\"]\n")
    (SRC / "run.sh").write_text(script + "\n", newline="\n")
    (SRC / "version").write_text(version, newline="\n")
    (SRC / "docker-compose.yml").write_text(COMPOSE)


def cid():
    return sh("docker", "ps", "-q", "--filter", f"label=com.docker.compose.project={NAME}")


def inside(cmd):
    return sh("docker", "exec", cid(), "sh", "-c", cmd)


db = SessionLocal()
p = Project(name=NAME, deploy_path=f"projects/{NAME}", source_type="local", source_path=str(SRC.resolve()),
            compose_file="docker-compose.yml", env_content="A=1\n", branch="v1")
db.add(p)
db.commit()
db.refresh(p)
db.expunge(p)
try:
    source("1", START)
    s, log = run(DeployService.update_stream, p, None, True)
    ok("first deploy", s == "success", log)
    ok("deploy time is saved", saved("last_deployed"))
    db.query(Project).filter(Project.id == p.id).update({"last_deployed": None, "status": "idle"})
    db.commit()
    listed = lambda name: next(x for x in mcp_tools.list_projects(db, None) if x["name"] == name)
    ok("older deploys take the time from the log", listed(NAME)["last_deployed"], listed(NAME))
    ok("the project list shows the real status", listed(NAME)["status"] == "running", listed(NAME))
    ok("no change since the deploy", not ProjectStatusService.files_changed_since_deploy(p))
    s, log = run(DockLinerService.compose_up_stream, p, p.compose_file, down_first=True)
    ok("restart ends with success", s == "success", log)

    # as the pages start it: the request's session is closed while the thread still runs
    for start, what in ((api.build_stream, "build"), (api.deploy_stream, "deploy")):
        web = SessionLocal()
        key = start(p.id, db=web, user="test")["op_key"]
        web.commit()  # expires the project, as writing an audit log entry does
        web.close()
        s, log = wait(key)
        ok(f"{what} from the page", s == "success", log)
    # a database folder as postgres makes it: other owner, private mode; also a link, an empty folder and an odd name
    inside("mkdir -p /data/pg/empty '/data/pg/a b'; echo users > /data/pg/table; ln -s table /data/pg/link; rm /data/from-image;"
           "chown -R 999:998 /data; chmod 700 /data/pg; chmod 1777 /data; chmod 640 /data/pg/table; echo up > /files/upload; echo hidden > /anon/x")
    LIST = "cd /data; find . | sort | tr '\\n' '\\0' | xargs -0 stat -c '%n %u:%g %a %F'; cat pg/table"
    before = inside(LIST)
    ok("test data is there", "./pg/table 999:998 640" in before and ". 999:998 1777" in before and "a b" in before, before)

    source("2", START)
    s, log = run(DeployService.update_stream, p, None, True)
    ok("second deploy with backup", s == "success" and "saved" in log, log)
    ok("version 2", inside("cat /version") == "2")
    ok("data kept by a deploy", inside(LIST) == before and inside("cat /anon/x /files/upload") == "hidden\nup", inside(LIST))

    def stopped(until, fn, *args):
        """Run fn as a job and stop it once a line with `until` is in its log."""
        key = uuid.uuid4().hex[:8]
        claim_project(p.id, "A test")
        threading.Thread(target=run_claimed, args=(p.id, fn, p, key, *args), daemon=True).start()
        end = time.monotonic() + 90
        while time.monotonic() < end:
            s2 = SessionLocal()
            lines = [r.line or "" for r in s2.query(OperationLog).filter(OperationLog.op_key == key)]
            s2.close()
            if any(until in x for x in lines):
                break
            time.sleep(0.2)
        time.sleep(1)
        begun = time.monotonic()
        jobs.find(key).stop("the test")
        return (*wait(key), time.monotonic() - begun)

    source("9", START)
    (SRC / "Dockerfile").write_text((SRC / "Dockerfile").read_text() + "RUN echo slow-step && sleep 300\n")
    s, log, took = stopped("sleep 300", DeployService.update_stream, None, True)
    ok("a build can be stopped", s == "stopped" and took < 30, f"{took}s\n{log}")
    ok("the app runs on after a stopped build", inside("cat /version") == "2" and inside(LIST) == before)
    source("9", START)
    s, log, took = stopped("watching the containers", DeployService.update_stream, None, True)
    ok("a deploy stopped while replacing goes back", s == "stopped" and inside("cat /version") == "2", f"{took}s\n{log}")
    ok("data after a stopped deploy", inside(LIST) == before and inside("cat /anon/x") == "hidden", inside(LIST))
    inside("dd if=/dev/zero of=/data/big bs=1M count=600 2>/dev/null")
    made = len(B.list_backups(p.id))
    s, log, took = stopped("saving the project folder", B.operation, "backup", "stopped")
    ok("a backup can be stopped", s == "stopped" and len(B.list_backups(p.id)) == made, f"{took}s\n{log}")
    ok("the app is not left paused", not sh("docker", "ps", "-q", "--filter", "status=paused", "--filter", f"name={NAME}"))
    inside("rm /data/big")

    source("3", "echo boom; exit 1")
    s, log = run(DeployService.update_stream, p, None, True)
    ok("crash is rolled back", s == "error" and "Rolled back" in log and inside("cat /version") == "2", log)
    ok("data after the rollback", inside(LIST) == before and inside("cat /anon/x") == "hidden", inside(LIST))

    # version 4 changes the data so that version 2 can't run any more
    source("2b", "[ -e /data/new ] && exit 1; " + START)
    s, log = run(DeployService.update_stream, p, None, True)
    ok("strict version", s == "success", log)
    source("4", "touch /data/new; exit 1")
    s, log = run(DeployService.update_stream, p, None, True)
    ok("data is rolled back when needed", s == "error" and "and its data" in log and inside("cat /version") == "2b", log)
    ok("volume is identical, owners and modes too", inside(LIST) == before, inside(LIST) + "\n---\n" + before)
    ok("unnamed volume is back", inside("cat /anon/x") == "hidden")

    s, log = run(B.operation, p, "backup", "test")
    ok("manual backup", s == "success", log)
    backup = B.list_backups(p.id)[0]["id"]
    inside("rm -rf /data/pg; echo junk > /data/junk; rm /files/upload")
    s, log = run(B.operation, p, "restore", backup)
    ok("restore", s == "success", log)
    ok("restored volume is identical", inside(LIST) == before, inside(LIST))
    ok("restored folder", inside("cat /files/upload") == "up")

    ok("nothing left paused", not sh("docker", "ps", "-q", "--filter", "status=paused"))
    ok("no helper containers", not sh("docker", "ps", "-a", "-q", "--filter", "label=dockliner.helper=1"))

    fresh = Project(name=NAME + "-new", deploy_path=f"projects/{NAME}-new", source_type="local", source_path=str(SRC.resolve()))
    db.add(fresh)
    db.commit()
    db.refresh(fresh)
    db.expunge(fresh)
    s, log = run(mcp_tools._first_deploy, fresh, None, None, False)
    ok("created without a deploy is not built", s == "success" and listed(NAME + "-new")["build_status"] == "not_built"
       and not listed(NAME + "-new")["last_deployed"], log)

    # one Dockerfile, no compose file: the volume the image declares must follow the new container
    single = Project(name=NAME + "-one", deploy_path=f"projects/{NAME}-one", source_type="local", source_path=str(SRC.resolve()),
                     command_mode="dockerfile", branch="v1")
    db.add(single)
    db.commit()
    db.refresh(single)
    db.expunge(single)
    source("1", START)
    (SRC / "Dockerfile").write_text((SRC / "Dockerfile").read_text() + "VOLUME /data\n")
    s, log = run(DeployService.update_stream, single, None, True)
    ok("single container", s == "success", log)
    one = lambda c: sh("docker", "exec", NAME + "-one", "sh", "-c", c)
    one("echo mine > /data/mine")
    (SRC / "version").write_text("2")
    s, log = run(DeployService.update_stream, single, None, True)
    ok("single container keeps its volume", s == "success" and one("cat /version /data/mine") == "2mine", log + one("cat /version /data/mine"))
    (SRC / "run.sh").write_text("exit 1\n")
    s, log = run(DeployService.update_stream, single, None, True)
    ok("single container is rolled back", s == "error" and one("cat /version /data/mine") == "2mine", log)
finally:
    ids = sh("docker", "ps", "-a", "-q", "--filter", f"name={NAME}").split()
    if ids:
        sh("docker", "rm", "-f", "-v", *ids)
    for v in sh("docker", "volume", "ls", "-q", "--filter", f"label=com.docker.compose.project={NAME}").split():
        sh("docker", "volume", "rm", v)
print("FAILED: " + ", ".join(failed) if failed else "all passed")
sys.stdout.flush()
os._exit(bool(failed))
