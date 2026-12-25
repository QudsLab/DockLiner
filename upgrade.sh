#!/usr/bin/env bash
# DockLiner in-place upgrade for Linux/macOS/WSL.
#
# Upgrades an existing install to the latest version WITHOUT uninstalling.
# Kept untouched: .env, the database, projects/, downloads/, logs/.
#
#   sudo bash upgrade.sh                 # upgrade /opt/dockliner
#   sudo bash upgrade.sh --check         # only show what would change
#   sudo bash upgrade.sh --dir /srv/dl   # custom install dir
#   curl -fsSL https://raw.githubusercontent.com/QudsLab/DockLiner/main/upgrade.sh | sudo bash
#
# Options:
#   --dir PATH     install dir (default $DOCKLINER_INSTALL_DIR or /opt/dockliner)
#   --branch NAME  branch to track (default main)
#   --check        report available updates and exit
#   --force        discard local commits that are not on the remote (they are
#                  still saved under a backup tag first)
#   --no-restart   don't restart the service afterwards
#   --keep N       backups to keep (default 5)
#
# Every run first makes a backup in <install>/backups/upgrade_<time>/ (the current
# files, .env and the SQLite database). If anything fails, the previous version is
# put back and the path of a log file is printed (<install>/logs/upgrade_<time>.log).
set -euo pipefail

REPO="https://github.com/QudsLab/DockLiner.git"
INSTALL_DIR="${DOCKLINER_INSTALL_DIR:-/opt/dockliner}"
BRANCH="${DOCKLINER_BRANCH:-main}"
SERVICE_NAME="dockliner"
CHECK_ONLY=0
FORCE=0
RESTART=1
KEEP=5

while [ $# -gt 0 ]; do
  case "$1" in
    --dir) INSTALL_DIR="$2"; shift 2 ;;
    --branch) BRANCH="$2"; shift 2 ;;
    --check) CHECK_ONLY=1; shift ;;
    --force) FORCE=1; shift ;;
    --no-restart) RESTART=0; shift ;;
    --keep) KEEP="$2"; shift 2 ;;
    -h|--help) sed -n '2,25p' "$0" 2>/dev/null || true; exit 0 ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

if [ -t 1 ]; then
  B=$'\e[1m'; G=$'\e[0;32m'; Y=$'\e[0;33m'; R=$'\e[0;31m'; C=$'\e[0;36m'; N=$'\e[0m'
else
  B=''; G=''; Y=''; R=''; C=''; N=''
fi
header() { printf "\n%s==>%s %s\n" "$B" "$N" "$1"; }
info()   { printf "%s•%s %s\n" "$C" "$N" "$1"; }
ok()     { printf "%s✓%s %s\n" "$G" "$N" "$1"; }
warn()   { printf "%s!%s %s\n" "$Y" "$N" "$1"; }
die()    { printf "%s✗%s %s\n" "$R" "$N" "$1" >&2; exit 1; }

header "DockLiner upgrade"
info "Install dir: $INSTALL_DIR  (branch: $BRANCH)"

[ -d "$INSTALL_DIR" ] || die "No install found at $INSTALL_DIR. Use setup.sh for a fresh install, or pass --dir."
[ -f "$INSTALL_DIR/main.py" ] || die "$INSTALL_DIR does not look like a DockLiner install (main.py missing)."
command -v git >/dev/null || die "git is required."
PY="$(command -v python3 || command -v python || true)"
[ -n "$PY" ] || die "python3 is required."

cd "$INSTALL_DIR"
INSTALL_DIR="$PWD"
git config --global --add safe.directory "$INSTALL_DIR" >/dev/null 2>&1 || true

env_get() {  # read KEY from .env (last uncommented value)
  [ -f .env ] || return 0
  grep -E "^$1=" .env | tail -n1 | cut -d= -f2- | tr -d '\r"' || true
}

PORT="$(env_get DOCKLINER_PORT)"; PORT="${PORT:-50021}"

restore_env() {  # only if it differs, and atomically: .env must never be seen empty or half-written
  [ -f "$BACKUP/.env" ] || return 0
  cmp -s "$BACKUP/.env" .env && return 0
  cp -p "$BACKUP/.env" .env.restore && mv -f .env.restore .env
}

