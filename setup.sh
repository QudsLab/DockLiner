#!/usr/bin/env bash
set -euo pipefail

REPO="https://github.com/QudsLab/DockLiner.git"
INSTALL_DIR="/opt/dockliner"
SERVICE_NAME="dockliner"

# Allow override from environment
INSTALL_DIR="${DOCKLINER_INSTALL_DIR:-$INSTALL_DIR}"

# --- terminal-aware colors ---------------------------------------------------
if [ -t 1 ] || [ "${CLICOLOR_FORCE:-0}" = "1" ]; then
  BOLD=$(printf '%b' '\e[1m')
  GREEN=$(printf '%b' '\e[0;32m')
  YELLOW=$(printf '%b' '\e[0;33m')
  RED=$(printf '%b' '\e[0;31m')
  CYAN=$(printf '%b' '\e[0;36m')
  DIM=$(printf '%b' '\e[0;90m')
  RESET=$(printf '%b' '\e[0m')
  CHECK='✓'
  CROSS='✗'
  INFO='•'
else
  BOLD='' GREEN='' YELLOW='' RED='' CYAN='' DIM='' RESET=''
  CHECK='[OK]' CROSS='[ERR]' INFO='[i]'
fi

# --- helpers -----------------------------------------------------------------
log()     { printf "%b%s%b\n" "$DIM" "$1" "$RESET"; }
info()    { printf "%b%s%b %s\n" "$CYAN" "$INFO" "$RESET" "$1"; }
ok()      { printf "%b%s%b %s\n" "$GREEN" "$CHECK" "$RESET" "$1"; }
warn()    { printf "%b%s%b %s\n" "$YELLOW" "!" "$RESET" "$1"; }
fail()    { printf "%b%s%b %s\n" "$RED" "$CROSS" "$RESET" "$1" >&2; }
header()  { printf "\n%b==>%b %s\n" "$BOLD" "$RESET" "$1"; }

# Print a line and run a command; show status on failure
run() {
  local msg="$1"
  shift
  info "$msg"
  if "$@"; then
    ok "$msg"
  else
    fail "$msg"
    return 1
  fi
}

# Run apt-get non-interactively if present
apt_install() {
  local pkgs="$*"
  DEBIAN_FRONTEND=noninteractive apt-get update -y >/dev/null
  DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends $pkgs >/dev/null
}

# Try to install missing packages; prints instructions and exits if impossible
try_install() {
  local bin="$1"
  local pkg="$2"

  if command -v "$bin" &>/dev/null; then
    return 0
  fi

  warn "$bin not found"

  if [ "$(id -u)" -ne 0 ]; then
    fail "Need root to install system packages. Run as root, or install $pkg manually."
    exit 1
  fi

  if command -v apt-get &>/dev/null; then
    run "Installing $pkg via apt" apt_install "$pkg"
  elif command -v dnf &>/dev/null; then
    run "Installing $pkg via dnf" dnf install -y "$pkg"
  elif command -v yum &>/dev/null; then
    run "Installing $pkg via yum" yum install -y "$pkg"
  else
    fail "No supported package manager found. Please install $pkg manually."
    exit 1
  fi
}

# --- log file, and undo when the setup fails ----------------------------------
LOG="/var/log/dockliner_setup_$(date +%Y%m%d_%H%M%S).log"
if ! (umask 077; : > "$LOG") 2>/dev/null; then LOG="$(mktemp "${TMPDIR:-/tmp}/dockliner_setup.XXXXXX")"; fi
TMP="$(mktemp -d)"
NEW_DIR=0      # this run created the install folder
NEW_SERVICE=0  # this run created the service
on_exit() {
  local code=$?
  trap - EXIT; trap ':' INT TERM HUP
  set +e; cd /
  if [ "$code" -ne 0 ]; then
    if [ "$NEW_SERVICE" -eq 1 ]; then
      echo "--- service output ---"; journalctl -u "$SERVICE_NAME" -n 80 --no-pager; echo "----------------------"
      systemctl disable --now "$SERVICE_NAME" 2>/dev/null
      rm -f "/etc/systemd/system/$SERVICE_NAME.service"; systemctl daemon-reload
    fi
    [ "$NEW_DIR" -eq 1 ] && rm -rf "$INSTALL_DIR"
    if [ "$NEW_DIR" -eq 1 ]; then info "The unfinished install was removed; the system is as it was (installed packages stay)."; fi
    printf "\n%sSetup failed. Log file: %s%s\n" "$RED" "$LOG" "$RESET"
  else rm -f "$LOG"; fi
  rm -rf "$TMP"
  exec >&- 2>&-; wait "$TEE"
  exit "$code"
}
trap on_exit EXIT
trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
exec > >(trap '' INT TERM HUP PIPE; exec tee -a "$LOG") 2>&1
TEE=$!

