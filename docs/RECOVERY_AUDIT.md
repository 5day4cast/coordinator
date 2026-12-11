# Auditing the Single-File Recovery Tool (`5day4cast-recovery.html`)

`5day4cast-recovery.html` is a single, self-contained HTML file that lets a player inspect their
5day4cast entries, claim DLC payouts, and refund Arkade escrows without the coordinator, its
database, or Keymeld. Because the player pastes or loads their recovery key (`nsec`) into this
file, it is designed to be short, readable, reproducible bit-for-bit, and auditable without a
JavaScript toolchain.

## 1. Check the file hash against a signed release

Every release attaches `5day4cast-recovery.html` and `5day4cast-recovery.html.sha256`, publishes
the SHA-256 hash in the GitHub release notes, and records it in the signed Git tag annotation:

```bash
# Verify the signed release tag:
git tag -v vX.Y.Z

# Compare your downloaded file against the published SHA-256:
sha256sum 5day4cast-recovery.html
# or on macOS:
shasum -a 256 5day4cast-recovery.html
```

## 2. Rebuild bit-for-bit with Nix

The flake output `.#recovery-page` builds `5day4cast-recovery.html` from pinned inputs
(`flake.lock` and `Cargo.lock`) with deterministic path remapping (`--remap-path-prefix`),
incremental compilation disabled (`CARGO_INCREMENTAL=0`), stripped debug/producer sections
(`wasm-opt -Oz --strip-debug --strip-producers --strip-dwarf`), and the exact commit SHA embedded
in the footer:

```bash
nix build github:5day4cast/coordinator/vX.Y.Z#recovery-page
sha256sum result/5day4cast-recovery.html
```

The resulting SHA-256 must match the downloaded `5day4cast-recovery.html` byte for byte.

You can also verify determinism directly from a local checkout:

```bash
CARGO_TARGET_DIR=/tmp/repro-1 scripts/build-recover-wasm.sh /tmp/repro-wasm-1
scripts/build-recover-page.sh /tmp/repro-page-1 /tmp/repro-wasm-1

CARGO_TARGET_DIR=/tmp/repro-2 scripts/build-recover-wasm.sh /tmp/repro-wasm-2
scripts/build-recover-page.sh /tmp/repro-page-2 /tmp/repro-wasm-2

sha256sum /tmp/repro-page-1/5day4cast-recovery.html /tmp/repro-page-2/5day4cast-recovery.html
```

CI runs this two-build comparison on every pull request in the `Build WASM` job.

## 3. Inspect the embedded WebAssembly module's imports

The embedded module (`coordinator-recover-wasm`) does not use `wasm-bindgen`, `js-sys`, or
`web-sys`. It has **no network, storage, or DOM imports** — only a single randomness import from
the host (`env.random_bytes`).

Extract the embedded `.wasm` from any `5day4cast-recovery.html` and list its imports:

```bash
python3 -c '
import base64, re, sys
html = open(sys.argv[1], "r", encoding="utf-8").read()
m = re.search(r"const WASM_BASE64 = \"([A-Za-z0-9+/=]+)\";", html)
assert m, "WASM_BASE64 not found"
open("/tmp/extracted.wasm", "wb").write(base64.b64decode(m.group(1)))
' 5day4cast-recovery.html

wasm-objdump -x /tmp/extracted.wasm | sed -n '/^Import\[/,/^Function\[/p'
```

Expected output:

- Exactly **1 import**: `func[0] sig=0 <env.random_bytes> <- env.random_bytes`
- Exports: `memory`, `alloc`, `free`, `call`
- Zero `__wbindgen_*` symbols or imports

You can also run the automated module verifier:

```bash
node crates/coordinator-recover-wasm/tests/verify-wasm.mjs /tmp/extracted.wasm
```

## 4. What the inline script may and may not do

The script (`crates/coordinator-recover-wasm/page/recover.js`) is hand-written, unminified, and
bundled with zero frameworks or third-party scripts.

### Enforced static invariants

- **Strict Content-Security-Policy:**
  `default-src 'none'; script-src 'sha256-<hash>' 'wasm-unsafe-eval'; style-src 'unsafe-inline'; connect-src https: wss:; base-uri 'none'; form-action 'none'`
  The script hash in the `<meta>` CSP tag matches the exact SHA-256 of the single inline `<script>`.
- **Zero external resources:** no external `<script>`, `<link>`, `<img>`, or font requests.
- **Single HTTP sink (`fetch`):** the token `fetch` appears **once** in the entire script, inside
  `network.http(...)`, which records every request's time, method, host, purpose, and status in
  the visible **Network request log**.
- **Single WebSocket sink (`WebSocket`):** the token `WebSocket` appears **once** in the entire
  script, inside `network.relayQuery(...)`, which also logs every relay connection in the visible
  request log.

### Allowed outbound traffic

The page may connect only to:
1. **Nostr relays** (`wss://`) to query the player's encrypted recovery events (`#b` tag),
   competition contracts (`#c` tag), and oracle attestations.
2. **Oracle API** (`https://4casttruth.win` or user-configured override) to fetch signed
   attestation events when not already present on relays.
3. **Esplora API** (`https://mempool.space/api` on mainnet, `https://mutinynet.com/api` on
   Mutinynet, or user-configured override) to read chain tip / tx status / outspends and — only
   after an explicit click — broadcast signed Bitcoin transactions (`Content-Type: text/plain`).
4. **Arkade server** (`https://arkade.computer` on mainnet, `https://mutinynet.arkade.sh` on
   Mutinynet, or the escrow record's URL / user override) to inspect escrow VTXO state and — only
   after an explicit click — submit and finalize signed Arkade refunds or swept recovery batches.

### Prohibited behavior

- **Never transmits secrets:** the player's `nsec`, wallet seed, and derived entry keys stay
  inside the WASM module's linear memory and are never sent over HTTP or WebSocket, logged, or
  written to `localStorage`/`sessionStorage`/cookies. The `#recover-nsec` input is cleared as soon
  as the key is loaded into WASM.
- **Never broadcasts or submits without explicit confirmation:** inspecting entries and clicking
  **Preview transaction** or **Preview refund** never broadcasts a Bitcoin transaction or submits
  an Arkade refund. Submission happens only when the player clicks **Broadcast** or **Submit refund
  to Arkade**.

## 5. Cutting a release tag

Before signing a release tag `vX.Y.Z`, build `5day4cast-recovery.html` with Nix and include its
SHA-256 in the signed tag annotation:

```bash
nix build .#recovery-page
cat result/5day4cast-recovery.html.sha256
git tag -s vX.Y.Z -m "Release vX.Y.Z

5day4cast-recovery.html sha256: <paste hash>"
```
