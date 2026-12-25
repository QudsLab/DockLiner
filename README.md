<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="app/static/img/logo_dark.svg">
  <img src="app/static/img/logo_light.svg" width="150" alt="">
</picture>

# DockLiner

### Deploy, watch and roll back your Docker apps from one page

Point it at a GitHub repository, a folder or a compose file. DockLiner builds it, runs it,<br>
backs it up first, and puts the old version back when the new one doesn't stay up.

[![Tests](https://img.shields.io/github/actions/workflow/status/QudsLab/DockLiner/program.yml?label=tests&style=flat-square)](https://github.com/QudsLab/DockLiner/actions/workflows/program.yml)
[![Release](https://img.shields.io/github/v/release/QudsLab/DockLiner?style=flat-square&color=f97316)](https://github.com/QudsLab/DockLiner/releases/latest)
![Rust](https://img.shields.io/badge/server-Rust-f97316?style=flat-square)
![Systems](https://img.shields.io/badge/runs_on-Linux_x86__64_%7C_arm64_%7C_Windows-334155?style=flat-square)
![MCP](https://img.shields.io/badge/MCP-ready-2563eb?style=flat-square)

**[Install](#install)** · **[Features](#what-you-get)** · **[Use it from an AI](#remote-access-mcp)** · **[Backups](#backups-and-rollback)** · **[Example](#example-your-first-app-in-two-minutes)**

<img src="docs/images/dashboard.png" alt="The dashboard: processor, memory, network, disk activity, disk space and load of the last six hours">

</div>

## Install

You need Docker and Python 3.8 or newer. On Linux or WSL:

```bash
curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/setup.sh -o setup.sh && bash setup.sh
```

Then open `http://<your-server>:50021`, log in as `root` with `qwer.1234`, and **change the password right away** in Settings: this one is public.

<details>
<summary><b>Windows</b></summary>

PowerShell, as Administrator:

```powershell
irm https://raw.githubusercontent.com/QudsLab/DockLiner/main/setup.ps1 | iex
```

Command Prompt:

```batch
curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/setup.bat -o setup.bat && setup.bat
```

</details>

<details>
<summary><b>By hand, or from the source</b></summary>

```bash
git clone https://github.com/QudsLab/DockLiner.git && cd DockLiner && python3 main.py
```

`main.py` fetches the ready program for your computer and checks its SHA-256. There are ready ones for Linux (x86_64, arm64) and Windows (x86_64). For anything else, macOS included, or to use your own changes: install Rust and run `cargo build --release` first.

</details>

If an install fails, it is removed again and you get the path of a log file. Running setup over an existing install upgrades it.

## What you get

### Find out what slowed the server down

Something was slow at three in the afternoon? Click that moment. **Timeline** shows which programs, containers and requests were using the server, with the command and the user behind each.

<img src="docs/images/timeline.png" alt="Timeline: a click on a CPU peak shows ffmpeg in the container analytics-api-1 using 79 percent">

### Deploy without holding your breath

Before a deploy, the folder and the Docker volumes are saved. After it, the containers are watched. If they crash or turn unhealthy, the version before is started again. Every build can be stopped halfway, and every log stays readable.

<img src="docs/images/project.png" alt="A project page during a deploy, with the live log and a Stop button">

### See who is knocking

**Requests** reads the logs your apps and web servers write anyway, and tells visitors from bots: who floods you, who guesses passwords, who looks for `/.env`.

<img src="docs/images/requests.png" alt="Requests: two attackers among the visitors of the last 24 hours">

### Let your AI do the work

DockLiner has an MCP endpoint. Give Claude Code or another client a key and ask in plain words:

> *Deploy the branch `new-checkout` of my shop, check that it answers, and roll it back if it doesn't.*

You choose what a key may do and how long it lives. Your GitHub token stays on the server. [How to set it up](#remote-access-mcp)

### In your pocket

Add it to the home screen and get a notification when an app stops answering, a disk fills up or a bot attacks.

<div align="center"><img src="docs/images/phone.png" width="820" alt="Dashboard, Timeline and Projects on a phone"></div>

### And the rest

| | |
|---|---|
| **Any source** | GitHub repositories (private ones too), a folder on the server, or a downloaded archive. Compose or a plain Dockerfile. |
| **Monitor** | Every core, disk and process, live or up to a month back. End a process after giving your password. |
| **All containers** | Your projects first, everything else on the server under Others. Logs, stop, restart, inspect. |
| **Images** | Read the files and layers of an image without starting it, or download it. |
| **Files** | Browse and edit files in the browser. What you delete goes to a trash. |
| **Your database** | SQLite with nothing to set up, or move everything to MySQL with one button, and back. |
| **Small** | One program of 15 MB that needs about 20 MB of memory. |
| **Upgrades itself** | One button. If the new version doesn't answer, the old one comes back. |

<img src="docs/images/monitor.png" alt="Monitor: cores, processes, disks and open ports">

<sub>All pictures but the first show made-up sample data.</sub>

---

# Guide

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
- **Resource monitor:** the Dashboard shows CPU, memory, disk and network of the server and of each container, live and for up to one month. **Monitor** adds every core, load, swap, the growth of each disk, processes (live and by period; ending one asks for your password), whether each app answers, and the open ports. Numbers are kept as small integers in `mon_*` tables, a new one each week, for 31 days: in `logs/metrics.db`, or in MySQL once DockLiner uses it.
- **Timeline:** CPU, memory, storage, disk and network over time. Go to any moment to see which programs, containers and requests used the server then, with their command, user and container. The busiest programs of every minute are recorded.
- **Requests:** counts the requests to DockLiner and to the apps, from the logs of the containers and of nginx, Apache or Caddy on the server (other files: `DOCKLINER_ACCESS_LOGS`, separated by commas). Shows who floods the server, guesses passwords or looks for weak spots, and raises an alert.
- **Alerts:** logs over 1 GB, a full disk or memory, an app that does not answer, a crashed container, many wrong passwords, an attack by a bot. Limits are set on the Alerts page. A phone or browser gets them as notifications after "Turn on notifications" there (needs HTTPS; on iPhone, add DockLiner to the Home Screen first).
- **Containers and images:** containers of your projects are shown first; those of other people are under Others. Any image can be downloaded, and its files, settings and layers can be read without starting it.
- **Files:** the administrator can browse and edit all files of the server in the panel. Deleted files go to a trash. MCP keys have no access to this.
- **Move to MySQL:** Settings, Database copies everything to a MySQL database and restarts with it. The local file is not changed. To go back with the newest data: `python3 main.py use-local-db`; if the MySQL server is gone, add `--old` to use the local file as it was before the move. A copy at any time: `python3 main.py backup-db FILE`.

## Database

Nothing to do for SQLite. For MySQL open **Settings, Database**: fill in the login (it is kept in `.env`, blurred, and shown only after your password), let DockLiner create the database if it is not there yet, and press *Move the data to MySQL*. The same values by hand in `.env`:

| Variable | Default | Description |
|---|---|---|
| `DOCKLINER_DB_MODE` | `auto` | `live` uses the `DB_LIVE_*` values, `test` the `DB_TEST_*` ones; `auto` is live when any `DB_LIVE_*` is set. |
| `DOCKLINER_DB_TYPE` | `sqlite` | `sqlite` or `mysql`. |
| `DOCKLINER_DB_LIVE_HOST`, `_PORT` | `127.0.0.1`, `3306` | The server. |
| `DOCKLINER_DB_LIVE_USER`, `_PASSWORD`, `_NAME` | — | The login and the database. |

PostgreSQL is no longer supported since version 1.0.

## Upgrade

Upgrade an existing install in place, without uninstalling. `.env`, the database, `projects/`, `downloads/` and `logs/` are kept. Each run first saves the current files (your own edits included), `.env` and the SQLite database to `backups/upgrade_<time>/`, then installs the new version and tests it. If anything fails, the previous version is put back with the current data, and the script prints the path of a log file with the reason (`logs/upgrade_<time>.log`). The database from before the upgrade is only restored when the previous version doesn't start without it. A MySQL database is not backed up by the script; back it up yourself first.

### Linux / WSL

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

## Behind a domain

DockLiner listens on port `50021` (`DOCKLINER_PORT` in `.env`). Put nginx, Caddy or an aaPanel reverse proxy in front of `http://127.0.0.1:50021` for HTTPS, with the headers shown under [Remote access](#remote-access-mcp), and close the port itself in the firewall.

## Security

- **Whoever can log in controls the server.** The service runs as root and controls Docker, so use a strong password and HTTPS.
- `.env` and the database login are blurred, and open only with your password. So does ending a process.
- The key that signs the logins is made on your server at the first start.
- 5 tries to log in per minute and address. What users and keys do is written to a log.

More in [SECURITY.md](SECURITY.md).

## How it is built

| Component | Technology |
|---|---|
| Server | Rust, one program without dependencies (axum, minijinja, rusqlite, mysql) |
| Start, setup and upgrade scripts | Python 3.8+, standard library only |
| Database | SQLite (default) or MySQL / MariaDB |
| Docker control | The `docker` command |
| Frontend | HTML templates + plain JavaScript |

`main.py` fetches the program named in `bin.json` for this computer (Linux x86_64 and arm64, Windows x86_64) once, checks its SHA-256 and starts it. On another system, or to change the code: install Rust, run `cargo build --release`, and `main.py` uses that one.

The parts and how they fit together are in [ARCHITECTURE.md](ARCHITECTURE.md).

## Uninstall

Run the matching uninstall script for your OS. It stops/removes the service, deletes the install directory, then deletes the uninstall script itself. A live database (`db/` when `DOCKLINER_DB_TYPE` is not `sqlite`) is preserved by default.

### Linux / WSL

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

## Example: your first app in two minutes

**1. Make a folder with a compose file** on the server, in your home folder:

```bash
mkdir -p ~/hello-dockliner && cat > ~/hello-dockliner/docker-compose.yml <<'EOF'
services:
  web:
    image: nginx:alpine
    ports: ["8090:80"]
    volumes: [site:/usr/share/nginx/html]
    restart: unless-stopped
volumes:
  site:
EOF
```

**2. Add it.** In DockLiner: **Add project → Local directory**, click `hello-dockliner`, then **Containerize**.

**3. Run it.** Press **Quick Deploy** and watch the log. Your app is at `http://<your-server>:8090`.

**4. Change it.** Open **Editor**, change the port to `8091:80`, save, and press **Quick Deploy** again. This time the project is saved first: the backup is on the project page, with a button to restore it.

### The same with a GitHub repository

1. **Settings → Access Tokens**: add a GitHub token that may read the repository.
2. **Add project → Clone from GitHub**: choose the token, the repository and a branch or release.
3. Check the detected compose file or Dockerfile, then deploy. For the next version press **Pull & Rebuild**.

### The same by asking an AI

Connect it once ([Remote access](#remote-access-mcp)), then for example:

```text
Add my repository shop to DockLiner, deploy the branch main and tell me if it answers.
Which container used the most memory? Show me its last 50 log lines.
The blog is broken since the last deploy. Read the log, then roll it back.
```

---

<div align="center">

**Does DockLiner save you an evening?** A star helps others find it.

[Report a bug](https://github.com/QudsLab/DockLiner/issues) · [Suggest something](https://github.com/QudsLab/DockLiner/issues) · [Releases](https://github.com/QudsLab/DockLiner/releases)

</div>