# ------------------------------------------------------------------------------
header "DockLiner one-run setup"
info "Install dir: $INSTALL_DIR"

# --- 1. Ensure dependencies ----------------------------------------------------
header "Checking dependencies"

try_install git git
try_install python3 python3
ok "git is installed"
ok "python3 is ready"

# --- 2. Clone or update -------------------------------------------------------
if [ -f "$INSTALL_DIR/main.py" ]; then
  # An install is there already. upgrade.sh backs it up first and puts it back when
  # anything fails; it is taken from the new version, so its fixes apply too.
  header "Upgrading the install at $INSTALL_DIR"
  run "Getting the latest version" git clone -q --depth 1 --branch "${DOCKLINER_BRANCH:-main}" "$REPO" "$TMP/new"
  bash "$TMP/new/upgrade.sh" --dir "$INSTALL_DIR"
  cd "$INSTALL_DIR"
else
  header "Cloning $REPO into $INSTALL_DIR"
  if [ -n "$(ls -A "$INSTALL_DIR" 2>/dev/null)" ]; then
    fail "$INSTALL_DIR exists, isn't empty and isn't a DockLiner install. Nothing was changed."
    exit 1
  fi
  [ -d "$INSTALL_DIR" ] || NEW_DIR=1
  run "Cloning repository" git clone --branch "${DOCKLINER_BRANCH:-main}" "$REPO" "$INSTALL_DIR"
  cd "$INSTALL_DIR"
fi

# --- 3. Ensure python3-pip is available -------------------------------------
if ! python3 -m pip --version &>/dev/null; then
  warn "python3-pip is missing"
  if [ "$(id -u)" -ne 0 ]; then
    fail "Need root to install python3-pip. Run as root or install it manually."
    exit 1
  fi
  if command -v apt-get &>/dev/null; then
    run "Installing python3-pip via apt" apt_install python3-pip
  elif command -v dnf &>/dev/null; then
    run "Installing python3-pip via dnf" dnf install -y python3-pip
  elif command -v yum &>/dev/null; then
    run "Installing python3-pip via yum" yum install -y python3-pip
  else
    fail "python3-pip missing and no supported package manager found."
    exit 1
  fi
fi
ok "python3-pip is ready"

# --- 4. Install / upgrade Python dependencies ---------------------------------
header "Installing Python dependencies"
install_requirements() {
  local pip=(python3 -m pip install -q --disable-pip-version-check)
  [ "$NEW_DIR" -eq 1 ] && pip+=(--ignore-installed)  # packages from apt can't be replaced, only shadowed
  "${pip[@]}" --break-system-packages -r requirements.txt 2>"$TMP/pip.log" && return 0
  if grep -q "no such option" "$TMP/pip.log"; then "${pip[@]}" -r requirements.txt && return 0; fi
  cat "$TMP/pip.log"
  return 1
}
run "Installing requirements" install_requirements

# --- 5. Ensure .env exists (env-driven config) -------------------------------
if [ ! -f "$INSTALL_DIR/.env" ]; then
  header "Creating default .env"
  python3 -c "from app.env_maker import refine_env; print(refine_env(''))" > "$INSTALL_DIR/.env"
  ok "Default environment created"
