#!/usr/bin/env bash
# Build the recovery-only WASM module (`coordinator-recover-wasm`):
# no wasm-bindgen, one host import (`env.random_bytes`), optimized with wasm-opt.
#
# Usage: scripts/build-recover-wasm.sh <out-dir>
set -euo pipefail

out=${1:?usage: scripts/build-recover-wasm.sh <out-dir>}
root=$(cd "$(dirname "$0")/.." && pwd)
target_dir=${CARGO_TARGET_DIR:-$root/target}

mkdir -p "$out"
cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustc_sysroot=$(rustc --print sysroot)
repro_flags="--remap-path-prefix=$root=/src --remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$rustc_sysroot=/rustc -C debuginfo=0"
CARGO_INCREMENTAL=0 \
RUSTFLAGS="${RUSTFLAGS:-} --cfg getrandom_backend=\"custom\" $repro_flags" \
  cargo build --locked --manifest-path "$root/Cargo.toml" \
  --profile wasm-release --target wasm32-unknown-unknown -p coordinator-recover-wasm

cp "$target_dir/wasm32-unknown-unknown/wasm-release/coordinator_recover_wasm.wasm" \
  "$out/coordinator_recover_wasm.wasm"

if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -Oz --strip-debug --strip-producers --strip-dwarf \
    --enable-bulk-memory --enable-nontrapping-float-to-int \
    --enable-sign-ext --enable-mutable-globals --enable-reference-types \
    --enable-multivalue \
    "$out/coordinator_recover_wasm.wasm" -o "$out/coordinator_recover_wasm.wasm"
fi