ff_keep_env() {  # fast-forward to $1 like `git merge --ff-only`, but never write .env
  local target="$1" status path
  git merge-base --is-ancestor HEAD "$target" || return 1
  if git diff --quiet HEAD "$target" -- .env; then
    git merge -q --ff-only "$target"; return $?
  fi
  # The update changes the repository's .env: update every other file, then move HEAD.
  while IFS= read -r -d '' status && IFS= read -r -d '' path; do
    [ "$path" = ".env" ] && continue
    if [ "$status" = "D" ]; then git rm -q -- "$path" || return 1
    else git checkout "$target" -- "$path" || return 1; fi
  done < <(git diff --name-status -z --no-renames HEAD "$target")
  git reset -q --soft "$target" && git reset -q "$target" -- .env
}
reset_keep_env() {  # like `git reset --hard $1`, but never writes .env
  local target="$1" path
  local -A keep=()
  local old=()
  while IFS= read -r -d '' path; do keep["$path"]=1; done < <(git ls-tree -r --name-only -z "$target")
  while IFS= read -r -d '' path; do old+=("$path"); done < <(git ls-files -z 2>/dev/null)
  git reset -q "$target" || return 1
  git checkout -q -- . ':(exclude).env' || return 1
  for path in "${old[@]}"; do  # files the old version tracked but $target doesn't
    [ "$path" = ".env" ] && continue
    [ -n "${keep[$path]:-}" ] && continue
    rm -f -- "$path"
    rmdir -p --ignore-fail-on-non-empty "$(dirname "$path")" 2>/dev/null || true
  done
  [ -f .env ] || git checkout -q -- .env 2>/dev/null || true  # nothing to protect: use the default
}
pip_install() {
  local req="$1"
  "$PY" -m pip install -q --disable-pip-version-check -r "$req" 2>"$BACKUP/pip.log" && return 0
  if grep -q "externally-managed" "$BACKUP/pip.log"; then
    "$PY" -m pip install -q --disable-pip-version-check --break-system-packages -r "$req" && return 0
  fi
  cat "$BACKUP/pip.log" >&2
  return 1
}

dockliner_pids() {  # python processes running main.py from this install
  local pid cwd cmd
  for pid in $(pgrep -f "main.py" 2>/dev/null || true); do
    cwd="$(readlink "/proc/$pid/cwd" 2>/dev/null || true)"
    cmd="$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)"
    if [ "$cwd" = "$INSTALL_DIR" ] || [[ "$cmd" == *"$INSTALL_DIR/main.py"* ]]; then
      echo "$pid"
    fi
  done
}

has_systemd_unit() {  # no pipes: `... | grep -q` reports failure under pipefail (SIGPIPE)
  command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ] \
    && systemctl cat "$SERVICE_NAME" >/dev/null 2>&1
}

RESTART_MODE=none
restart_dockliner() {  # sets RESTART_MODE; never run inside $(...) (the relaunched server would hold the pipe)
  if has_systemd_unit; then
    RESTART_MODE=systemd
    systemctl restart "$SERVICE_NAME"
    return
  fi
  local pids i
  pids="$(dockliner_pids)"
  if [ -z "$pids" ]; then RESTART_MODE=none; return; fi
  kill $pids 2>/dev/null || true
  for i in $(seq 1 15); do  # wait for the old server to release the port
    curl -s -m 1 -o /dev/null "http://127.0.0.1:$PORT/" 2>/dev/null || break
    sleep 1
  done
  pids="$(dockliner_pids)"; [ -n "$pids" ] && kill -9 $pids 2>/dev/null || true
  start_process
  RESTART_MODE=process
}
start_process() {
  nohup bash -c 'cd "$1" && exec "$2" main.py' _ "$INSTALL_DIR" "$PY" >> "$INSTALL_DIR/logs/dockliner.out" 2>&1 < /dev/null &
  disown 2>/dev/null || true
}
stop_dockliner() {  # before restoring the database: nothing may hold it open
  if [ "$1" = "systemd" ]; then systemctl stop "$SERVICE_NAME" 2>/dev/null || true; return; fi
  local pids i
  pids="$(dockliner_pids)"; [ -n "$pids" ] || return 0
  kill $pids 2>/dev/null || true
  for i in $(seq 1 10); do sleep 1; [ -n "$(dockliner_pids)" ] || return 0; done
  pids="$(dockliner_pids)"; [ -n "$pids" ] && kill -9 $pids 2>/dev/null || true
}

wait_healthy() {
  local ok=0 deadline=$(( $(date +%s) + ${DOCKLINER_WAIT:-90} ))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if curl -fsS -m 3 "http://127.0.0.1:$PORT/api/ping" >/dev/null 2>&1 \
       || curl -fsS -m 3 -o /dev/null "http://127.0.0.1:$PORT/login" 2>/dev/null; then
      ok=$((ok + 1)); [ "$ok" -ge 3 ] && return 0  # it has to stay up, not just answer once
    else
      ok=0
    fi
    sleep 2
  done
  return 1
}

