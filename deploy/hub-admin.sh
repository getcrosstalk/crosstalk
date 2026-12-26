#!/usr/bin/env bash
# Copyright 2026 Crosstalk (https://getcrosstalk.app)
# Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.
# Manage the people on this server. Run on the server.
#   deploy/hub-admin.sh invite sam --url https://crosstalk.example.com
#   deploy/hub-admin.sh people
#   deploy/hub-admin.sh role sam admin
#   deploy/hub-admin.sh roles
#   deploy/hub-admin.sh reports
#   deploy/hub-admin.sh suspend sam
#   deploy/hub-admin.sh revoke sam
#   deploy/hub-admin.sh rules joining approval
# Runs as the service's own user so the database keeps the right owner.
set -euo pipefail
exec sudo systemd-run --quiet --pipe --wait --collect \
  -p DynamicUser=yes -p User=crosstalk-hub -p StateDirectory=crosstalk -p StateDirectoryMode=0700 \
  /usr/local/bin/crosstalk hub "$@" --data /var/lib/crosstalk
