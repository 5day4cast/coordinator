# Fund recovery records

A player's money sits in an Arkade escrow before kickoff and in a DLC after it. Both can be spent without the coordinator, but only with data that until now lived in the coordinator's database: the wallet seed blob, the entry id the entry key is derived from, the escrow's scripts, the ticket preimage, and the signed contract.

The coordinator therefore publishes that data to Nostr relays as it changes, and offers each player a recovery file with the same contents. With their nsec and either the relays or the file, a player can recover every entry with a recovery tool, without the coordinator, its database or Keymeld.

The shared format is fixed in the recovery spec (kept with the recovery tool); this page describes what the coordinator publishes and why it is safe to publish.

## Configuration

Off by default. In the coordinator's settings file:

```toml
[recovery]
enabled = true
# wss:// relays the records go to. Empty keeps the records for the recovery file only.
relays = ["wss://relay.example.org", "wss://nos.lol", "wss://relay.damus.io"]
# Signs and encrypts the records, and nothing else. Created on first start.
key_file = "./creds/coordinator_recovery_key.pem"
# Delete a record from the relays once the money it describes is settled (see Retention).
delete_settled = true
# Days a record stays on the relays after its money is settled.
settled_retention_days = 7
```

- The recovery key is not the coordinator's market-maker key, and the coordinator refuses to start if `key_file` names `coordinator_settings.private_key_file`.
- Every relay in `relays` must accept kind 30078 and kind 5 (NIP-09 deletions) signed by the recovery key. A relay that refuses kind 5 keeps settled records until it prunes them itself, and the deletions keep being retried every five minutes.
- Players find their records by this key: back the file up with the other credentials, and give every instance of one deployment (both blue/green slots) the same file. A new key starts a new set of records; the old ones stay readable with the old key's public key.
- `GET /api/v1/recovery/info` returns the key's public key, the network and the relays, and 404 while recovery is off.

## What is published

Every event is kind 30078 (NIP-78), replaceable by its `d` tag, and signed by the recovery key.

| Event | `d` tag | Other tags | Content |
| --- | --- | --- | --- |
| Wallet backup | `<blind>:wallet` | `["b", <blind>]` | NIP-44 to the player: the `users.encrypted_bitcoin_private_key` blob, unchanged |
| Entry record | `<blind>:entry:<entry_id>` | `["b", <blind>]` | NIP-44 to the player: the entry's record (below) |
| Competition contract | `competition:<id>` (and `competition:<id>:part:<n>`) | `["c", <id>]` | Plain JSON: contract parameters, signed contract, funding outpoint, oracle, attestation |

`blind = hex(sha256("coordinator-recovery/v1" || coordinator_pubkey || user_pubkey))`, both keys as 32-byte x-only keys. Only someone who knows the player's pubkey and the coordinator's recovery pubkey can compute it, and no event carries a `p` tag.

### Entry records

An entry record holds the competition and entry ids, the entry's public key, its status (`ticketed`, `escrowed`, `paid`, `in_contract`, `won`, `lost`, `refunded`, `settled`), and:

- `escrow`: the Arkade escrow's leaf scripts in leaf order, its refund locktime `T`, exit and unilateral refund delays, the Arkade server's key and URL, and the escrow VTXO once funded.
- `ticket`: the ticket hash, and its preimage once the payment settled (the player learned it by paying).
- `contract`: the funding outpoint, the player's index, the sha256 of the contract parameters as dlctix serializes them, the player's pruned contract signatures (dlctix `pruned_signatures`), and the relative locktime.

The entry key and the payout preimage are never in a record. The recovery tool derives both from the wallet seed, the network and the entry id.

A record is rebuilt whenever its competition, entries, tickets or payouts change, and published again only when its contents changed. A ticket whose entry is not submitted yet gets a record as soon as its payout policy names the entry id, so an escrow paid before the entry is submitted is covered.

### Competition contract

Published once the contract is signed, and again when the attestation is known. It is the same data `GET /api/v1/competitions/{id}` serves. A content over 60 KB is gzipped and base64 encoded (`"encoding": "gzip+base64"`); if that is still over 60 KB, `competition:<id>` holds a manifest with `"parts": N` and no data, and `competition:<id>:part:1` to `:part:N` hold the data in order. A pool of 20 players paying 2 places has 381 outcomes and 800 win conditions; its contract event is about 250 KB as JSON and 130 KB gzipped, so it goes out as a manifest and 3 parts. Each player's own record carries only their 39 outcome and 40 split signatures: about 13 KB, under 20 KB encrypted.

