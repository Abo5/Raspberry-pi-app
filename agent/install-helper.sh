#!/usr/bin/env bash
# Raspberry App — privileged helper installer.  MUST be run with sudo, ON the Pi,
# and only after ./install.sh.
#
#   sudo ./install-helper.sh                 # install for the invoking user
#   sudo ./install-helper.sh --user pi       # install for another local user
#
# What this grants, stated plainly: the helper runs as root and will execute the
# commands you have marked `privileged = true` in /etc/raspberry-agent/agent.toml
# — and nothing else. It accepts an action *id* over a local socket, looks the
# command up in its own root-owned copy of the allow-list, and refuses anything
# not on it. It never accepts a command string from the network or from the Agent.
#
# The blast radius is exactly the set of commands in that file, so read it before
# you start the service, and keep it root-owned.
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "This installer needs root (it installs a root service): sudo $0" >&2
  exit 1
fi

TARGET_USER="${SUDO_USER:-}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --user) TARGET_USER="$2"; shift 2 ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) echo "unknown arg: $1"; exit 1 ;;
  esac
done

if [[ -z "$TARGET_USER" ]]; then
  echo "Cannot tell which user runs the Agent. Pass --user <name>." >&2
  exit 1
fi
if ! id -u "$TARGET_USER" >/dev/null 2>&1; then
  echo "No such user: $TARGET_USER" >&2
  exit 1
fi
TARGET_UID="$(id -u "$TARGET_USER")"

HERE="$(cd "$(dirname "$0")" && pwd)"
SRC="$HERE/target/release/raspberry-agent-helper"
if [[ ! -f "$SRC" ]]; then
  echo "→ building the helper…"
  # Built as the Agent's user so it uses their rustup toolchain, not root's.
  su - "$TARGET_USER" -c "cd '$HERE' && cargo build --release --bin raspberry-agent-helper" \
    || { echo "Build failed. Run ./install.sh as $TARGET_USER first." >&2; exit 1; }
fi

GROUP="raspberry-agent"
CONFIG_DIR="/etc/raspberry-agent"
CONFIG="$CONFIG_DIR/agent.toml"
STATE_DIR="/var/lib/raspberry-agent"
DEST="/usr/local/lib/raspberry-agent/raspberry-agent-helper"

# 1) a group that gates the socket, with the Agent's user in it
getent group "$GROUP" >/dev/null || groupadd --system "$GROUP"
id -nG "$TARGET_USER" | tr ' ' '\n' | grep -qx "$GROUP" || usermod -aG "$GROUP" "$TARGET_USER"

# 2) the binary, root-owned and not writable by the Agent's user
install -d -m 0755 "$(dirname "$DEST")"
install -o root -g root -m 0755 "$SRC" "$DEST"

# 3) the helper's OWN copy of the allow-list. If the user already has one, copy it
#    in as a starting point; otherwise let the helper write its defaults.
install -d -m 0755 "$CONFIG_DIR"
install -d -o root -g "$GROUP" -m 0750 "$STATE_DIR"
if [[ ! -f "$CONFIG" ]]; then
  USER_CONFIG="$(getent passwd "$TARGET_USER" | cut -d: -f6)/.config/raspberry-agent/agent.toml"
  if [[ -f "$USER_CONFIG" ]]; then
    install -o root -g root -m 0644 "$USER_CONFIG" "$CONFIG"
    echo "→ seeded $CONFIG from $TARGET_USER's config — review it now."
  else
    echo "→ no config found; the helper will write its defaults to $CONFIG on first start."
  fi
fi

# 4) the unit. RuntimeDirectory gives us /run/raspberry-agent owned root:GROUP,
#    which is what actually restricts who can reach the socket.
cat > /etc/systemd/system/raspberry-agent-helper.service <<UNIT
[Unit]
Description=Raspberry App Agent — privileged action helper
Documentation=file://$CONFIG

[Service]
Type=simple
ExecStart=$DEST
Environment=AGENT_CONFIG=$CONFIG
Environment=AGENT_STATE_DIR=$STATE_DIR
Environment=AGENT_HELPER_SOCKET=/run/raspberry-agent/helper.sock
Environment=AGENT_HELPER_AUDIT=$STATE_DIR/helper-audit.log
Environment=AGENT_HELPER_GROUP=$GROUP
# Only the Agent's user may talk to it, checked via SO_PEERCRED as well as the
# directory permissions.
Environment=AGENT_HELPER_UID=$TARGET_UID
RuntimeDirectory=raspberry-agent
RuntimeDirectoryMode=0750
Group=$GROUP
Restart=on-failure
RestartSec=3
# It must stay able to reboot the machine and run apt, so the sandbox is
# deliberately light. The real boundary is the allow-list, not this.
NoNewPrivileges=no
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
UNIT

systemctl daemon-reload
systemctl enable --now raspberry-agent-helper

echo
echo "  ✅ Privileged helper installed and running."
echo "     Allow-list: $CONFIG   (root-owned — the only place privileged commands come from)"
echo "     Socket:     /run/raspberry-agent/helper.sock  (root:$GROUP, 0660, uid $TARGET_UID only)"
echo "     Audit log:  $STATE_DIR/helper-audit.log"
echo "     Logs:       journalctl -u raspberry-agent-helper -f"
echo
echo "  ⚠  $TARGET_USER was added to the '$GROUP' group. Log out and back in (or"
echo "     reboot) for that to take effect, then restart the Agent:"
echo "       systemctl --user restart raspberry-agent"
echo
echo "  To revoke: sudo systemctl disable --now raspberry-agent-helper"
echo