is_running() { if has_systemd_unit; then systemctl is-active --quiet "$SERVICE_NAME"; else [ -n "$(dockliner_pids)" ]; fi; }
start_dockliner() {
  if has_systemd_unit; then
    systemctl reset-failed "$SERVICE_NAME" 2>/dev/null || true
    systemctl start "$SERVICE_NAME"
  else start_process; fi
}
loads() {  # the code and everything it imports can be loaded
  "$PY" -c 'import ast; ast.parse(open("main.py", encoding="utf-8").read()); import app.main'
}

# --- Going back ----------------------------------------------------------------
# Whatever ends this script after the first file was changed (an error, Ctrl+C, a lost
# SSH session) leads here, and the previous version is put back.
LOG=""; BACKUP=""; CHANGING=0; MADE_GIT=0; WAS_RUNNING=0
undo() {
  local mode=process n
  has_systemd_unit && mode=systemd
  header "Going back to the previous version"
  if [ "$RESTART_MODE" != "none" ]; then
    echo "--- server output ---"
    if [ "$mode" = systemd ]; then journalctl -u "$SERVICE_NAME" -n 80 --no-pager; else tail -n 80 logs/dockliner.out; fi
    echo "---------------------"
  fi
  [ "$WAS_RUNNING" -eq 1 ] && [ "$RESTART" -eq 1 ] && stop_dockliner "$mode"
  if ! "$PY" "$BACKUP/upgrade_tools.py" restore "$INSTALL_DIR" "$BACKUP"; then
    warn "Some files could not be put back. They are all in $BACKUP/code.tar.gz"
  fi
  restore_env
  n="$(git stash list 2>/dev/null | grep "dockliner-upgrade-$TS" | head -n1 | cut -d: -f1)"
  [ -n "$n" ] && git stash drop -q "$n"  # the edits are back in the files
  if [ "$WAS_RUNNING" -ne 1 ] || [ "$RESTART" -ne 1 ]; then ok "The previous version is back."; return; fi
  start_dockliner
  if wait_healthy; then ok "The previous version is back and running, with the current data."; return; fi
  if [ -f "$BACKUP/dockliner.db" ]; then
    warn "It doesn't start with the current database; restoring the one from before the upgrade."
    stop_dockliner "$mode"
    local dbp; dbp="$(cat "$BACKUP/db_path")"
    cp -p "$dbp" "$BACKUP/dockliner.db.failed"
    rm -f "$dbp-journal" "$dbp-wal" "$dbp-shm"  # leftovers of the failed version must not replay onto the old db
    cp -p "$BACKUP/dockliner.db" "$dbp"
    start_dockliner
    if wait_healthy; then ok "The previous version and its database are back and running."; return; fi
  fi
  warn "The previous version is back but isn't answering. Backup: $BACKUP"
}
on_exit() {
  local code=$?
  trap - EXIT; trap ':' INT TERM HUP
  set +e
  if [ "$code" -ne 0 ] && [ "$CHANGING" -eq 1 ]; then undo; fi
  [ "$MADE_GIT" -eq 1 ] && { [ "$code" -ne 0 ] || [ "$CHECK_ONLY" -eq 1 ]; } && rm -rf "$INSTALL_DIR/.git"
  if [ -n "$LOG" ]; then
    if [ "$code" -eq 0 ]; then rm -f "$LOG"
    else
      [ "$CHANGING" -eq 1 ] || info "Nothing was changed."
      printf "\n%sUpgrade failed. Log file: %s%s\n" "$R" "$LOG" "$N"
    fi
  fi
  [ -n "$LOG" ] && { exec >&- 2>&-; wait "$TEE"; }  # everything is printed before the prompt is back
  exit "$code"
}
trap on_exit EXIT
trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
if [ "$CHECK_ONLY" -ne 1 ]; then
  mkdir -p logs
  LOG="$INSTALL_DIR/logs/upgrade_$(date +%Y%m%d_%H%M%S).log"
  (umask 077; : > "$LOG")
  exec > >(trap '' INT TERM HUP PIPE; exec tee -a "$LOG") 2>&1
  TEE=$!
  echo "DockLiner upgrade $(date), $("$PY" --version 2>&1), $INSTALL_DIR"
