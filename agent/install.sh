#!/usr/bin/env bash
# Raspberry App — Agent installer (run ON the Pi).
# Builds (or uses a provided binary), installs a systemd --user service, starts
# it, and prints the connection details for the app.
#
#   ./install.sh                       # build from source, then install
#   ./install.sh --binary /path/agent  # install a pre-built (e.g. cross-compiled) binary
#   ./install.sh --bind 0.0.0.0:8443 --interval 5
#
# This installs the *unprivileged* Agent only. Actions marked `privileged = true`
# in agent.toml (reboot, apt upgrade, …) additionally need the root helper:
#   sudo ./install-helper.sh
# Until then those actions are reported as unavailable, with the reason — they
# are never silently skipped.
set -euo pipefail

BINARY=""
BIND="0.0.0.0:8443"
INTERVAL="5"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) BINARY="$2"; shift 2 ;;
    --bind) BIND="$2"; shift 2 ;;
    --interval) INTERVAL="$2"; shift 2 ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    *) echo "unknown arg: $1"; exit 1 ;;
  esac
done

HERE="$(cd "$(dirname "$0")" && pwd)"
BIN_DIR="$HOME/.local/bin"
UNIT_DIR="$HOME/.config/systemd/user"
DEST="$BIN_DIR/raspberry-agent"
HELPER_SRC="$HERE/target/release/raspberry-agent-helper"
mkdir -p "$BIN_DIR" "$UNIT_DIR"

# 1) obtain the binaries
if [[ -n "$BINARY" ]]; then
  echo "→ using provided binary: $BINARY"
  install -m 0755 "$BINARY" "$DEST"
else
  echo "→ building release binaries (this can take a few minutes on a Pi)…"
  if ! command -v cargo >/dev/null 2>&1; then
    # shellcheck disable=SC1090
    [ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env" || {
      echo "cargo not found. Install Rust: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y"
      exit 1
    }
  fi
  ( cd "$HERE" && cargo build --release )
  install -m 0755 "$HERE/target/release/raspberry-agent" "$DEST"
fi

# 2) starter agent.toml, if the operator has none yet. The Agent would write one
#    itself on first run; doing it here means the actions are visible before the
#    service starts.
CONFIG_DIR="$HOME/.config/raspberry-agent"
mkdir -p "$CONFIG_DIR"
CONFIG="$CONFIG_DIR/agent.toml"

# 3) stable token (kept across restarts). Reuse an existing one if present.
STATE_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/raspberry-agent"
mkdir -p "$STATE_DIR"
TOKEN_FILE="$STATE_DIR/token"
# Older installs kept the token under ~/.config; migrate it rather than issuing a
# new one, which would silently break an already-paired phone.
LEGACY_TOKEN_FILE="$CONFIG_DIR/token"
if [[ ! -f "$TOKEN_FILE" && -f "$LEGACY_TOKEN_FILE" ]]; then
  mv "$LEGACY_TOKEN_FILE" "$TOKEN_FILE"
  echo "→ migrated the existing pairing token to $TOKEN_FILE"
fi
if [[ -f "$TOKEN_FILE" ]]; then
  TOKEN="$(cat "$TOKEN_FILE")"
else
  TOKEN="$(LC_ALL=C tr -dc 'A-HJ-NP-Z2-9' </dev/urandom | head -c 24)"
  echo "$TOKEN" > "$TOKEN_FILE"; chmod 600 "$TOKEN_FILE"
fi

# 4) systemd --user unit
cat > "$UNIT_DIR/raspberry-agent.service" <<UNIT
[Unit]
Description=Raspberry App Agent
After=network-online.target

[Service]
ExecStart=$DEST
Environment=AGENT_BIND=$BIND
Environment=AGENT_INTERVAL_S=$INTERVAL
Environment=AGENT_TOKEN=$TOKEN
Environment=AGENT_CONFIG=$CONFIG
Environment=AGENT_STATE_DIR=$STATE_DIR
Restart=on-failure
RestartSec=3
# Modest hardening. Deliberately not ProtectSystem=strict: the shell channel
# spawns a login shell that expects a normal /usr (planning/05-AGENT.md §4).
NoNewPrivileges=yes
PrivateTmp=yes

[Install]
WantedBy=default.target
UNIT

# 5) enable + start (linger so it runs without an active login)
loginctl enable-linger "$USER" >/dev/null 2>&1 || true
systemctl --user daemon-reload
systemctl --user enable --now raspberry-agent

# 6) print connection details
PORT="${BIND##*:}"
IP="$(hostname -I 2>/dev/null | awk '{print $1}')"
echo
echo "  ✅ Agent installed and running."
echo "  In the app:  add a device → \"Connect to a Pi on my network\""
echo "     IP:    ${IP:-<this-pi-ip>}"
echo "     Port:  $PORT"
echo "     Token: $TOKEN"
echo
echo "  Config:  $CONFIG   (edit the [[actions]] and [[rules]]; it hot-reloads)"
echo "  History: $STATE_DIR/metrics.db"
echo "  Logs:    journalctl --user -u raspberry-agent -f"
if [[ -f "$HELPER_SRC" ]]; then
  echo
  echo "  For the privileged actions (reboot, apt upgrade, …):  sudo $HERE/install-helper.sh"
fi
echo
