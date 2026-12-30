#!/usr/bin/env bash
set -euo pipefail

# Install/upgrade HaioPass Server as a systemd service.
# Run from the repository root as root:
#   sudo bash deploy/install.sh
#
# Afterwards log in once, then (re)start the service:
#   sudo haipass-server --config /var/lib/haipass-server login
#   sudo systemctl restart haipass-server

BIN_SRC="${1:-target/release/haipass-server}"
BIN_DST="/usr/local/bin/haipass-server"
CONFIG_DIR="/var/lib/haipass-server"
ENV_DIR="/etc/haipass-server"
ENV_FILE="${ENV_DIR}/env"
UNIT="/etc/systemd/system/haipass-server.service"

if [[ ! -x "$BIN_SRC" ]]; then
  echo "Building release binary..."
  cargo build --release
fi

install -m 755 "$BIN_SRC" "$BIN_DST"
install -d -m 700 "$CONFIG_DIR"
install -d -m 755 "$ENV_DIR"

if [[ ! -f "$ENV_FILE" ]]; then
  cat > "$ENV_FILE" <<'EOF'
HAIPASS_CONFIG_DIR=/var/lib/haipass-server
# HAIO_HTTP_PORT=11032
# HAIO_SOCKS_PORT=11031
# HAIO_BIND=127.0.0.1
# HAIO_BYPASS=example.com,another.example
# HAIO_BYPASS_FILE=/etc/haipass-server/bypass.txt
EOF
  chmod 600 "$ENV_FILE"
fi

install -m 644 deploy/haipass-server.service "$UNIT"
systemctl daemon-reload
systemctl enable haipass-server

echo
echo "Installed ${BIN_DST}."
echo "Next:"
echo "  sudo ${BIN_DST} --config ${CONFIG_DIR} login"
echo "  sudo systemctl start haipass-server"
echo "  systemctl status haipass-server"
