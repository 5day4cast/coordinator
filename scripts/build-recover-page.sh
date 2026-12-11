#!/usr/bin/env bash
# Build the single-file guided recovery page (`5day4cast-recovery.html`) with
# inline hand-written CSS/JS and the base64-embedded recovery-only WASM module.
#
# Usage: scripts/build-recover-page.sh <out-dir> [<recover-wasm-dir-or-file>]
set -euo pipefail

out=${1:?usage: scripts/build-recover-page.sh <out-dir> [<recover-wasm-dir-or-file>]}
root=$(cd "$(dirname "$0")/.." && pwd)
page_src="$root/crates/coordinator-recover-wasm/page"

mkdir -p "$out"

if [ -n "${2:-}" ]; then
  if [ -d "$2" ]; then
    wasm_file="$2/coordinator_recover_wasm.wasm"
  else
    wasm_file="$2"
  fi
else
  tmp_wasm=$(mktemp -d)
  trap 'rm -rf "$tmp_wasm"' EXIT
  "$root/scripts/build-recover-wasm.sh" "$tmp_wasm"
  wasm_file="$tmp_wasm/coordinator_recover_wasm.wasm"
fi

version=${RECOVERY_VERSION:-$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$root/Cargo.toml" | head -n 1)}
commit=${RECOVERY_COMMIT:-$(git -C "$root" rev-parse HEAD 2>/dev/null || echo "unknown")}

python3 "$root/scripts/assemble-recover-page.py" \
  --template "$page_src/template.html" \
  --css "$page_src/recover.css" \
  --js "$page_src/recover.js" \
  --wasm "$wasm_file" \
  --version "$version" \
  --commit "$commit" \
  --output "$out/5day4cast-recovery.html"

(cd "$out" && sha256sum 5day4cast-recovery.html > SHA256SUMS)
echo "Recovery page in $out/5day4cast-recovery.html"
