#!/usr/bin/env bash
# Installs and upgrades DockLiner with setup.sh and upgrade.sh, with releases that are broken
# in different ways: each time a log file must be named and the previous state must be back.
# For a throwaway machine with systemd only (needs root).
set -euo pipefail
SRC="$(cd "$(dirname "$0")/.." && pwd)"; W="$(mktemp -d)"; URL=http://127.0.0.1:50999; UNIT=/etc/systemd/system/dockliner.service
[ ! -e "$UNIT" ] || { echo "a real DockLiner is installed here"; exit 1; }
export DOCKLINER_INSTALL_DIR="$W/inst" DOCKLINER_WAIT=20 GIT_CONFIG_GLOBAL="$W/gitconfig"
git config --global user.name t; git config --global user.email t@t; git config --global --add safe.directory '*'
git clone -q --no-local "$SRC" "$W/work"; cd "$W/work"; git checkout -q -B main
sed -i 's/^DOCKLINER_PORT=.*/DOCKLINER_PORT=50999/' .env; git commit -qam port
. "$SRC/tests/program.sh"; program "$BIN" 1.0.0; git add -A; git commit -qm program
git clone -q --bare . "$W/origin.git"; git remote set-url origin "$W/origin.git"
git config --global "url.$W/origin.git.insteadOf" https://github.com/QudsLab/DockLiner.git
I="$W/inst"; n=0
trap 'c=$?; [ $c -eq 0 ] || { tail -n 60 "$W/out"; journalctl -u dockliner -n 30 --no-pager; }; systemctl disable --now dockliner 2>/dev/null || true; rm -f "$UNIT"; systemctl daemon-reload' EXIT
ok() { n=$((n + 1)); echo "ok: $1"; }
release() { git commit -qam "$1"; git push -q origin main; }
broken_app() { cp main.py "$W/good"; sed 's/^    path = program()/    raise RuntimeError("broken release")/' "$W/good" > main.py; echo new > app/only_new.py; git add -A; release broken; }
fixed_app() { cp "$W/good" main.py; git rm -qf app/only_new.py; release fixed; }
fails() { if "$@" > "$W/out" 2>&1; then echo "should have failed: $*"; return 1; fi; }
log_has() { local log; log="$(sed -n 's/.*Log file: \([^ ]*\.log\).*/\1/p' "$W/out" | head -n1)"; [ -f "$log" ]; grep -q "$1" "$log"; }
snapshot() { (cd "$I"; find . -path ./.git -prune -o -path ./logs -prune -o -path ./backups -prune -o -path ./bin -prune -o -name __pycache__ -prune -o -name '*.db*' -prune -o -type f -print0 | sort -z | xargs -0 sha256sum); }
same() { snapshot | diff "$W/before" -; curl -fsS "$URL/api/ping" >/dev/null; systemctl is-active -q dockliner; }

broken_app
fails bash "$SRC/setup.sh"; log_has "broken release"; [ ! -e "$I" ]; [ ! -e "$UNIT" ]
ok "a failed first install leaves a log and nothing else"
fixed_app
bash "$SRC/setup.sh" > "$W/out" 2>&1; curl -fsS "$URL/api/ping" >/dev/null; systemctl is-active -q dockliner
ok "install"

echo "# my own edit" >> "$I/DESIGN.md"; printf '\n# mine\n' >> "$I/.env"; mkdir -p "$I/projects/x"; echo data > "$I/projects/x/f"
snapshot > "$W/before"; OLD="$(git -C "$I" rev-parse HEAD)"
back() { same; [ "$(git -C "$I" rev-parse HEAD)" = "$OLD" ]; [ -z "$(git -C "$I" stash list)" ]; }
broken_app
fails bash "$SRC/setup.sh"; log_has "broken release"; back
ok "setup over an install: broken release taken back, own edits and .env kept"
fixed_app

cp bin.json "$W/bin.json"; sed -i 's/"sha256": "[0-9a-f]\{8\}/"sha256": "00000000/' bin.json; release "wrong program"
fails bash "$SRC/upgrade.sh"; log_has "is not the file this version names"; back
ok "a program that is not the one named is taken back"
cp "$W/bin.json" bin.json; release "program fixed"

broken_app
bash "$SRC/upgrade.sh" > "$W/out" 2>&1 & P=$!
for i in $(seq 60); do grep -q "Testing the new version" "$W/out" && break; sleep 0.5; done
kill -HUP "$P"; if wait "$P"; then exit 1; fi
log_has "Going back"; back
ok "a lost session in the middle is taken back"
fixed_app

mv "$I/.git" "$W/git"; broken_app
fails bash "$SRC/upgrade.sh"; log_has "broken release"; same; [ ! -e "$I/.git" ]
ok "an install without git is put back too"
mv "$W/git" "$I/.git"; fixed_app

echo "# good" >> main.py; release good; rm -f "$I"/logs/upgrade_*.log
bash "$SRC/upgrade.sh" > "$W/out" 2>&1
[ "$(git -C "$I" rev-parse HEAD)" = "$(git rev-parse HEAD)" ]; curl -fsS "$URL/api/ping" >/dev/null
grep -q "my own edit" "$I/DESIGN.md"; grep -q "^# mine" "$I/.env"; [ -z "$(ls "$I"/logs/upgrade_*.log 2>/dev/null)" ]
ok "good release installed"
echo "all $n passed"
