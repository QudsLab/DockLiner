<br>
<br>
<div align="center">
<img src="app/static/img/logo_dark.svg" width="35%" alt="DockLiner Banner" />
<br>
<br>
<h1>
<code style="color: #ff7300">DockLiner</code></h1>
</div>
<br>
<br>

A lightweight, self-hosted deployment manager for personal Docker-based projects. DockLiner manages projects from GitHub, local folders, or downloaded archives, and deploys them with Docker Compose or a plain Dockerfile. It runs natively on the host beside aaPanel.

## Core Goals

- **One-click deployments** — Quick Deploy, Build, and Run actions per project.
- **Multiple source types** — GitHub repos, local directories, or downloaded archives.
- **No leftover cache** — Source is mirrored directly into the project deploy path; no `github-cache` or intermediate clone directories.
- **Clear Docker errors** — Actionable messages when Docker is missing, not running, or using the wrong engine context.
- **Pluggable database** — SQLite by default; MySQL or PostgreSQL via env vars.
- **PWA-ready** — Works as an installable web app with a responsive UI.
- **aaPanel friendly** — Runs on a custom port and sits behind an Nginx reverse proxy.

## Technology Stack

| Component | Technology |
|---|---|
| Backend | Python 3.11+ / FastAPI |
| ASGI Server | Uvicorn (with auto-reload in dev) |
| Database | SQLite (default), MySQL, or PostgreSQL (SQLAlchemy + Alembic) |
| Docker Control | Docker CLI via subprocess |
| Frontend | Jinja2 templates + vanilla JS |
| Auth | Cookie-based session |
| Environment | `.env` + python-dotenv |

## Directory Structure

```
/data/
├── dockliner/                  # Application code
│   ├── main.py
│   ├── app/
│   │   ├── core/               # Config, database, security
│   │   ├── models/             # SQLAlchemy models
│   │   ├── routers/            # API + page routes
│   │   ├── services/           # Git, Docker, deploy, file scanning
│   │   ├── templates/          # Jinja2 HTML templates
│   │   └── static/             # CSS, JS, logo
│   ├── alembic/                # Database migrations
│   ├── downloads/              # Imported archive sources
│   ├── projects/               # Live project deploy directories
│   ├── .env
│   ├── requirements.txt
│   └── gunicorn.conf.py
├── dockliner.db                # SQLite database
└── logs/                       # Application logs
```

## Data Model

### Projects Table

| Field | Description |
|---|---|
| `id` | Primary key |
| `name` | Unique project name |
| `source_type` | `github`, `download`, or `local` |
| `source_url` / `source_path` | Origin reference |
| `deploy_path` | Destination directory (`/data/projects/{name}`) |
| `compose_file` | Detected or chosen compose file |
| `dockerfile` | Detected or chosen Dockerfile |
| `env_file` | Detected or chosen `.env` file |
| `port` | Primary project port |
| `status` | Current status (`running` / `stopped` / `error`) |
| `last_deployed` | Last deployment timestamp |
| `env_vars` | Environment variables (JSON) |

### Migrations

- Blank database: tables are created automatically on startup.
- Existing database with schema drift: the app detects new tables/columns and missing tables/columns, generates the SQL, and shows the consequences (data loss for drops) in **Settings → Database**.
- The user can run pending migrations from the UI with a confirmation modal. Backing up the DB first is advised.

## Deployment Flow

1. User creates a project from GitHub, a local directory, or a downloaded archive.
2. Source is copied/mirrored into `deploy_path`.
3. User edits compose, Dockerfile, and `.env` on the Project Setup page; detected files are auto-selected.
4. Project Detail page provides **Quick Deploy**, **Build**, **Run**, **Start**, **Restart**, **Stop**, and **Logs**.
5. Deploy runs `docker compose build` then `docker compose up -d` (or direct `docker build` / `docker run` when no compose is present).

## UI Layout

- **Dashboard** — Project list, Docker engine status, running containers, images, networks, and volumes.
- **Projects** — All projects with status and delete action.
- **Project Detail** — VSCode-like file viewer, multi-step deploy controls, live logs.
- **Project Setup** — Compose / Dockerfile / `.env` detection with auto-selection.
- **Downloads** — Manage imported archives.
- **Settings** — Single-page theme, access tokens, and system info. No sub-pages.
- **Custom modals** — All confirmation/error/info dialogs use the in-app modal system; native `alert` / `confirm` are gone.

## Security

- Runs as a non-root user in the `docker` group.
- GitHub PAT is stored as an access token and used only for repo cloning.
- Docker socket access is limited to the `docker` group.
- No secrets rendered in the UI.

## aaPanel Integration

