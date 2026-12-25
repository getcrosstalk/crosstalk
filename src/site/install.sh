#!/bin/sh
# Copyright 2026 Crosstalk (https://getcrosstalk.app)
# Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.
# Installs or updates the crosstalk program for this user. No administrator rights needed.
# Usage: sh install.sh
set -eu
from="{{site}}/download"
dir="$HOME/.local/bin"

if [ "$(uname -s)" != Darwin ]; then
  echo "This installer is for Mac. On Windows use {{site}}/install.ps1. On Linux, build from source." >&2
  exit 1
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# The time makes sure no cache on the way answers with an older copy.
curl -fsSL "$from/crosstalk-mac.tar.gz?$(date +%s)" -o "$tmp/crosstalk-mac.tar.gz"
curl -fsSL "$from/SHA256SUMS" -o "$tmp/SHA256SUMS"
cd "$tmp"
grep ' crosstalk-mac.tar.gz$' SHA256SUMS > wanted || { echo "no checksum for this download" >&2; exit 1; }
shasum -a 256 -c wanted >/dev/null 2>&1 || { echo "checksum does not match; nothing was installed" >&2; exit 1; }
tar -xzf crosstalk-mac.tar.gz crosstalk

mkdir -p "$dir"
chmod 755 crosstalk
mv crosstalk "$dir/crosstalk"
# Already in use on this computer: restart it on the new version.
if "$dir/crosstalk" safeguard >/dev/null 2>&1; then "$dir/crosstalk" autostart on >/dev/null; fi

"$dir/crosstalk" --version
echo "$dir/crosstalk"