else
  ok "Environment file exists"
fi

# --- 6. Ensure required directories exist -------------------------------------
header "Preparing directories"
run "Creating projects/downloads/logs directories" \
  mkdir -p "$INSTALL_DIR/projects" "$INSTALL_DIR/downloads" "$INSTALL_DIR/logs"

# --- 7. Create systemd service if systemd is available ------------------------
SYSTEMD=0; command -v systemctl &>/dev/null && [ -d /run/systemd/system ] && SYSTEMD=1
WEB_PORT="$(grep -E '^DOCKLINER_PORT=' "$INSTALL_DIR/.env" | tail -n1 | cut -d= -f2 | tr -d '\r"' || true)"
WEB_PORT="${WEB_PORT:-50021}"
wait_healthy() {
  local i good=0
  for i in $(seq $(( ${DOCKLINER_WAIT:-90} / 2 ))); do
    if python3 -c 'import sys, urllib.request as u; u.build_opener(u.ProxyHandler({})).open(sys.argv[1], timeout=3)' \
       "http://127.0.0.1:$WEB_PORT/api/ping" 2>/dev/null; then
      good=$((good + 1)); [ "$good" -ge 3 ] && return 0  # it has to stay up, not just answer once
    else good=0; fi
    sleep 2
  done
  return 1
}
if [ "$SYSTEMD" -eq 1 ] && [ -f "/etc/systemd/system/$SERVICE_NAME.service" ]; then
  ok "Service $SERVICE_NAME exists; leaving it as it is"
  systemctl is-active --quiet "$SERVICE_NAME" || systemctl start "$SERVICE_NAME" || warn "It could not be started; see 'journalctl -u $SERVICE_NAME'"
elif [ "$SYSTEMD" -eq 1 ]; then
  header "Installing systemd service: $SERVICE_NAME"
  DOCKER_GROUP=""; getent group docker >/dev/null && DOCKER_GROUP="Group=docker"
  cat > "$TMP/$SERVICE_NAME.service" <<EOF
[Unit]
Description=DockLiner deployment manager
After=network.target

[Service]
Type=simple
User=root
$DOCKER_GROUP
WorkingDirectory=$INSTALL_DIR
Environment="PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
Environment="DOCKLINER_SERVICE=$SERVICE_NAME"
Environment="DOCKLINER_ENV_FILE=$INSTALL_DIR/.env"
ExecStart=python3 $INSTALL_DIR/main.py
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF
  NEW_SERVICE=1
  run "Installing service file" install -m 644 "$TMP/$SERVICE_NAME.service" "/etc/systemd/system/$SERVICE_NAME.service"
  run "Reloading systemd" systemctl daemon-reload
  run "Enabling $SERVICE_NAME" systemctl enable "$SERVICE_NAME"
  run "Starting service" systemctl restart "$SERVICE_NAME"
  run "Testing that DockLiner answers on port $WEB_PORT" wait_healthy
else
  warn "systemd not detected; skipping service installation"
  run "Testing that DockLiner can be loaded" python3 -c "import app.main"
  info "To start manually: python3 $INSTALL_DIR/main.py"
fi

# --- 8. Done ------------------------------------------------------------------
printf "\n%b===============================================%b\n" "$BOLD" "$RESET"
ok "DockLiner setup complete"
info "Install dir : $INSTALL_DIR"
info "Config file : $INSTALL_DIR/.env"
info "Service     : $SERVICE_NAME"
if [ "$SYSTEMD" -eq 1 ]; then
  info "Status      : systemctl status $SERVICE_NAME"
  info "Logs        : journalctl -u $SERVICE_NAME -f"
fi
info "Web UI      : http://$(hostname -I 2>/dev/null | awk '{print $1}' || echo 127.0.0.1):$WEB_PORT"
[ "$NEW_DIR" -eq 0 ] || info "Default user: root / qwer.1234"
printf "%b===============================================%b\n" "$BOLD" "$RESET"
[ "$NEW_DIR" -eq 0 ] || warn "Change the default password in Settings → Password after first login."
