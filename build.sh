#!/usr/bin/env bash
# 构建流程：源码 -> cargo-horizon-mod 产物 -> std 符号对齐 -> SDK 校验器。
set -euo pipefail

ROOT=/home/user/Doubao/chats/38457306144666114
SRC=$ROOT/chunk-dummy-mod
S=$ROOT/sdkfinal/sdk-tree/target/mod-build/standalone/chunk_dummy
DELIVER=$ROOT/chunk_dummy.hmod

mkdir -p "$S/src"
rm -f "$S/src"/*.rs
cp "$SRC/src/"*.rs "$S/src/"
cp "$SRC/horizon-mod.toml" "$S/"
if [[ -f "$SRC/icon.png" ]]; then
  cp "$SRC/icon.png" "$S/icon.png"
fi
sed -E \
  -e 's#(horizon-mod-api = \{ path = ")[^"]*#\1../../../../crates/horizon-mod-api#' \
  -e 's#(horizon-core = \{ path = ")[^"]*#\1../../../../crates/horizon-core#' \
  "$SRC/Cargo.toml" > "$S/Cargo.toml"

export PATH=/home/user/.rustup/toolchains/1.99.1-x86_64-unknown-linux-gnu/bin:$PATH
cd "$S"
"$ROOT/sdkfinal/sdk-tree/target/fast/cargo-horizon-mod" build --wasm

python3 "$SRC/tools/realign_std.py" \
  "$S/target/horizon-mod/chunk_dummy.hmod" \
  "$DELIVER"

cd "$ROOT/sdkfinal"
python3 tools/verify_mod.py "$DELIVER" --lock sdk-lock.json --std-dir std

mkdir -p "$SRC/target/horizon-mod"
cp "$DELIVER" "$SRC/target/horizon-mod/chunk_dummy.hmod"
echo "ok: $DELIVER"