## The recovery file

The Payouts page has a "Download recovery file" link. The file is served by `GET /api/v1/recovery/kit`, which needs the player's NIP-98 signature and only ever reads that player's records.

Version 2 carries the full signed kind-30078 Nostr events (wallet, entries, and competitions), so any recovery tool can recover without a relay or publish the events straight to another relay:

```json
{ "type": "coordinator-recovery-kit", "v": 2, "network": "signet", "created_at": 0,
  "coordinator_pubkey": "hex", "user_pubkey": "hex", "relays": ["wss://..."],
  "events": [ { "id": "...", "pubkey": "...", "created_at": 0, "kind": 30078, "tags": [], "content": "...", "sig": "..." } ] }
```

The recovery file never holds a password-sealed `nsec` or a username: without the player's `nsec`, it reveals only which competitions the player entered. `coordinator-recover` reads both v2 and v1 recovery files (v1 stored `wallet`, `entries`, and `competitions` payloads without the signed event envelopes).

The wallet and entries are the same ciphertexts as the events, so the file is safe to store anywhere: without the nsec it reveals only which competitions the player entered. It is built from the records the coordinator last published, so it is current to within a few seconds.

Where the nsec is shown once at sign-up, one line tells the player that the nsec and this file (or the relays) are all they need.

## Publishing

A background task, under a worker lease so one instance publishes at a time, reads the competitions changed since its last look every 5 seconds, plus a few competitions and wallets per tick from a full pass. The full pass starts at launch, which backfills records for competitions created before this ran, and repeats every 30 minutes.

New versions wait in the `recovery_outbox` table. Each event is offered to every relay that has not taken it yet, at most 50 per tick; a refusal or an unreachable relay is retried after a minute, doubling up to five minutes. After 8 attempts an event that at least one relay took is not offered again to a relay that refuses it; one no relay took keeps being retried every five minutes, and so does one waiting for a relay that cannot be reached, however long it is down. A relay that could not be reached is tried again once a minute, and the events due for it meanwhile count as failed without a connection. When it answers again, every event waiting out a retry is offered at once, and so is every one when the coordinator starts, so a relay outage does not leave a backlog waiting on old retries. Events not tried yet go out before retries, so new versions do not queue behind a relay that is down. Remove a relay that is gone for good from `[recovery].relays`: until then every event waits for it. Nothing in the entry, kickoff, payout or refund paths waits for this task or for a relay.

Metrics:

- `coordinator_recovery_relay_publishes_total{result="accepted"|"failed"}`: events offered to a relay, by result.
- `coordinator_recovery_outbox_depth`: events not yet taken by every relay, deletions included.
- `coordinator_recovery_records_live{kind="wallet"|"entry"|"competition"}`: records kept on the relays.
- `coordinator_recovery_records_settled{kind}`: live records whose money is settled, waiting out the grace period.
- `coordinator_recovery_deletions_total{kind}`: deletions every relay took.
- `coordinator_recovery_relay_missing{relay}`: live records a relay has not taken; a republish to it brings this to 0.
- `coordinator_recovery_republish_queued_total`: records an operator queued again.

The record gauges are read about once a minute. The outbox table is additive: an older coordinator running beside a newer one ignores it, and the retention columns are kept so that it neither offers a retired record again nor leaves a live one out of a recovery file.

### Adding a relay

A relay added to `[recovery].relays` receives new versions only: records that every other relay took before it was added are not offered to it. To backfill it:

