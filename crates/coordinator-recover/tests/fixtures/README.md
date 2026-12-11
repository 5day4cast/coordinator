# Recovery Record Compatibility Fixtures

Each numbered directory (`v1/`, `v2/`, ...) freezes a set of real signed Nostr recovery events
and a downloadable recovery kit emitted by the coordinator publisher under that format version.

Rules:
- **Never edit an existing version directory** once committed. `coordinator-recover` must keep
  reading and claiming every historical format version players may still hold on relays or disk.
- Whenever the recovery record or kit format changes (for example, kit v2 carrying signed events),
  add a new directory (`v2/`, etc.) and add a corresponding test in `../fixtures.rs`.
- All keys and seeds inside these fixtures are deterministic test-only constants on Signet.