fi

# --- 1. Fetch the latest version ---------------------------------------------
header "Checking for a new version"
FRESH_GIT=0
if [ ! -d .git ]; then
  warn "This install is not a git checkout; converting it (your data stays)."
  MADE_GIT=1
  git init -q
  git remote add origin "$REPO"
fi
git remote get-url origin >/dev/null 2>&1 || git remote add origin "$REPO"
git fetch --quiet --prune origin "$BRANCH" || die "Could not reach $(git remote get-url origin)."
UPSTREAM="origin/$BRANCH"
NEW_SHA="$(git rev-parse "$UPSTREAM")"
OLD_SHA="$(git rev-parse -q --verify HEAD 2>/dev/null || echo none)"

[ "$OLD_SHA" = "none" ] && FRESH_GIT=1

if [ "$OLD_SHA" = "$NEW_SHA" ]; then
  ok "Already up to date ($(git rev-parse --short HEAD))."
  exit 0
fi
if [ "$OLD_SHA" != "none" ]; then
  BEHIND="$(git rev-list --count "HEAD..$UPSTREAM")"
  AHEAD="$(git rev-list --count "$UPSTREAM..HEAD")"
  info "Current: $(git rev-parse --short HEAD)   Latest: $(git rev-parse --short "$UPSTREAM")   ($BEHIND new commit(s))"
  git --no-pager log --oneline --no-decorate -n 15 "HEAD..$UPSTREAM" | sed 's/^/    /'
  if [ "$AHEAD" -gt 0 ] && [ "$FORCE" -ne 1 ]; then
    die "This install has $AHEAD local commit(s) that are not on $UPSTREAM. Re-run with --force to replace them (a backup tag is made first)."
  fi
else
  info "Latest: $(git rev-parse --short "$UPSTREAM")"
fi
[ "$CHECK_ONLY" -eq 1 ] && { info "Check only; nothing changed."; exit 0; }

# --- 2. Backup ----------------------------------------------------------------
header "Backing up the current version, config and database"
TS="$(date +%Y%m%d_%H%M%S)"
BACKUP="$INSTALL_DIR/backups/upgrade_$TS"
mkdir -p "$BACKUP"; chmod 700 "$BACKUP"
echo "$OLD_SHA" > "$BACKUP/previous_commit"
[ -f .env ] && cp -p .env "$BACKUP/.env" && ok ".env saved"

git show "$NEW_SHA:scripts/upgrade_tools.py" > "$BACKUP/upgrade_tools.py" || die "The new version has no upgrade_tools.py."
SAVED="$("$PY" "$BACKUP/upgrade_tools.py" save "$INSTALL_DIR" "$BACKUP" "$NEW_SHA")" || die "The current files could not be backed up."
ok "$SAVED files of the current version saved"

# Ask DockLiner itself which database it uses (DB_MODE/DB_TYPE resolution is not trivial).
DB_URL="$("$PY" -c 'from app.core.db import DATABASE_URL; print(DATABASE_URL)' 2>/dev/null | tail -n1 || true)"
DB_FILE=""
case "$DB_URL" in
  sqlite:///*) DB_FILE="${DB_URL#sqlite:///}" ;;
  "") DB_FILE="$(env_get DOCKLINER_SQLITE_DB_PATH)"; [ -n "$DB_FILE" ] || DB_FILE="./dockliner.db" ;;
  *) if "$PY" -m app.cli backup-db "$BACKUP/dockliner.db" >/dev/null 2>&1; then ok "Database saved as a file (${DB_URL%%:*})"
     else warn "Database is ${DB_URL%%:*} and could not be copied; back it up with your database tools."; fi ;;
esac
sqlite_copy() {  # sqlite's online backup API gives a consistent copy while DockLiner is running
  "$PY" -c 'import sqlite3,sys; s=sqlite3.connect(sys.argv[1]); d=sqlite3.connect(sys.argv[2]); s.backup(d); d.close(); s.close()' "$1" "$2"
}
if [ -n "$DB_FILE" ] && [ -f "$DB_FILE" ]; then
  sqlite_copy "$DB_FILE" "$BACKUP/dockliner.db" || die "Database backup failed."
  echo "$DB_FILE" > "$BACKUP/db_path"
  ok "Database saved: $DB_FILE ($(du -h "$BACKUP/dockliner.db" | cut -f1))"