1. Add the relay to `[recovery].relays` (and to `recovery-defaults.json`, so the next release's tools read from it) and restart the coordinators. `GET /api/v1/recovery/info` lists it.
2. Republish to it, from the Services page ("Republish" on its row), or:

   ```sh
   coordinator admin recovery status
   coordinator admin recovery republish --relay wss://relay.example.org --yes
   ```

   or `POST /api/v1/admin/recovery/republish` with `{"relays": ["wss://relay.example.org"]}`. No `--relay` (an empty list) republishes to every relay.
3. Watch `coordinator admin recovery status` or `coordinator_recovery_relay_missing{relay="wss://relay.example.org"}` fall to 0.

A republish forgets that the named relays took each live record, along with its attempts and retry delay, and makes the records due 20 every 5 seconds, wallets first and then newest first, so new versions keep going out meanwhile; a restart or a relay coming back does not undo that pace. A relay that already holds a record answers it as a duplicate, which counts as taken. Retired records are not sent again. Use the same for a relay that lost its data.

## Retention

Records are kept only while a player could need them. Once the money a record describes is settled, it stays on the relays for `settled_retention_days` (7 by default), then the coordinator publishes a NIP-09 deletion for it and stops publishing it.

- **Entry record**: settled once its competition is over (completed, or cancelled before its contract was funded) and none of the entry's money can still move: no Lightning payment held and not cancelled, no on-chain escrow left unreclaimed, no funded Arkade escrow that neither a batch spent into the contract nor a refund returned (a written-off refund leaves the escrow to the player, so it counts as held), no winner still owed (`owed_winners` neither settled nor claimed on chain), and no payout held for an operator. A record whose ticket went to another player is settled once its competition is over.
- **Competition contract** (and its parts): settled once the competition is over and every entry record of it is.
- **Wallet backup**: settled once its player has no entry record whose money is not. A player who never entered is settled from the first look, so their wallet backup is deleted after the grace period too.

The publisher notes when each record is first found settled (`recovery_outbox.settled_at`) on every look at its competition: on any change to the competition's entries, tickets or payouts, and every half hour for competitions not completed, completed ones with records not yet found settled, and ones with a winner still owed or a payout held. About once a minute it retires up to 200 records settled for longer than the grace period whose current version every relay took. Each gets a kind 5 event signed by the recovery key:

```json
{ "kind": 5, "content": "settled",
  "tags": [["e", "<id of the record's current version>"],
           ["a", "30078:<recovery pubkey>:<d tag>"],
           ["k", "30078"]] }
```

The `a` tag deletes every version up to the deletion's `created_at`, as NIP-09 asks; the `e` tag names the version the relays hold, for relays that act only on `e` tags (nostr-rs-relay hides the event). The deletion goes through the outbox like any event and its `created_at` follows the record's. A retired record is left out of the recovery file and is not published again, unless its money moves again (a winner turns up owed, an operator reopens a competition): then a new version is published after the deletion, and the player's wallet backup with it. `delete_settled = false` keeps every record.

For the relay this means:

- It must accept kind 5 from the recovery key, alongside kind 30078.
- Deletion bounds what it serves, not what it stores: nostr-rs-relay only hides deleted events, and keeps deletion events. Prune hidden events and kind 5 events older than the grace period plus a margin. Do not prune live kind 30078 events by age: a record of a long-running competition, an unrefunded escrow or an owed winner can stay live for months, and the coordinator republishes a record only when it changes or on a republish.

## Threat model

- Relays see the recovery key's events, their sizes and times, blind tags and ciphertext. They cannot tell which player an entry or wallet event belongs to, or link two players' events, without the player's pubkey. Events of one player share a blind tag, so a relay can count one player's entries and see when they change.
- Entry records are NIP-44 v2 between the recovery key and the player. Anyone holding the recovery key can read them, so it is as sensitive as the database, which holds the same data.
- The ticket preimage is published only after the player paid, when they hold it already.
- The wallet blob is the one the browser stored at sign-up, encrypted to the player's nsec. Publishing it adds no exposure beyond a relay seeing a second ciphertext of it.
- Competition events are public data the API already serves; the contract names entry keys but no Nostr identities.
- A relay can drop or withhold events. Several relays and the downloadable file cover that.
- Deletions reveal when a player's records stopped mattering, which their timing already showed; they carry no more than the `d` tag the record had. A relay cannot forge an event: every event is signed by the recovery key, whose public key the tool takes from the file or `/api/v1/recovery/info`.

## Recovering without the coordinator

With only their nsec, or the recovery file and their nsec, a player can find every entry and move its money without the coordinator, its database or Keymeld. Two tools share one core (`crates/coordinator-recover`):

- **The recovery page**: served by the coordinator at `/recover`, and released as a single reproducible offline-capable HTML file (`5day4cast-recovery.html`) that works anywhere once the coordinator is gone. See [`docs/RECOVERY_AUDIT.md`](RECOVERY_AUDIT.md) for hash verification, Nix reproducible builds, and WASM/script audit steps.
- **The CLI**, `coordinator-recover`, released for Linux (x86_64, aarch64) and macOS. It also handles Arkade escrows, which the page cannot.

### What it reads

1. The player's records: kind 30078 events by the coordinator's recovery key, tagged `["b", blind]`, from the relays the recovery file names, plus `--relays` or else the relays this build carries (below). `blind = sha256("coordinator-recovery/v1" || coordinator_pubkey || user_pubkey)`. The recovery file holds the same ciphertexts.
2. The wallet seed: the record is NIP-44 from the recovery key to the player; inside it, the browser wallet's backup is NIP-44 from the player to themselves. Entry keys and payout preimages are derived from the seed, the network and the entry id, exactly as the browser wallet derives them.
3. Each competition's contract (tag `["c", id]`), whole, gzipped, or as a manifest and parts.
4. The oracle's attestation: from the competition record, the oracle's Nostr record (kind 30078, `d` = `oracle:<event id>`, see noaa-oracle's `docs/NOSTR.md`), or the oracle's API (`--oracle`). Any value is accepted only if it opens one of the contract's locking points, so where it came from does not matter.
5. Chain state from any Esplora API: mempool.space on mainnet and Mutinynet's on signet by default (`--esplora`).

Nothing is signed for an entry unless the key derived from the seed is the key its record names, and the contract has that key as a player with this wallet's payout hash. Every contract signature this player relies on is verified before it is used.

### The CLI

```sh
coordinator-recover inspect                                   # nsec only, with this build's keys and relays
coordinator-recover --kit coordinator-recovery-npub1….json inspect
coordinator-recover --network signet --coordinator-pubkey <hex> inspect
coordinator-recover claim --to bc1q… [--fee-rate 5] [--ticket-preimage <hex>] [--dry-run]
coordinator-recover claim --to bc1q… --fee-utxo <txid>:<vout> [--fee-change bc1q…]   # key from COORDINATOR_RECOVER_FEE_KEY
coordinator-recover refund-escrow --entry <id> --to <ark address> [--dry-run]
coordinator-recover unroll --entry <id> [--to bc1q…] [--fee-utxo …] [--dry-run]
```

The nsec comes from `--nsec`, `COORDINATOR_RECOVER_NSEC`, or a prompt that does not echo it. It is never printed.

**Whose records, on which network.** The coordinator's recovery pubkey comes from `--coordinator-pubkey`, else the recovery file, else the keys this build carries (below); `GET /api/v1/recovery/info` serves it while the coordinator is up. The network comes from `--network`, else the recovery file, else the player's own records: with no flag the tool tries each built-in key, keeps the one that has records for this nsec, and takes the network those records name, so a Mutinynet player need not pass `--network signet`. If the records name more than one network, it asks for `--network`.

- **`inspect`**: per entry, where the money is (escrow VTXO, funding output, outcome or split output, spent), what can be done now, and when the next step opens, by block height (with about how long that is, from the chain's recent block times) or time. It warns when the market maker's reclaim (`2·delta` blocks after an outcome or split transaction confirms) is near or open.
- **`claim`**: broadcasts, skipping what is already on chain, the outcome transaction (the attestation adapts its signature) or, past the event's expiry, the expiry transaction (equal shares); then the split transaction with the player's ticket preimage; then the win transaction, signed with the entry key, to `--to`. The split's input waits `delta` blocks after the outcome (or expiry) transaction confirms, and the win's `delta` blocks after the split confirms, and nodes refuse either before that. So each run broadcasts only what nodes take now and says from which block the next step opens; run it again then. It also says by when a step must confirm: an attested outcome transaction before the contract's expiry, when the expiry transaction becomes valid; the split and the win before the market maker's reclaim opens. One entry's failure does not stop the others; the run then ends with an error naming them. `--dry-run` prints the raw transactions instead.
- **`refund-escrow`**: from the refund locktime `T` on, moves the whole escrow through its refund leaf with the Arkade server's signature to the player's Ark address. If the VTXO has expired and been swept, it registers a recovery intent instead and signs the batch that pays it.
- **`unroll`**: without the Arkade server's cooperation, puts the escrow on chain and then sweeps it through the player's own leaf once its delay has passed.

#### Built-in coordinator keys and relays

A release carries the coordinator's recovery keys and relays, so a player needs nothing but their nsec. They are committed in [`crates/coordinator-recover/recovery-defaults.json`](../crates/coordinator-recover/recovery-defaults.json) and compiled into the CLI and the recovery page, like the browser wallet's Keymeld measurements, and every release's `RELEASE.json` records the file's sha256:

```json
{
  "coordinator_pubkeys": { "signet": "<the recovery key's hex x-only pubkey or npub>" },
  "relays": ["wss://relay.example.org", "wss://nos.lol"]
}
```

This release carries the signet (Mutinynet) recovery key that `https://5day4cast.com/api/v1/recovery/info` serves, its own relay (`wss://5day4cast.com/relay`), and three public relays (`wss://nos.lol`, `wss://relay.primal.net`, and `wss://relay.snort.social`) that accept 60 KB kind-30078 contract parts, `#b`/`#c` tag queries, and kind-5 deletions.

- `coordinator_pubkeys`: the recovery key by network (`bitcoin`, `signet` for Mutinynet, `testnet4`, `regtest`), exactly as `GET /api/v1/recovery/info` returns it. List a key only once that coordinator publishes records with it, and keep a retired key listed while its records may still be needed.
- `relays`: `wss://` relays to read records from when the recovery file and `--relays` name none. List the relays the coordinator publishes to (`[recovery].relays`), so the tool reads where records are written; the oracle's Nostr relays should overlap them, for attestations.
- The crate's tests parse the file, so a malformed key, an unknown network, a second key for one network or a non-`wss://` relay fails CI before a release.
- `--coordinator-pubkey` and `--relays` override them; a recovery file adds its own relays. The recovery page uses them when its form and the file name none.

#### Fee bumping

Contracts built with dlctix 0.2's anchors (every competition created with the default contract options) carry a 240 sat pay-to-anchor output on every outcome, expiry and split transaction. Those transactions still pay the contract's fee rate and relay on their own; in a fee spike, a child spending the anchor can pay for both (CPFP). Contracts built before anchors cannot be bumped: the tool says each of their transactions "has no anchor and cannot be fee bumped", and never uses a fee coin on them.

**The CLI.** When a transaction it is about to broadcast, or one already in the mempool and not yet confirmed, has an anchor and pays less than the claim's fee rate on its own, `claim` builds a child that spends the anchor and a coin of the player's, so that the two together pay the rate, and broadcasts them as a package through Esplora's `POST /txs/package`, or one after the other where the Esplora has none.

- **The rate.** `--fee-rate` if given; otherwise Esplora's six-block estimate, or its next-block estimate when the step's deadline is within six blocks (or two hours, for the expiry). The final win transaction pays the same rate.
- **The coin.** `--fee-utxo <txid>:<vout>` and its private key in WIF, from `COORDINATOR_RECOVER_FEE_KEY` (or `--fee-key`, which leaves it in the shell history). The coin must be confirmed and pay that key's P2WPKH address or its single-key P2TR address (BIP 86, no script tree), as single-key wallets make them. The tool reads the coin's value and script from Esplora, refuses a spent or unconfirmed coin or a key that does not match, and never prints the key. Use a small coin set aside for this: the key signs only the child's own input. One coin pays for one child; give `--fee-utxo` again (or comma separated) for more, all paying the same key.
- **The change.** By default back to the coin's own address, so the same key pays for the next child once it confirms; `--fee-change <address>` sends it elsewhere. The anchor's 240 sats go with it.
- `--dry-run` prints each child after its parent instead of broadcasting either.
- An anchor has no key, so anyone may attach a large low-rate child to it (pinning). Bump early, well before the deadline the tool prints.

`unroll` uses the same coin to pay for each Arkade virtual transaction, which pays no fee and has a zero-value anchor. Those are TRUC (version 3) transactions, so the child is version 3 too, and the pair must go out as a package.

The recovery page says which transactions have an anchor and which are waiting in the mempool, but builds no child: it holds no coin of the player's. Use the CLI for that.

**The coordinator.** Settlement bumps the outcome, expiry and split transactions it broadcast itself, from its LND wallet, as `[cpfp_settings]` says (on by default):

```toml
[cpfp_settings]
enabled = true
after_secs = 1800          # wait this long after broadcasting before a bump
conf_target = 6            # the estimate a bump aims for, in blocks
urgent_conf_target = 1     # ...near a deadline:
urgent_within_secs = 21600 # an attested outcome transaction within 6 h of the contract's expiry
max_fee_percent = 10       # no child pays more than this share of what its parent spends
```

- Each settlement step of a competition whose outcome, expiry or split transaction is out and unconfirmed looks at it, at most every two minutes. Only an anchored transaction that has waited `after_secs` is considered.
- The target is the local fee estimate for `conf_target` blocks, with the margin settlement adds to every time-critical transaction. An attested outcome transaction within `urgent_within_secs` of the contract's expiry, or past it, aims for `urgent_conf_target`: from the expiry on, the pre-signed expiry transaction is valid too and could take its place. A transaction that already pays the target is left alone.
- The child spends the anchor and the smallest confirmed wallet coin that covers it, leased while the child is built so a funding transaction cannot take it, and pays its change to a new wallet address. LND signs the coin; the anchor needs no signature.
- A transaction is bumped again only once the target is a quarter above its last bump, so the new child can replace the old one. No child pays more than `max_fee_percent` of the value its parent spends; past that it pays the rate that budget allows, and if that is no more than the parent pays, nothing.
- An outcome or expiry transaction the mempool lost is broadcast again first. One below the mempool's minimum fee needs a package (`bitcoin-cli submitpackage`), which LND cannot send; that is reported as `parent_rejected`.
- Metrics: `coordinator_cpfp_bumps_total{tx="outcome"|"expiry"|"split", result="broadcast"|"capped"|"over_budget"|"no_coin"|"parent_rejected"|"failed"}` and `coordinator_cpfp_fees_sat_total`. Alert on any `no_coin`, `parent_rejected` or `failed`: the wallet needs a confirmed coin of about (parent + 200 vB) × the estimate, plus 1,000 sats.
- Spending a P2A anchor is standard from Bitcoin Core 28 on; LND's chain backend must relay it.

#### What the CLI cannot do yet

- **Fee bumping contracts without anchors.** Contracts built before anchors have outcome, expiry and split transactions that pay the fee rate fixed at signing and no anchor output; nobody can bump them, and the tool says so for each one. The win and unroll sweep transactions are the player's own and can be signed again at a higher `--fee-rate`.
- **On-chain refunds of a live escrow.** A live VTXO is refunded offchain to an Ark address; leaving Arkade from there is any Arkade wallet's offboard. (Offboarding directly needs a forfeit through the refund leaf in a batch, which is not built.)
- **Unroll without arkd.** The escrow's virtual transactions come from arkd's indexer; the records do not carry them. With arkd down, an escrow can be unrolled only if its ancestry was saved elsewhere.
- **Unroll fees without a fee coin.** Without `--fee-utxo`, the tool prints each virtual transaction and its anchor, and the child comes from the player's own wallet (for example `bitcoin-cli submitpackage`).

### The recovery page

The page does the DLC flows of the CLI (find records, inspect, build and broadcast the outcome or expiry, split and win transactions) and Arkade escrow refunds in the browser, with the same step timing. Without a coordinator key or relays in its form or the recovery file, it uses the ones the release was built with. The page's script only fetches what the WASM module asks for and shows its answers; the nsec goes into the module and the form field is cleared.

On the coordinator, `/recover` is a server-rendered shell around `recover.js` and the minimal recovery-only WASM module. Its Content-Security-Policy is the public pages' own, except that it may connect to any `https:` or `wss:` origin, for the relays, Esplora, Arkade server, and Google Drive API the player chooses.

### Google Drive encrypted recovery key backup

Players may optionally back up their recovery key (`nsec`) to their own Google Drive as a visible file named `5day4cast recovery key (encrypted).json`.

- **Browser-only, zero third-party script.** The browser opens a hand-written Google OAuth 2.0 redirect flow with scope `https://www.googleapis.com/auth/drive.file` (touching only files created by this app) and calls the Google Drive REST API directly with `fetch`. The coordinator never receives the Google identity, OAuth token, backup passphrase, or recovery key, and stores nothing new.
- **Fresh seal.** Inside WebAssembly, the recovery key is encrypted with `XChaCha20-Poly1305` under a key derived from the player's backup passphrase via `scrypt` (`N=2^20`, `r=2`, `p=1`, 256 MiB memory) with a fresh 32-byte random salt and 24-byte random nonce on every backup. The file stores format version, scrypt parameters, salt, nonce, ciphertext, `npub`, and a short recovery note; it never carries a username or reuses the login vault blob.
- **Threat model.** This backup is as strong as the player's Google account and backup passphrase together. An attacker needs both access to the Google Drive file and the backup passphrase. A player who picks a weak passphrase and loses control of their Google account loses their recovery key; the browser therefore checks passphrase length and refuses common passwords, and password manager / local download / copy remain available for players who do not want Google Drive.
- **Privacy.** Google learns which Google accounts authorize the 5day4cast OAuth client and when the encrypted file is written or read, though Google cannot decrypt the recovery key without the backup passphrase.
- **Account password changes.** The Google Drive backup does not follow account password changes. If a password-account player reused their account password as their backup passphrase, the Drive file still opens with the old passphrase until they write a new backup.
- **Recovery.** Both `5day4cast-recovery.html` (and `/recover`) and `coordinator-recover --drive-backup <file>` unseal `5day4cast recovery key (encrypted).json` locally with the backup passphrase. Hosted origins can fetch the file from Google Drive after Google sign-in; opened from disk (`file://`), the player downloads the file from Google Drive and selects it locally.

### Passkeys (WebAuthn PRF)

Players can sign up, log in, and recover on `5day4cast.com` with a discoverable passkey using the WebAuthn PRF extension.

- **How it works.** At sign-up the browser generates a fresh Nostr key (`nsec`), places the 32-byte x-only public key in the passkey's `user.id`, evaluates the passkey PRF extension with `sha256("5day4cast-passkey-prf-v1")`, and seals the `nsec` with `XChaCha20-Poly1305` under an `HKDF-SHA256` key derived from the 32-byte PRF output inside WebAssembly. The account registers through the standard key-only path (`POST /api/v1/users/register`), and the sealed copy is stored at the coordinator (readable by public key via `GET /api/v1/users/passkey/{pubkey}`) and published as a plain-JSON `<blind>:key` recovery record (and embedded in v2 recovery files) following the wallet record's retention. Multiple passkeys for one account each store their own sealed copy of the same `nsec`.
- **Login and recovery without server WebAuthn checks.** On login, the passkey tap returns `userHandle` (the 32-byte public key) and the PRF output; the browser fetches the sealed copy, unseals `nsec` inside WebAssembly, and signs all API requests with NIP-98 as usual. On `5day4cast.com/recover`, `"Use my passkey"` generates a local challenge in the page, finds `<blind>:key` on the relays or in a recovery file, and unseals `nsec` inside the recovery WASM module with no coordinator participation.
- **Pre-first-paid-entry backup gate.** Passkey sign-up completes in one tap, but before a passkey account can pay for its first competition entry it must save its `nsec` one way (encrypted Google Drive backup preselected by default, or password manager / local download / copy). Both the entry form and `POST /api/v1/competitions/{id}/ticket` enforce this gate.
- **Threat model.**
  - The sealed `nsec` in `<blind>:key` and `GET /api/v1/users/passkey/{pubkey}` is public; its confidentiality is as strong as the passkey's 32-byte PRF secret.
  - A passkey trusts whoever controls `5day4cast.com`: any page served on `5day4cast.com` can ask the browser for a passkey tap and obtain the PRF output to unseal the key. Operators must keep the domain registered years ahead with a registrar lock, and on a shutdown keep the static recovery page up on `5day4cast.com` until every contract has expired.
  - On another origin (such as a second-origin mirror) or opened from disk (`file://`), passkeys cannot be used; the recovery page hides the passkey button there and explains why.
  - A passkey that did not sync and was on a lost device is gone, and a lost domain makes the passkey unusable; the player's saved `nsec` (saved before their first paid entry) covers both cases.


#### Hosting it anywhere

Each release has `coordinator-recover-page-<version>.tar.gz`: `index.html`, `recover.js`, `recover.css`, Bulma and the WASM package in `pkg/`, with checksums. To build it from source:

```sh
scripts/build-recover-page.sh out/recover            # builds the WASM package too
scripts/build-recover-page.sh out/recover wasm-pkg   # or reuses one
```

Serve the directory from any static host: GitHub Pages, IPFS, an S3 bucket, or `python3 -m http.server` on the player's own machine. Browsers will not load the module from a `file://` page. The page sets its own Content-Security-Policy in a `<meta>` tag, so no server configuration is needed.
