#!/usr/bin/env bash
# Copyright 2026 Crosstalk (https://getcrosstalk.app)
# Licensed under the PolyForm Shield License 1.0.0. See LICENSE.md and NOTICE.
# Builds the downloads for Mac and Windows into dist/. Run on a Mac with Rust and mingw-w64.
set -euo pipefail
cd "$(dirname "$0")/.."
mac=(aarch64-apple-darwin x86_64-apple-darwin) win=x86_64-pc-windows-gnu

python3 deploy/notices.py --check

# Keeps this computer's folder names out of the programs.
S=$'\x1f'
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$PWD=crosstalk${S}--remap-path-prefix=$HOME/.cargo=cargo${S}--remap-path-prefix=$HOME=home"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc MACOSX_DEPLOYMENT_TARGET=11.0
targets=("${mac[@]}" $win)
cargo build -q --release --locked --no-default-features "${targets[@]/#/--target=}" --target-dir target/dist

mkdir -p dist
lipo -create -output dist/crosstalk target/dist/{aarch64,x86_64}-apple-darwin/release/crosstalk
codesign -s - --force dist/crosstalk 2>/dev/null
cp target/dist/$win/release/crosstalk.exe dist/
for f in dist/crosstalk dist/crosstalk.exe; do
  if strings "$f" | grep -qi -- "$(id -un)"; then echo "$f contains your user name"; exit 1; fi
done
COPYFILE_DISABLE=1 tar --no-xattrs -czf dist/crosstalk-mac.tar.gz -C dist crosstalk
(cd dist && shasum -a 256 crosstalk-mac.tar.gz crosstalk.exe > SHA256SUMS)
ls -l dist