- aaPanel handles sites, domains, and SSL.
- DockLiner runs on a separate port (default `8080`).
- Point an aaPanel reverse-proxy site to `http://127.0.0.1:8080`.

## One-run setup (recommended)

Install DockLiner on Linux/macOS, Windows, or Windows Command Prompt with the included scripts. The logo is in `app/static/img/logo_dark.svg`.

### Linux / macOS / WSL

```bash
curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/setup.sh -o setup.sh && bash setup.sh
```

### Windows PowerShell

```powershell
irm https://raw.githubusercontent.com/QudsLab/DockLiner/main/setup.ps1 | iex
```

### Windows Command Prompt

```batch
curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/setup.bat -o setup.bat && setup.bat
```

After setup the web UI is available at the `DOCKLINER_PORT` from `.env` (default **50021**). Default user: `root` / `qwer.1234`.

If a first install fails, it is removed again and the path of a log file is printed. Running setup over an existing install upgrades it, with the backup described under [Upgrade](#upgrade). Need to remove it? See [Uninstall](#uninstall).

## Manual setup

1. Clone the repository to `/data/dockliner/` or `/opt/dockliner`.
2. Copy `.env.example` to `.env` and set `SECRET_KEY`.

### Database configuration

DockLiner uses SQLAlchemy; set one of the following in `.env`:

| Variable | Default | Description |
|---|---|---|
| `DOCKLINER_DATABASE_URL` | — | Direct SQLAlchemy URL; overrides everything else. |
| `DOCKLINER_DB_TYPE` | `sqlite` | `sqlite`, `mysql`, or `postgres`. |
| `DOCKLINER_DB_DRIVER` | `pymysql` / `psycopg2` | SQLAlchemy driver hint. |
| `DOCKLINER_DB_HOST` | `localhost` | Remote host. |
| `DOCKLINER_DB_PORT` | — | Default 3306 for MySQL, 5432 for Postgres. |
| `DOCKLINER_DB_USER` | — | Database user. |
| `DOCKLINER_DB_PASSWORD` | — | Database password. |
| `DOCKLINER_DB_NAME` | `dockliner` | Database/schema name. |
| `DOCKLINER_DB_PATH` | `./dockliner.db` | SQLite file path. |

Examples:

```bash
# SQLite (default)
DOCKLINER_DB_TYPE=sqlite
DOCKLINER_DB_PATH=./dockliner.db

# MySQL
DOCKLINER_DB_TYPE=mysql
DOCKLINER_DB_HOST=localhost
DOCKLINER_DB_USER=dockliner
DOCKLINER_DB_PASSWORD=secret
DOCKLINER_DB_NAME=dockliner

# PostgreSQL via direct URL
DOCKLINER_DATABASE_URL=postgresql+psycopg2://dockliner:secret@localhost/dockliner
```

3. Install dependencies: `pip install -r requirements.txt`.
4. Run: `python3 main.py` (or use `setup.sh` to create a systemd service).
5. Open `http://localhost:8080` and log in.

## Upgrade

Upgrade an existing install in place, without uninstalling. `.env`, the database, `projects/`, `downloads/` and `logs/` are kept. Each run first saves the current files (your own edits included), `.env` and the SQLite database to `backups/upgrade_<time>/`, then installs the new version and tests it. If anything fails, the previous version is put back with the current data, and the script prints the path of a log file with the reason (`logs/upgrade_<time>.log`). The database from before the upgrade is only restored when the previous version doesn't start without it. MySQL and PostgreSQL databases are not backed up by the script; back them up yourself first.

### Linux / macOS / WSL

```bash
curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/upgrade.sh -o upgrade.sh && sudo bash upgrade.sh
```

### Windows PowerShell (as Administrator)

```powershell
irm https://raw.githubusercontent.com/QudsLab/DockLiner/main/upgrade.ps1 -OutFile upgrade.ps1; powershell -ExecutionPolicy Bypass -File upgrade.ps1
```

| Linux / macOS | Windows | Effect |
|---|---|---|
| `--check` | `-Check` | Show what would change, then exit |
| `--dir PATH` | `-Dir PATH` | Use a custom install directory |

Once upgraded, later updates can also be installed from **Settings → Check & update**. If the new version doesn't answer within 90 seconds, DockLiner goes back to the previous one and shows the log file's path.


## Backups and rollback

- **Before a deploy** DockLiner saves the project folder and its Docker volumes. The app is paused while they are copied, so databases are saved at one moment. If the backup fails, nothing is replaced.
- **After a deploy** the containers are watched. If they crash, keep restarting or turn unhealthy, the previous version is started again with the current data. Only when it doesn't run with that data is the data from before the deploy restored too; the replaced state is saved as a backup of its own.
- **Restore, back up now, or switch automatic backups off** on the project page under **Backups**. Only the newest automatic backup is kept; the ones you make by hand stay until you delete them.
- **Edited and deleted files** keep a copy, up to 500 MB each, under **Changed and deleted files**.
- **Deleted projects** are backed up first and can be brought back from the Projects page.

Not covered: folders outside the project folder and volumes on other storage drivers (the backup lists them), databases on other servers, data an app writes inside its container instead of a volume, and a version that breaks only after it ran well for a while. Custom deploy commands are backed up but not rolled back by themselves. Backups are on the same server, so copy the `backups/` folder elsewhere to survive a lost disk. They contain `.env` files and app data.

In `.env`: `DOCKLINER_BACKUP_KEEP` (default 1) and `DOCKLINER_BACKUP_DIR` (default `backups/`, for example another disk).

## Stopping work, logs and the resource monitor

- **Stop:** everything that runs (build, deploy, backup, restore, restart, download, upgrade) is listed in the corner of every page with a **Stop** button, which asks first. A stopped build leaves the running app alone; a deploy stopped while it replaces the app puts the previous version back. Steps that would damage data when cut short, such as the second half of a restore, finish first.
- **Logs:** the Logs page has the logs of all builds and deploys, the containers, DockLiner itself, errors, user activity and notifications, with search.
- **Resource monitor:** the Dashboard shows CPU, memory, disk and network of the server and of each container, live and for up to one month. **Monitor** adds every core, load, swap, the growth of each disk, processes (live and by period, with a way to end one), whether each app answers, and the open ports. Numbers are kept as small integers in their own `mon_*` tables: in `logs/metrics.db`, or in MySQL once DockLiner uses it.
- **Alerts:** logs over 1 GB, a full disk or memory, an app that does not answer, a crashed container, many wrong passwords. Limits are set on the Alerts page. A phone or browser gets them as notifications after "Turn on notifications" there (needs HTTPS; on iPhone, add DockLiner to the Home Screen first).
- **Containers and images:** containers of your projects are shown first; those of other people are under Others. Any image can be downloaded, and its files, settings and layers can be read without starting it.
- **Files:** the administrator can browse and edit all files of the server in the panel. Deleted files go to a trash. MCP keys have no access to this.
- **Move to MySQL:** Settings, Database copies everything to a MySQL database and restarts with it. The local file is not changed. To go back with the newest data: `python3 -m app.cli use-local-db`; if the MySQL server is gone, add `--old` to use the local file as it was before the move. A copy at any time: `python3 -m app.cli backup-db FILE`.

## Remote access (MCP)

An AI client such as Claude Code can manage the server through `https://<your-dockliner>/mcp`, without SSH: read status and logs, control every container on the server, edit project files, add any repository your saved GitHub token can read, deploy any branch, tag or commit (or a pasted compose file), test the running app over HTTP, and upgrade DockLiner. GitHub tokens stay inside DockLiner; the MCP tools never return them.

1. Serve DockLiner over HTTPS. The proxy must run on the same machine and send `Host`, `X-Forwarded-Proto` and `X-Forwarded-For`:

   ```nginx
   location / {
       proxy_pass http://127.0.0.1:50021;
       proxy_set_header Host $host;
       proxy_set_header X-Forwarded-Proto $scheme;
       proxy_set_header X-Forwarded-For $remote_addr;
       proxy_read_timeout 600s;
       proxy_buffering off;
   }
   ```

2. Change the default password in **Settings → Password**. Keys can't be created before that.
3. Create a key in **Settings → Remote access (MCP)** and run the command it shows on your own computer.

The endpoint is off until a key exists. Keys expire, can be revoked at any time, and carry only the permissions you tick. **Deploy** and **Docker** run code on the server, so guard such a key like SSH access. Every change made through a key is in the audit log.

## Uninstall

Run the matching uninstall script for your OS. It stops/removes the service, deletes the install directory, then deletes the uninstall script itself. A live database (`db/` when `DOCKLINER_DB_TYPE` is not `sqlite`) is preserved by default.

### Linux / macOS / WSL

```bash
curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/uninstall.sh -o uninstall.sh && bash uninstall.sh
```

### Windows PowerShell

```powershell
irm https://raw.githubusercontent.com/QudsLab/DockLiner/main/uninstall.ps1 | iex
```

### Windows Command Prompt

```batch
curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/uninstall.bat -o uninstall.bat && uninstall.bat
```

## Status

- **Dashboard** redesign proposal pending approval (`doc/0004.md`).
- **Docker error diagnosis** and daemon status caching implemented.
- **Settings** flattened to a single page.
- **Pluggable database** (SQLite / MySQL / PostgreSQL) configured via `app/core/config.py`.
- **Last Updated**: July 2026
