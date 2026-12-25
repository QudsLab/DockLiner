# How DockLiner is built

One program in Rust serves the pages, the API and the MCP endpoint, and runs `docker` and `git`-like downloads itself. Python (standard library) only starts it and carries out setup and upgrades.

```
browser, MCP client
   -> main.rs, web.rs      axum; every request becomes a call of  fn(&Req) -> Answer
   -> pages.rs             templates (minijinja)
   -> misc.rs, projects.rs, server.rs, mcp.rs   the API
   -> docker.rs, backup.rs, github.rs, files.rs ...   the work
   -> db.rs                SQLite or MySQL
```

| File | Holds |
|---|---|
| `web.rs` | Requests, answers, who may do what, security headers |
| `auth.rs` | Passwords, sessions, asking for the password again (`confirm`) |
| `db.rs`, `schema.json` | The database, its tables, changes between versions |
| `dbmove.rs` | Copying everything between SQLite and MySQL |
| `store.rs` | Monitoring numbers: `mon_<kind>_w<week>`, one table a week, dropped after 31 days |
| `monitor.rs`, `timeline.rs` | Measuring the server, containers and processes; looking back at a moment |
| `visits.rs` | Counting requests from logs and judging who is a bot |
| `alerts.rs`, `push.rs` | Alerts and notifications to phones |
| `jobs.rs`, `oplog.rs` | Work that can be stopped; its output, packed into one row a day later |
| `backup.rs`, `projects.rs` | Deploys, backups, going back |
| `upgrade.rs` | Restart and upgrade, through `scripts/` |

## Upgrades

`main.py` starts the program that `bin.json` names. An upgrade fetches the new program and tries it before it touches anything, saves the files, `.env` and the SQLite database, switches, and waits 90 seconds for an answer. Without one, the version before is put back.

## Publishing a version

Push to a branch. The workflow *Program* builds for Linux (x86_64, arm64) and Windows, runs the tests with real Docker, publishes a release and commits `bin.json` to the branch. Merge into `main` after that; servers upgrade from `main`.

## Tests

- `cargo test`
- `python tests/flow.py PORT PASSWORD NAME` against a throwaway DockLiner with Docker
- `tests/install_upgrade.sh`, `tests/install_upgrade.ps1`, `tests/upgrade_service.sh` (throwaway machine, root)
