#!/usr/bin/env bash
# Copyright 2026 Crosstalk (https://getcrosstalk.app)
# Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.
# Signs the downloads in dist/, so that computers with Crosstalk install them by themselves. Run on a Mac.
#
#   deploy/release.sh key     once: make the key and keep it in this Mac's keychain
#   deploy/release.sh sign    for each release, after deploy/package.sh
#
# The private key stays in the keychain, which asks you before each use. Never copy it to a server.
set -euo pipefail
cd "$(dirname "$0")/.."
item="Crosstalk release key"

case "${1:-}" in
key)
  if security find-generic-password -s "$item" >/dev/null 2>&1; then
    echo "There is already a key in this keychain, called \"$item\"."
    exit 1
  fi
  cargo build -q --release --locked
  made=$(target/release/crosstalk release new-key)
  # Given on standard input, so it never shows in a list of running programs. With -T "" no program may read it unasked.
  printf 'add-generic-password -a crosstalk -s "%s" -T "" -w %s\n' "$item" "$(sed -n 1p <<<"$made")" | security -i
  security find-generic-password -s "$item" >/dev/null 2>&1 || { echo "The keychain did not take the key. Nothing was changed."; exit 1; }
  sed -n 2p <<<"$made" >> src/release.pub
  echo "Done. The private key is in your keychain as \"$item\". The public key is in src/release.pub: commit it."
  echo "Keep a copy of the private key in a password manager. Without it, everyone has to install the next version by hand."
  ;;
sign)
  cargo build -q --release --locked
  version=$(target/release/crosstalk --version | cut -d' ' -f2)
  [ "$(dist/crosstalk --version)" = "crosstalk $version" ] || { echo "dist/ is not version $version. Run deploy/package.sh first."; exit 1; }
  # Without the key inside, the people who install this version would never get another one.
  for f in dist/crosstalk dist/crosstalk.exe; do
    grep -qaF "$(tail -n 1 src/release.pub)" "$f" || { echo "$f was built before the key was made. Run deploy/package.sh again."; exit 1; }
  done
  security find-generic-password -s "$item" -w | target/release/crosstalk release sign dist "$version"
  echo "Signed $version. Upload everything in dist/, with RELEASE and RELEASE.sig last."
  ;;
*)
  sed -n 4,9p "$0"
  exit 1
  ;;
esac
