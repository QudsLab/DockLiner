# Security

**Whoever can log in to DockLiner controls the server.** It runs as root and controls Docker. Use a strong password, put it behind HTTPS, and don't leave its own port open to the internet.

## Reporting a weakness

Please don't write the details in a public issue. Open one that only asks for a private contact.

## Login

- The first login is `root` / `qwer.1234`. It is public, so change it right away in Settings → Password.
- Passwords are kept as BLAKE3-512 hashes in `.env`.
- The login cookie is signed, `HttpOnly`, `SameSite=Lax`, and `Secure` over HTTPS. Changing a password ends that user's other sessions.
- The key that signs it is random and made at the first start. Versions before 1.0.1 came with one in the repository; an install that still has it gets a new one when it starts, and everybody logs in once more.
- 5 tries to log in per minute and address.
- Asked for again, 10 tries in 15 minutes: before `.env` or the database login is shown or changed, before a process is ended, and before the data is moved to another database.

## Remote access (MCP)
- `/mcp` returns 404 until an administrator creates a key, and refuses anything but HTTPS (except from the machine itself).
- Keys are 256-bit random values stored as SHA-256 in `.dockliner_mcp_keys.json` (mode 0600), with an expiry of at most a year. They can't be created while the default password is in use.
- Permissions: `read`, `files`, `deploy`, `docker`, `system`. There is no host shell and no tool to delete a project; `docker` can run commands inside any container.
- File tools stay inside the project's folder; links leading out of it are refused.
- **`deploy` and `docker` amount to control of the host**: a compose file can mount any host folder, and a container may already have such a mount. `files` can read project `.env` secrets.
- 120 calls per minute per key, 10 failed logins per minute per address. Calls and failures are written to the audit log without file contents; commands run in containers are recorded, so keep secrets out of them.

## Known limits

- GitHub tokens and the database password are stored readable, in the database and in `.env`. Backups contain them too. Whoever can read those files can use them.
- Every user can reach all projects, tokens and Docker commands. There are no separate teams.
- DockLiner itself does not refuse plain HTTP for its pages. That is the job of the proxy in front of it.

## The program you download

`bin.json` names the file for each system with its SHA-256. `main.py` and the upgrade refuse a file that doesn't match. Releases are built and tested on GitHub from the source in this repository.
