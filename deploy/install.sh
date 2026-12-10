#!/bin/sh
# Install fand, fanctl and fanbot on the Orange Pi. Run as root from the
# repository root after `cargo build --release`.
set -eu
BIN=${BIN:-target/release}

for b in fand fanctl fanbot; do
    [ -x "$BIN/$b" ] || { echo "missing $BIN/$b - build first" >&2; exit 1; }
done

groupadd -f fan
install -m 755 "$BIN/fand" "$BIN/fanctl" "$BIN/fanbot" /usr/local/bin/
install -D -m 755 deploy/fan-failsafe.sh /usr/local/lib/fand/fan-failsafe.sh
install -d -m 755 /etc/fand /etc/fanbot
[ -e /etc/fand/fand.toml ] || install -m 644 deploy/fand.toml /etc/fand/fand.toml
[ -e /etc/fanbot/fanbot.toml ] || install -m 644 deploy/fanbot.toml /etc/fanbot/fanbot.toml
install -m 644 deploy/fand.service deploy/fanbot.service /etc/systemd/system/
systemctl daemon-reload

cat <<EOF
Installed. Next:
  1. sudo usermod -aG fan \$USER     (then log out and in, to use fanctl without sudo)
  2. sudo systemctl enable --now fand && fanctl status
  3. Telegram bot:
       echo 'YOUR_BOT_TOKEN' | sudo tee /etc/fanbot/token >/dev/null && sudo chmod 600 /etc/fanbot/token
       edit /etc/fanbot/fanbot.toml (allowed_users)
       sudo systemctl enable --now fanbot
EOF
