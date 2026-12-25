#!/usr/bin/env bash
# Upgrades a DockLiner that runs as a systemd service, over its own API: a broken release must
# be taken back, a good one must stay. For a throwaway machine only (needs root).
set -euo pipefail
SRC="$(cd "$(dirname "$0")/.." && pwd)"; W="$(mktemp -d)"; NAME=dockliner-test; URL=http://127.0.0.1:50999
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
git config --global --add safe.directory '*'
git clone -q --no-local "$SRC" "$W/work"; cd "$W/work"; git checkout -q -B main
. "$SRC/tests/program.sh"; program "$BIN" 1.0.0; git add -A; git commit -qm program
if [ -n "${FROM:-}" ]; then NEW=$(git rev-parse HEAD); git checkout -q -B main "$FROM"; fi  # start from an older version
git clone -q --bare "$W/work" "$W/origin.git"; git remote set-url origin "$W/origin.git"
git clone -q -b main "$W/origin.git" "$W/inst"
sed -i 's/^DOCKLINER_PORT=.*/DOCKLINER_PORT=50999/' "$W/inst/.env"
cat > /etc/systemd/system/$NAME.service <<EOF
[Service]
User=root
WorkingDirectory=$W/inst
Environment="DOCKLINER_SERVICE=$NAME"
ExecStart=$(command -v python3) $W/inst/main.py
Restart=on-failure
RestartSec=5
EOF
systemctl daemon-reload; systemctl start $NAME
trap 'cat "$W/inst/logs/self_update.json" || true; journalctl -u $NAME -n 30 --no-pager || true; systemctl stop $NAME' EXIT
for i in $(seq 40); do curl -fs $URL/api/ping >/dev/null && break; sleep 1; done
curl -fsS -c "$W/jar" -H 'Content-Type: application/json' -d '{"user":"root","pass":"qwer.1234"}' $URL/api/login >/dev/null
state() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["state"])' "$W/inst/logs/self_update.json" 2>/dev/null || true; }
update() { curl -fsS -b "$W/jar" -X POST $URL/api/system/update; echo; }
OLD=$(git -C "$W/inst" rev-parse HEAD); cp "$W/inst/.env" "$W/env"
if [ -n "${FROM:-}" ]; then
  git merge -q --ff-only "$NEW"; cp main.py "$W/good"; printf 'raise RuntimeError("broken release")\n' | cat - "$W/good" > main.py
  git commit -qam "broken"; git push -q origin main; update
  for i in $(seq 150); do grep -q 'went back to' "$W/inst/logs/self_update.json" && break; sleep 1; done
  test "$(git -C "$W/inst" rev-parse HEAD)" = "$OLD"; curl -fsS $URL/api/ping >/dev/null; cmp "$W/env" "$W/inst/.env"
  echo "ok: a broken new version taken back to $FROM"
  cp "$W/good" main.py; git commit -qam fixed; git push -q origin main; sleep 2
  BOOT=$(curl -fsS $URL/api/ping); update
  for i in $(seq 90); do NOW=$(curl -fs $URL/api/ping || true); [ -n "$NOW" ] && [ "$NOW" != "$BOOT" ] && break; sleep 1; done
  sleep 5; test "$(git -C "$W/inst" rev-parse HEAD)" = "$(git rev-parse HEAD)"
  curl -fsS -b "$W/jar" $URL/api/projects >/dev/null; curl -fsS -b "$W/jar" $URL/api/system/update/status | grep -q '"state":"done"'
  readlink "/proc/$(systemctl show -p MainPID --value $NAME)/exe" | grep -q /bin/dockliner-
  echo "ok: $FROM is now the program in Rust, and the login still counts"
  OLD=$(git -C "$W/inst" rev-parse HEAD)
fi

for file in main.py bin.json; do   # a launcher that fails, and a program that is not the one named
  cp "$file" "$W/good"
  if [ $file = main.py ]; then printf 'raise RuntimeError("broken release")\n' | cat - "$W/good" > main.py
  else printf '#!/bin/sh\n[ "$1" = --version ] || [ "$2" = --version ] && exit 0\necho broken release; exit 1\n' > "$W/broken"; program "$W/broken" 1.0.1; fi
  git commit -qam "broken $file"; git push -q origin main
  update
  for i in $(seq 150); do grep -q 'went back to' "$W/inst/logs/self_update.json" && break; sleep 1; done
  grep -q 'went back to' "$W/inst/logs/self_update.json"
  curl -fsS $URL/api/ping >/dev/null; systemctl is-active $NAME
  test "$(git -C "$W/inst" rev-parse HEAD)" = "$OLD"; cmp "$W/env" "$W/inst/.env"
  echo "ok: broken $file taken back"
  cp "$W/good" "$file"; git commit -qam "fixed $file"; git push -q origin main; sleep 2
done

echo '# good' >> main.py; git commit -qam good; git push -q origin main
BOOT=$(curl -fsS $URL/api/ping); update
for i in $(seq 60); do NOW=$(curl -fs $URL/api/ping || true); [ -n "$NOW" ] && [ "$NOW" != "$BOOT" ] && break; sleep 1; done
sleep 15
test "$(git -C "$W/inst" rev-parse HEAD)" = "$(git rev-parse HEAD)"; curl -fsS $URL/api/ping >/dev/null; test "$(state)" != error
echo "ok: good release installed"
if journalctl -u $NAME --no-pager | grep -q "already in use"; then echo "a restart found its own port busy"; exit 1; fi
