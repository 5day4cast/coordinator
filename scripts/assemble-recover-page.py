#!/usr/bin/env python3
"""Assemble the single-file guided recovery page (`5day4cast-recovery.html`).

Embeds hand-written CSS, hand-written JS, and the recovery-only WASM binary
(`coordinator_recover_wasm.wasm`, base64-encoded), computes the SHA-256 CSP
hash for the inline `<script>`, and enforces auditor invariants (`fetch` and
`WebSocket` each appear exactly once in the script).
"""

import argparse
import base64
import hashlib
import re
import sys
from pathlib import Path


def assemble(
    template_path: Path,
    css_path: Path,
    js_path: Path,
    wasm_path: Path,
    version: str,
    commit: str,
    output_path: Path,
) -> str:
    template = template_path.read_text(encoding="utf-8")
    css = css_path.read_text(encoding="utf-8").strip()
    js_src = js_path.read_text(encoding="utf-8")
    wasm_bytes = wasm_path.read_bytes()

    if not wasm_bytes:
        raise ValueError(f"empty WASM binary: {wasm_path}")

    # Auditor invariants on the unminified hand-written script.
    fetch_count = len(re.findall(r"\bfetch\b", js_src))
    ws_count = len(re.findall(r"\bWebSocket\b", js_src))
    if fetch_count != 1:
        raise ValueError(f"auditor invariant violated: expected 1 `fetch` in {js_path}, found {fetch_count}")
    if ws_count != 1:
        raise ValueError(f"auditor invariant violated: expected 1 `WebSocket` in {js_path}, found {ws_count}")
    if "</script>" in js_src.lower():
        raise ValueError(f"inline script must not contain </script>: {js_path}")

    wasm_b64 = base64.b64encode(wasm_bytes).decode("ascii")
    if "__WASM_BASE64__" not in js_src:
        raise ValueError(f"missing __WASM_BASE64__ placeholder in {js_path}")
    script = js_src.replace("__WASM_BASE64__", wasm_b64, 1)

    script_sha256 = base64.b64encode(hashlib.sha256(script.encode("utf-8")).digest()).decode("ascii")

    html = template
    replacements = {
        "__SCRIPT_SHA256__": script_sha256,
        "__CSS__": css,
        "__VERSION__": version,
        "__COMMIT__": commit,
        "__SCRIPT__": script,
    }
    for key, value in replacements.items():
        if key not in html:
            raise ValueError(f"missing {key} placeholder in {template_path}")
        html = html.replace(key, value, 1)

    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(html, encoding="utf-8", newline="\n")
    return hashlib.sha256(output_path.read_bytes()).hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--template", type=Path, required=True)
    parser.add_argument("--css", type=Path, required=True)
    parser.add_argument("--js", type=Path, required=True)
    parser.add_argument("--wasm", type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    digest = assemble(
        args.template,
        args.css,
        args.js,
        args.wasm,
        args.version,
        args.commit,
        args.output,
    )
    print(f"{digest}  {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
