#!/usr/bin/env bash
# Copyright 2026 Crosstalk (https://getcrosstalk.app)
# Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.
# Run on the server, from a copy of this folder. Builds the hub and runs it as a
# systemd service on 127.0.0.1:8787. HTTPS is set up separately.
set -euo pipefail
cd "$(dirname "$0")/.."

command -v systemctl >/dev/null || { echo "This needs a Linux server with systemd"; exit 1; }
command -v cc >/dev/null || { echo "Install a C compiler first: sudo apt install build-essential"; exit 1; }
command -v cargo >/dev/null || { echo "Install Rust first: https://rustup.rs"; exit 1; }

cargo build --release --locked
sudo install -m 755 target/release/crosstalk /usr/local/bin/crosstalk

sudo tee /etc/systemd/system/crosstalk-hub.service >/dev/null <<'UNIT'
[Unit]
Description=Crosstalk hub
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/crosstalk hub serve --listen 127.0.0.1:8787 --data /var/lib/crosstalk
# Settings, including any sign-in secret. Keep the file readable only by root.
EnvironmentFile=-/etc/crosstalk/hub.env
DynamicUser=yes
StateDirectory=crosstalk
StateDirectoryMode=0700
Restart=always
RestartSec=3
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
MemoryMax=300M

[Install]
WantedBy=multi-user.target
UNIT

sudo systemctl daemon-reload
sudo systemctl enable crosstalk-hub
sudo systemctl restart crosstalk-hub

curl -fsS --retry 15 --retry-delay 1 --retry-connrefused http://127.0.0.1:8787/health && echo " - hub is running"