fi
# Also keep any other SQLite files in the install root (e.g. the test/live counterpart).
mkdir -p "$BACKUP/all_db"
for f in ./*.db; do
  [ -f "$f" ] || continue
  sqlite_copy "$f" "$BACKUP/all_db/$(basename "$f")" 2>/dev/null || cp -p "$f" "$BACKUP/all_db/"
done
if [ "$OLD_SHA" != "none" ]; then
  git tag -f "pre-upgrade-$TS" "$OLD_SHA" >/dev/null
  ok "Previous version tagged pre-upgrade-$TS"
fi

# --- 3. Apply -----------------------------------------------------------------
header "Applying the update"
STASHED=0
LOADED_BEFORE=0; loads >/dev/null 2>&1 && LOADED_BEFORE=1
is_running && WAS_RUNNING=1
CHANGING=1
# .env holds your users/password hashes, port and DB settings. It is never stashed
# or swapped out: the running server auto-reloads while code changes and would
# otherwise come up, even briefly, with the repository's default .env.
NOT_ENV=(-- . ':(exclude).env')
if [ "$FRESH_GIT" -eq 1 ]; then
  # Tracked files are replaced; ignored data (db, projects, downloads, logs) is untouched.
  reset_keep_env "$UPSTREAM" && git checkout -q -B "$BRANCH" || die "Could not check out $UPSTREAM."
  restore_env
  git branch -q --set-upstream-to="$UPSTREAM" "$BRANCH" || true
else
  if [ -n "$(git status --porcelain --untracked-files=no "${NOT_ENV[@]}")" ]; then
    git stash push -q -m "dockliner-upgrade-$TS" "${NOT_ENV[@]}" && STASHED=1 && info "Local code edits stashed (.env left in place)"
  fi
  if [ "$FORCE" -eq 1 ]; then
    # --force: drop local commits (saved under the pre-upgrade tag), keep .env as it is
    reset_keep_env "$UPSTREAM" && git checkout -q -B "$BRANCH" || die "Could not switch to $UPSTREAM."
  else
    git checkout -q "$BRANCH" 2>/dev/null || git checkout -q -B "$BRANCH" "$OLD_SHA"
    ff_keep_env "$UPSTREAM" || die "Fast-forward failed."
  fi
  git branch -q --set-upstream-to="$UPSTREAM" "$BRANCH" 2>/dev/null || true
  if [ "$STASHED" -eq 1 ]; then
    if git stash pop -q 2>/dev/null; then
      ok "Local edits restored"
    else
      reset_keep_env HEAD
      restore_env
      warn "Some local edits conflicted with the update; they are kept in 'git stash list'."
    fi
  fi
fi
restore_env
ok "Code is now at $(git rev-parse --short HEAD)"

header "Installing Python dependencies"
if [ "$OLD_SHA" != "none" ] && git diff --quiet "$OLD_SHA" HEAD -- requirements.txt; then
  ok "requirements.txt unchanged; skipping"
else
  pip_install requirements.txt || die "Dependency install failed."
  ok "Dependencies installed"
fi
mkdir -p projects downloads logs

# --- 4. Restart and verify ------------------------------------------------------
header "Testing the new version"
if [ "$RESTART" -eq 1 ]; then restart_dockliner; fi
if [ "$RESTART_MODE" != "none" ]; then
  wait_healthy || die "The new version isn't answering on port $PORT."
  ok "DockLiner is up on port $PORT ($RESTART_MODE)"
else
  if [ "$LOADED_BEFORE" -eq 1 ]; then loads || die "The new version can't be loaded."; ok "The new version loads"; fi
  [ "$RESTART" -eq 1 ] && warn "DockLiner isn't running as a service or process; start it with: $PY $INSTALL_DIR/main.py"
fi
CHANGING=0

# --- 5. Tidy up -------------------------------------------------------------------
ls -1dt "$INSTALL_DIR"/backups/upgrade_* 2>/dev/null | tail -n +"$((KEEP + 1))" | xargs -r rm -rf
git tag -l 'pre-upgrade-*' | sort | head -n -"$KEEP" | xargs -r git tag -d >/dev/null 2>&1 || true

header "Done"
ok "DockLiner upgraded: $(echo "$OLD_SHA" | cut -c1-7) -> $(git rev-parse --short HEAD)"
info "Backup: $BACKUP"
info "Undo:   systemctl stop $SERVICE_NAME; cd $INSTALL_DIR && git reset --hard pre-upgrade-$TS && cp -p $BACKUP/.env .env && systemctl start $SERVICE_NAME"
info "Future updates can be done from the web UI (Settings → Check & update) or by re-running this script."
