# DockLiner Security Analysis

## Authentication
- BLAKE3-512 password hashes stored in `app/core/config.py` `USERS` JSON array.
- The default login is `root` / `qwer.1234`, which is public. Change it in Settings → Password.
- Signed session cookie with `httponly`, `samesite="lax"`, and `secure` when served over HTTPS. Changing a password ends that user's other sessions.
- Rate limiting: 5 login attempts per minute per IP.

## Authorization
- Single-user model. No roles, no multi-tenant isolation.
- All authenticated users have full access to all projects, tokens, Docker commands, and audit logs.

## Remote access (MCP)
- `/mcp` returns 404 until an administrator creates a key, and refuses anything but HTTPS (except from the machine itself).
- Keys are 256-bit random values stored as SHA-256 in `.dockliner_mcp_keys.json` (mode 0600), with an expiry of at most a year. They can't be created while the default password is in use.
- Permissions: `read`, `files`, `deploy`, `docker`, `system`. There is no host shell and no tool to delete a project; `docker` can run commands inside any container.
- File tools stay inside the project's folder; links leading out of it are refused.
- **`deploy` and `docker` amount to control of the host**: a compose file can mount any host folder, and a container may already have such a mount. `files` can read project `.env` secrets.
- 120 calls per minute per key, 10 failed logins per minute per address. Calls and failures are written to the audit log without file contents; commands run in containers are recorded, so keep secrets out of them.

## Input Validation
- FastAPI/Pydantic validates request schemas. No SQL injection via ORM.
- Project names must be unique (DB constraint).
- GitHub repo URLs are stored as plain strings; no URL validation beyond `nullable=True`.
- `RateLimitService` caps deploy attempts: 3 per minute per project per IP.

## Docker Security
- Docker daemon runs on localhost only. No remote Docker host support.
- `docker scout quickview` may expose registry login requirements in stderr (see below).
- Container operations (stop, remove, image remove) are unrestricted once authenticated.
- `docker system prune -f` runs automatically after every deploy — irreversible.

## Secrets Management
- GitHub tokens stored in SQLite (`access_tokens.token`) as plaintext. No encryption at rest.
- `.env` files written to disk in `projects/<name>/` directories.
- `SECRET_KEY` defaults to `"change-me"` if not set via env.

## Known Issues
1. **Docker Scout login leak**: `docker scout quickview` stderr may contain marketing text about Docker ID/login if not authenticated. This is returned in the security summary `output` field. Not a secret leak, but noisy.
2. **Plaintext tokens**: `access_tokens.token` is stored in plaintext in SQLite. Anyone with DB file access can read tokens.
3. **No HTTPS enforcement for the web UI**: put it behind an HTTPS proxy and don't expose the port directly.
4. **Docker prune on every deploy**: `DeployService.deploy_project()` calls `DockerService.system_prune()` unconditionally. This removes unused images, networks, and volumes system-wide.

## Recommendations
- Run behind HTTPS reverse proxy (nginx/caddy) in production.
- Encrypt `access_tokens.token` with AES-256-GCM using `SECRET_KEY` as key.
- Remove automatic `docker system prune` or make it opt-in per project.
- Add project-level ownership if multi-user is ever needed.
- Sanitize `docker scout` output before returning in API responses.
