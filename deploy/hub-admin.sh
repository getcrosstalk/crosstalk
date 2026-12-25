#!/usr/bin/env bash
# Copyright 2026 Crosstalk (https://getcrosstalk.app)
# Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.
# Invite or revoke people. Run on the server.
#   deploy/hub-admin.sh invite sam --url https://crosstalk.example.com
#   deploy/hub-admin.sh revoke sam
# Runs as the service's own user so the database keeps the right owner.
set -euo pipefail
exec sudo systemd-run --quiet --pipe --wait --collect \
  -p DynamicUser=yes -p User=crosstalk-hub -p StateDirectory=crosstalk -p StateDirectoryMode=0700 \
  /usr/local/bin/crosstalk hub "$@" --data /var/lib/crosstalk
