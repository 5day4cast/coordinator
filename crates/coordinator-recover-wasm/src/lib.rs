//! Minimal recovery-only WebAssembly module wrapping [`coordinator_recover::Session`].
//!
//! No `wasm-bindgen`, no browser wallet, no Keymeld, and no I/O:
//! - Single host import on `wasm32`: `env.random_bytes(ptr, len) -> i32`.
//! - Three exported functions beside linear `memory`: `alloc`, `free`, `call`.
//! - JSON UTF-8 bytes in, JSON UTF-8 bytes out (`{"ok": ...}` or `{"err": "..."}`).
//! - The player's nsec, wallet seed, entry keys, and signing stay inside this module.

use std::str::FromStr;

use bitcoin::{Address, FeeRate};
use coordinator_recover::ark_refund::{ArkServerInfo, ArkVtxo, ArkVtxosResponse, BatchRecovery};
use coordinator_recover::chain::Answer;
use coordinator_recover::inspect::EscrowState;
use coordinator_recover::{attestation, defaults, parse_network, spec::Kit, Identity, Session};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;
use zeroize::Zeroize;

/// Most chain lookups the page answers per round, so a hostile record cannot make it fetch
/// without end.
const MAX_QUERIES: usize = 64;

#[derive(Deserialize)]
struct DecryptedItem {
    peer_pubkey: String,
    ciphertext: String,
    plaintext: String,
}

/// JSON command accepted by [`Core::dispatch`] and the exported WASM `call` entry point.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    /// Built-in coordinator recovery key and default relays for `network`.
    Defaults { network: String },
    /// Create (or replace) the active recovery session from `nsec` and `network`.
    Init { nsec: String, network: String },
    /// Create (or replace) the active recovery session from a public key (hex or npub) for
    /// external NIP-44 decryption via a browser NIP-07 extension.
    InitPubkey { pubkey: String, network: String },
    /// Unseal an encrypted Google Drive backup JSON with `passphrase` inside WASM and initialize
    /// the recovery session without exposing the decrypted `nsec` to JS.
    InitDriveBackup {
        backup: Value,
        passphrase: String,
        network: String,
    },
    /// Ciphertexts awaiting external NIP-44 decryption (e.g. `window.nostr.nip44.decrypt`).
    PendingDecryptions,
    /// Supply externally decrypted NIP-44 plaintexts for the active public-key session.
    ProvideDecryptions { items: Vec<DecryptedItem> },
    /// Drop and zeroize the active session.
    Reset,
    /// Change the session's network before `load`.
    SetNetwork { network: String },
    /// Set the coordinator recovery public key (hex or npub).
    SetCoordinator { pubkey: String },
    /// Add a recovery file (JSON string or object); returns `{relays}`.
    AddKit { kit: Value },
    /// Relay filter for this player's wallet and entry records.
    PlayerFilter,
    /// Add relay events (JSON array of Nostr events); returns `{added}`.
    AddEvents { events: Vec<Value> },
    /// Networks named by the loaded player records.
    RecordedNetworks,
    /// Decrypt records found so far; returns `{entries, competition_filter, warnings}`.
    Load,
    /// Attestations still wanted: `[{competition_id, event_id, filters}]`.
    AttestationRequests,
    /// Offer the oracle API's event JSON for a competition; returns `{accepted}`.
    OfferOracleEvent {
        competition_id: String,
        event: Value,
    },
    /// Offer relay events that may hold attestations.
    OfferAttestationEvents { events: Vec<Value> },
    /// Set the chain tip height and median time past.
    SetTip { height: u32, median_time_past: u64 },
    /// Set recent block interval in seconds for ETA estimates.
    SetBlockInterval { seconds: u32 },
    /// Add answers to chain lookups (`[{"tx": ...}, {"outspend": ...}]`).
    AddChain { answers: Vec<Answer> },
    /// Set Arkade escrow state for an entry.
    SetEscrowState {
        entry_id: String,
        state: EscrowState,
    },
    /// Inspect entries at unix timestamp `now`; returns `{reports, missing, warnings}`.
    Inspect { now: u64 },
    /// Plan claim transactions for an entry; returns `{plan, missing}`.
    Claim {
        entry_id: String,
        #[serde(default)]
        address: String,
        fee_rate_sat_vb: f64,
        #[serde(default)]
        ticket_preimage: String,
    },
    /// Entries with funded Arkade escrows to query against arkd's indexer.
    EscrowTargets,
    /// Classify an entry's escrow state from arkd's `/v1/indexer/vtxos` JSON response.
    ApplyEscrowVtxos {
        entry_id: String,
        vtxos: Value,
        now: u64,
    },
    /// Prepare an offchain Arkade refund (or detect a swept VTXO needing batch recovery).
    ArkRefundPrepare {
        entry_id: String,
        destination: String,
        info: Value,
        vtxo: Value,
        now: u64,
    },
    /// Sign server-countersigned checkpoint PSBTs returned by `POST /v1/tx/submit`.
    ArkRefundSignCheckpoints {
        entry_id: String,
        signed_checkpoint_txs: Vec<String>,
    },
    /// Start an Arkade recovery batch for an expired/swept escrow.
    ArkBatchStart {
        entry_id: String,
        destination: String,
        info: Value,
        now: u64,
    },
    /// Record the `intentId` returned by `POST /v1/batch/registerIntent`.
    ArkBatchRegistered { intent_id: String },
    /// Process one SSE event JSON frame from `GET /v1/batch/events`.
    ArkBatchEvent { event: Value },
    /// Verified signed recovery events from the active session, for mirroring to another relay.
    MirrorEvents,
    /// Extract verified signed recovery events from a v2 recovery file without needing an `nsec`.
    KitMirrorEvents { kit: Value },
}

/// Stateful wrapper around one optional [`Session`].
#[derive(Default)]
pub struct Core {
    session: Option<Session>,
    active_batch: Option<BatchRecovery>,
}

impl Core {
    pub fn new() -> Self {
        Self {
            session: None,
            active_batch: None,
        }
    }

    /// Execute one JSON request and return a JSON response (`{"ok": ...}` or `{"err": "..."}`).
    pub fn dispatch(&mut self, request_bytes: &[u8]) -> Vec<u8> {
        let value = match self.dispatch_inner(request_bytes) {
            Ok(ok) => json!({ "ok": ok }),
            Err(err) => json!({ "err": err }),
        };
        serde_json::to_vec(&value)
            .unwrap_or_else(|_| br#"{"err":"failed to serialize response"}"#.to_vec())
    }

    fn session(&self) -> Result<&Session, String> {
        self.session
            .as_ref()
            .ok_or_else(|| "recovery session is not initialized".to_owned())
    }

    fn session_mut(&mut self) -> Result<&mut Session, String> {
        self.session
            .as_mut()
            .ok_or_else(|| "recovery session is not initialized".to_owned())
    }

    fn dispatch_inner(&mut self, request_bytes: &[u8]) -> Result<Value, String> {
        let request: Request =
            serde_json::from_slice(request_bytes).map_err(|e| format!("invalid request: {e}"))?;
        match request {
            Request::Defaults { network } => {
                let network = parse_network(&network).map_err(|e| e.to_string())?;
                let built_in = defaults::built_in();
                Ok(json!({
                    "coordinator_pubkey": built_in.coordinator(network).map(|k| k.to_hex()),
                    "relays": built_in.relays,
                }))
            }
            Request::Init { mut nsec, network } => {
                // Verify the host CSPRNG import is wired and working on wasm32.
                verify_host_rng()?;
                let network = parse_network(&network).map_err(|e| e.to_string())?;
                let identity = Identity::from_nsec(&nsec);
                nsec.zeroize();
                let identity = identity.map_err(|e| e.to_string())?;
                let pubkey = identity.pubkey().to_hex();
                self.session = Some(Session::new(identity, network));
                self.active_batch = None;
                Ok(json!({
                    "pubkey": pubkey,
                    "network": network.to_string(),
                }))
            }
            Request::InitPubkey { pubkey, network } => {
                verify_host_rng()?;
                let network = parse_network(&network).map_err(|e| e.to_string())?;
                let pk = coordinator_recover::spec::parse_pubkey(&pubkey, "user pubkey")
                    .map_err(|e| e.to_string())?;
                let pubkey_hex = pk.to_hex();
                self.session = Some(Session::new(Identity::from_pubkey(pk), network));
                self.active_batch = None;
                Ok(json!({
                    "pubkey": pubkey_hex,
                    "network": network.to_string(),
                }))
            }
            Request::InitDriveBackup {
                backup,
                mut passphrase,
                network,
            } => {
                verify_host_rng()?;
                let network = parse_network(&network).map_err(|e| e.to_string())?;
                let file: coordinator_recover::drive_backup::DriveBackupFile = match backup {
                    Value::String(s) => coordinator_recover::drive_backup::parse_json(&s)?,
                    other => serde_json::from_value(other)
                        .map_err(|e| format!("invalid encrypted backup JSON: {e}"))?,
                };
                let unsealed = coordinator_recover::drive_backup::unseal(&file, &passphrase);
                passphrase.zeroize();
                let nsec = unsealed?;
                let identity = Identity::from_nsec(&nsec).map_err(|e| e.to_string())?;
                let pubkey_hex = identity.pubkey().to_hex();
                self.session = Some(Session::new(identity, network));
                self.active_batch = None;
                Ok(json!({
                    "pubkey": pubkey_hex,
                    "npub": file.npub,
                    "network": network.to_string(),
                }))
            }
            Request::PendingDecryptions => {
                let requests = self.session()?.pending_decryptions();
                Ok(json!({ "requests": requests }))
            }
            Request::ProvideDecryptions { items } => {
                let session = self.session_mut()?;
                let mut accepted = 0usize;
                for mut item in items {
                    let peer =
                        coordinator_recover::spec::parse_pubkey(&item.peer_pubkey, "peer pubkey")
                            .map_err(|e| e.to_string())?;
                    let plaintext = std::mem::take(&mut item.plaintext);
                    session.provide_decrypted(peer, item.ciphertext, plaintext);
                    item.plaintext.zeroize();
                    accepted += 1;
                }
                Ok(json!({ "accepted": accepted }))
            }
            Request::Reset => {
                self.session = None;
                self.active_batch = None;
                Ok(json!(true))
            }
            Request::SetNetwork { network } => {
                let network = parse_network(&network).map_err(|e| e.to_string())?;
                self.session_mut()?.set_network(network);
                Ok(json!(network.to_string()))
            }
            Request::SetCoordinator { pubkey } => {
                let pubkey = coordinator_recover::spec::parse_pubkey(&pubkey, "coordinator pubkey")
                    .map_err(|e| e.to_string())?;
                self.session_mut()?.set_coordinator(pubkey);
                Ok(json!(true))
            }
            Request::AddKit { kit } => {
                let kit_json = match kit {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                let parsed = Kit::parse(&kit_json).map_err(|e| e.to_string())?;
                let session = self.session_mut()?;
                session.add_kit(parsed).map_err(|e| e.to_string())?;
                Ok(json!({ "relays": session.kit_relays() }))
            }
            Request::PlayerFilter => self.session()?.player_filter().map_err(|e| e.to_string()),
            Request::AddEvents { events } => {
                let parsed = parse_events(events);
                let count = parsed.len();
                self.session_mut()?.add_events(parsed);
                Ok(json!({ "added": count }))
            }
            Request::RecordedNetworks => {
                let networks: Vec<String> = self
                    .session()?
                    .recorded_networks()
                    .into_iter()
                    .map(|n| n.to_string())
                    .collect();
                Ok(json!(networks))
            }
            Request::Load => {
                let session = self.session_mut()?;
                session.load().map_err(|e| e.to_string())?;
                Ok(json!({
                    "entries": session.entries().count(),
                    "competition_filter": session.competition_filter(),
                    "warnings": session.warnings,
                }))
            }
            Request::AttestationRequests => {
                let items: Vec<Value> = self
                    .session()?
                    .attestations_wanted()
                    .into_iter()
                    .map(|(competition_id, event_id)| {
                        json!({
                            "competition_id": competition_id,
                            "filters": attestation::relay_filters(&event_id),
                            "event_id": event_id,
                        })
                    })
                    .collect();
                Ok(Value::Array(items))
            }
            Request::OfferOracleEvent {
                competition_id,
                event,
            } => {
                let competition_id = Uuid::parse_str(&competition_id).map_err(|e| e.to_string())?;
                let value = match event {
                    Value::String(s) => {
                        serde_json::from_str::<Value>(&s).map_err(|e| e.to_string())?
                    }
                    other => other,
                };
                let accepted = self
                    .session_mut()?
                    .offer_attestation(competition_id, &attestation::candidates_in_json(&value));
                Ok(json!({ "accepted": accepted }))
            }
            Request::OfferAttestationEvents { events } => {
                let parsed = parse_events(events);
                self.session_mut()?.offer_attestation_events(&parsed);
                Ok(json!(true))
            }
            Request::SetTip {
                height,
                median_time_past,
            } => {
                self.session_mut()?.chain.set_tip(height, median_time_past);
                Ok(json!(true))
            }
            Request::SetBlockInterval { seconds } => {
                self.session_mut()?.chain.set_block_interval(seconds);
                Ok(json!(true))
            }
            Request::AddChain { answers } => {
                let session = self.session_mut()?;
                for answer in answers {
                    session.chain.answer(answer);
                }
                Ok(json!(true))
            }
            Request::SetEscrowState { entry_id, state } => {
                let entry_id = Uuid::parse_str(&entry_id).map_err(|e| e.to_string())?;
                self.session_mut()?.set_escrow_state(entry_id, state);
                Ok(json!(true))
            }
            Request::Inspect { now } => {
                let session = self.session()?;
                let reports: Vec<Value> = session
                    .inspect(now)
                    .into_iter()
                    .map(|report| json!({ "text": report.to_string(), "report": report }))
                    .collect();
                let missing: Vec<_> = session
                    .chain
                    .missing()
                    .into_iter()
                    .take(MAX_QUERIES)
                    .collect();
                Ok(json!({
                    "reports": reports,
                    "missing": missing,
                    "warnings": session.warnings,
                }))
            }
            Request::Claim {
                entry_id,
                address,
                fee_rate_sat_vb,
                ticket_preimage,
            } => {
                let session = self.session()?;
                let entry_id = Uuid::parse_str(&entry_id).map_err(|e| e.to_string())?;
                let destination = match address.trim() {
                    "" => None,
                    addr => Some(
                        Address::from_str(addr)
                            .map_err(|e| format!("{addr}: {e}"))?
                            .require_network(session.network())
                            .map_err(|e| format!("{addr}: {e}"))?
                            .script_pubkey(),
                    ),
                };
                if !fee_rate_sat_vb.is_finite() || fee_rate_sat_vb < 1.0 {
                    return Err("the fee rate must be at least 1 sat/vB".into());
                }
                let fee_rate = FeeRate::from_sat_per_kwu((fee_rate_sat_vb * 250.0).ceil() as u64);
                let preimage = Some(ticket_preimage.trim()).filter(|p| !p.is_empty());
                let plan = session.claim(entry_id, destination, fee_rate, preimage);
                let missing = session.chain.missing();
                if !missing.is_empty() {
                    return Ok(json!({ "plan": null, "missing": missing }));
                }
                let plan = plan.map_err(|e| e.to_string())?;
                let network = session.network();
                let steps = |txs: &[coordinator_recover::ClaimTx]| -> Vec<Value> {
                    txs.iter()
                        .map(|step| {
                            let inputs: Vec<Value> = step
                                .tx
                                .input
                                .iter()
                                .map(|input| {
                                    json!({
                                        "txid": input.previous_output.txid.to_string(),
                                        "vout": input.previous_output.vout,
                                        "sequence": input.sequence.to_consensus_u32(),
                                    })
                                })
                                .collect();
                            let outputs: Vec<Value> = step
                                .tx
                                .output
                                .iter()
                                .map(|output| {
                                    let address =
                                        Address::from_script(&output.script_pubkey, network)
                                            .ok()
                                            .map(|addr| addr.to_string());
                                    json!({
                                        "value_sat": output.value.to_sat(),
                                        "address": address,
                                        "script_pubkey": output.script_pubkey.to_hex_string(),
                                    })
                                })
                                .collect();
                            let fee_sat = match &step.bump {
                                coordinator_recover::fees::BumpStatus::Fixed { fee_sat }
                                | coordinator_recover::fees::BumpStatus::Anchor {
                                    fee_sat, ..
                                } => *fee_sat,
                            };
                            json!({
                                "label": step.label,
                                "txid": step.tx.compute_txid(),
                                "hex": bitcoin::consensus::encode::serialize_hex(&step.tx),
                                "bump": step.bump.describe(),
                                "inputs": inputs,
                                "outputs": outputs,
                                "fee_sat": fee_sat,
                                "vsize": step.tx.vsize(),
                            })
                        })
                        .collect()
                };
                Ok(json!({
                    "plan": {
                        "steps": steps(&plan.txs),
                        "unconfirmed": steps(&plan.unconfirmed),
                        "done": plan.done,
                        "waiting": plan.waiting,
                        "deadline": plan.deadline,
                    },
                    "missing": [],
                }))
            }
            Request::EscrowTargets => {
                let targets = self.session()?.escrow_targets();
                Ok(json!({ "targets": targets }))
            }
            Request::ApplyEscrowVtxos {
                entry_id,
                vtxos,
                now,
            } => {
                let entry_id = Uuid::parse_str(&entry_id).map_err(|e| e.to_string())?;
                let list: Vec<ArkVtxo> = if vtxos.is_array() {
                    serde_json::from_value(vtxos)
                        .map_err(|e| format!("invalid arkd vtxos array: {e}"))?
                } else {
                    let wrapped: ArkVtxosResponse = serde_json::from_value(vtxos)
                        .map_err(|e| format!("invalid arkd vtxos response: {e}"))?;
                    wrapped.vtxos
                };
                let state = self
                    .session_mut()?
                    .apply_escrow_vtxos(entry_id, &list, now)
                    .map_err(|e| e.to_string())?;
                Ok(json!({ "state": state }))
            }
            Request::ArkRefundPrepare {
                entry_id,
                destination,
                info,
                vtxo,
                now,
            } => {
                let entry_id = Uuid::parse_str(&entry_id).map_err(|e| e.to_string())?;
                let info: ArkServerInfo =
                    serde_json::from_value(info).map_err(|e| format!("invalid arkd info: {e}"))?;
                let vtxo: ArkVtxo =
                    serde_json::from_value(vtxo).map_err(|e| format!("invalid arkd vtxo: {e}"))?;
                let prep = self.session()?.prepare_ark_refund(
                    entry_id,
                    &destination,
                    &info,
                    &vtxo,
                    now,
                )?;
                serde_json::to_value(prep).map_err(|e| e.to_string())
            }
            Request::ArkRefundSignCheckpoints {
                entry_id,
                signed_checkpoint_txs,
            } => {
                let entry_id = Uuid::parse_str(&entry_id).map_err(|e| e.to_string())?;
                let final_checkpoint_txs = self
                    .session()?
                    .sign_ark_refund_checkpoints(entry_id, &signed_checkpoint_txs)?;
                Ok(json!({ "final_checkpoint_txs": final_checkpoint_txs }))
            }
            Request::ArkBatchStart {
                entry_id,
                destination,
                info,
                now,
            } => {
                let entry_id = Uuid::parse_str(&entry_id).map_err(|e| e.to_string())?;
                let info: ArkServerInfo =
                    serde_json::from_value(info).map_err(|e| format!("invalid arkd info: {e}"))?;
                let mut secret = [0u8; 32];
                fill_random_bytes(&mut secret)?;
                let result = self.session()?.start_ark_batch_recovery(
                    entry_id,
                    &destination,
                    &info,
                    now,
                    secret,
                );
                secret.zeroize();
                let (batch, reg) = result?;
                self.active_batch = Some(batch);
                serde_json::to_value(reg).map_err(|e| e.to_string())
            }
            Request::ArkBatchRegistered { intent_id } => {
                let batch = self
                    .active_batch
                    .as_mut()
                    .ok_or_else(|| "no active Arkade recovery batch".to_owned())?;
                batch.set_intent_id(intent_id);
                Ok(json!(true))
            }
            Request::ArkBatchEvent { event } => {
                let batch = self
                    .active_batch
                    .as_mut()
                    .ok_or_else(|| "no active Arkade recovery batch".to_owned())?;
                let mut rng_err: Option<String> = None;
                let action = batch.step(&event, &mut |buf| {
                    if rng_err.is_none() {
                        if let Err(err) = fill_random_bytes(buf) {
                            rng_err = Some(err);
                        }
                    }
                })?;
                if let Some(err) = rng_err {
                    return Err(err);
                }
                if matches!(
                    action,
                    coordinator_recover::ark_refund::BatchAction::Finalized { .. }
                ) {
                    self.active_batch = None;
                }
                serde_json::to_value(action).map_err(|e| e.to_string())
            }
            Request::MirrorEvents => {
                let events = self.session()?.mirror_events();
                Ok(json!({ "events": events }))
            }
            Request::KitMirrorEvents { kit } => {
                let text = match kit {
                    Value::String(s) => s,
                    other => serde_json::to_string(&other).map_err(|e| e.to_string())?,
                };
                let parsed = Kit::parse(&text).map_err(|e| e.to_string())?;
                let relays = parsed.relays.clone();
                let events =
                    coordinator_recover::kit_mirror_events(&parsed).map_err(|e| e.to_string())?;
                Ok(json!({ "events": events, "relays": relays }))
            }
        }
    }
}

fn parse_events(values: Vec<Value>) -> Vec<coordinator_recover::Event> {
    // A relay's malformed event is skipped, not fatal.
    values
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect()
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_host_rng() -> Result<(), String> {
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn fill_random_bytes(dest: &mut [u8]) -> Result<(), String> {
    getrandom_02::getrandom(dest).map_err(|e| format!("host randomness failed: {e}"))
}

#[cfg(target_arch = "wasm32")]
fn verify_host_rng() -> Result<(), String> {
    let mut probe = [0u8; 32];
    let rc = fill_random_bytes(&mut probe);
    probe.zeroize();
    rc
}

#[cfg(target_arch = "wasm32")]
fn fill_random_bytes(dest: &mut [u8]) -> Result<(), String> {
    if dest.is_empty() {
        return Ok(());
    }
    let rc = unsafe { wasm_abi::random_bytes(dest.as_mut_ptr(), dest.len()) };
    if rc == 0 {
        Ok(())
    } else {
        Err("host random_bytes failed".into())
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm_abi {
    use std::alloc::{alloc as std_alloc, dealloc as std_dealloc, Layout};
    use std::cell::RefCell;

    use crate::Core;

    #[link(wasm_import_module = "env")]
    extern "C" {
        /// Fill `len` bytes starting at `ptr` with cryptographically secure random bytes.
        /// Returns 0 on success, non-zero on failure.
        pub(crate) fn random_bytes(ptr: *mut u8, len: usize) -> i32;
    }

    /// Custom `getrandom` 0.2 backend routing through `env.random_bytes`.
    fn custom_getrandom_v02(dest: &mut [u8]) -> Result<(), getrandom_02::Error> {
        if dest.is_empty() {
            return Ok(());
        }
        if unsafe { random_bytes(dest.as_mut_ptr(), dest.len()) } == 0 {
            Ok(())
        } else {
            Err(std::num::NonZeroU32::new(getrandom_02::Error::CUSTOM_START)
                .unwrap()
                .into())
        }
    }

    getrandom_02::register_custom_getrandom!(custom_getrandom_v02);

    /// Custom `getrandom` 0.3 backend for `wasm32-unknown-unknown` (enabled with
    /// `RUSTFLAGS='--cfg getrandom_backend="custom"'`), routing all randomness through the single
    /// `env.random_bytes` import so `wasm-bindgen` is never pulled in.
    #[no_mangle]
    unsafe extern "Rust" fn __getrandom_v03_custom(
        dest: *mut u8,
        len: usize,
    ) -> Result<(), getrandom_03::Error> {
        if len == 0 {
            return Ok(());
        }
        if random_bytes(dest, len) == 0 {
            Ok(())
        } else {
            Err(getrandom_03::Error::UNEXPECTED)
        }
    }

    thread_local! {
        static CORE: RefCell<Core> = RefCell::new(Core::new());
    }

    /// Allocate `len` bytes (1-byte aligned) inside linear memory.
    /// Returns a non-null dangling pointer when `len == 0`.
    #[no_mangle]
    pub extern "C" fn alloc(len: usize) -> *mut u8 {
        if len == 0 {
            return 1 as *mut u8;
        }
        let Ok(layout) = Layout::from_size_align(len, 1) else {
            return std::ptr::null_mut();
        };
        unsafe { std_alloc(layout) }
    }

    /// Free a buffer previously returned by `alloc` or `call`.
    #[no_mangle]
    pub unsafe extern "C" fn free(ptr: *mut u8, len: usize) {
        if len == 0 || ptr.is_null() {
            return;
        }
        if let Ok(layout) = Layout::from_size_align(len, 1) {
            std_dealloc(ptr, layout);
        }
    }

    /// Dispatch a UTF-8 JSON request at `(ptr, len)` and return a newly allocated UTF-8 JSON
    /// response packed as `((out_ptr as u64) << 32) | (out_len as u64)`.
    ///
    /// The caller retains ownership of `(ptr, len)` and must call `free(ptr, len)` (after zeroing
    /// any secret bytes) and `free(out_ptr, out_len)` once done reading the response.
    #[no_mangle]
    pub unsafe extern "C" fn call(ptr: *const u8, len: usize) -> u64 {
        let input = if len == 0 || ptr.is_null() {
            &[][..]
        } else {
            std::slice::from_raw_parts(ptr, len)
        };
        let output = CORE.with(|core| core.borrow_mut().dispatch(input));
        let out_len = output.len();
        let out_ptr = alloc(out_len);
        if out_ptr.is_null() {
            return 0;
        }
        if out_len > 0 {
            std::ptr::copy_nonoverlapping(output.as_ptr(), out_ptr, out_len);
        }
        ((out_ptr as u64) << 32) | (out_len as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::key::Secp256k1;
    use bitcoin::secp256k1::SecretKey;
    use bitcoin::{Address, Network, OutPoint, Transaction, Txid};
    use serde::Deserialize;

    fn call(core: &mut Core, req: Value) -> Result<Value, String> {
        let raw = core.dispatch(&serde_json::to_vec(&req).unwrap());
        let resp: Value = serde_json::from_slice(&raw).unwrap();
        if let Some(ok) = resp.get("ok") {
            Ok(ok.clone())
        } else {
            Err(resp["err"].as_str().unwrap_or("unknown error").to_owned())
        }
    }

    #[test]
    fn walks_the_page_flow_without_records() {
        let mut core = Core::new();
        assert!(call(&mut core, json!({"op": "player_filter"})).is_err());

        let init = call(
            &mut core,
            json!({"op": "init", "nsec": "01".repeat(32), "network": "signet"}),
        )
        .unwrap();
        assert_eq!(init["network"], "signet");
        assert!(!init.to_string().contains(&"01".repeat(32)));

        assert!(call(&mut core, json!({"op": "player_filter"})).is_err());
        call(
            &mut core,
            json!({
                "op": "set_coordinator",
                "pubkey": "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
            }),
        )
        .unwrap();
        let filter = call(&mut core, json!({"op": "player_filter"})).unwrap();
        assert_eq!(filter["kinds"], json!([30078]));
        assert_eq!(filter["#b"].as_array().unwrap().len(), 1);

        let added = call(
            &mut core,
            json!({"op": "add_events", "events": [{"not": "an event"}]}),
        )
        .unwrap();
        assert_eq!(added["added"], 0);

        let err = call(&mut core, json!({"op": "load"})).unwrap_err();
        assert!(err.contains("No wallet backup"), "unexpected error: {err}");

        let inspected = call(&mut core, json!({"op": "inspect", "now": 0})).unwrap();
        assert_eq!(inspected["reports"], json!([]));
        assert_eq!(inspected["missing"], json!([]));

        assert!(call(
            &mut core,
            json!({"op": "init", "nsec": "nsec1bad", "network": "signet"})
        )
        .is_err());
        assert!(call(
            &mut core,
            json!({"op": "init", "nsec": "01".repeat(32), "network": "litecoin"})
        )
        .is_err());

        call(&mut core, json!({"op": "reset"})).unwrap();
        assert!(call(&mut core, json!({"op": "player_filter"})).is_err());
    }

    #[test]
    fn offers_the_built_in_relays() {
        let mut core = Core::new();
        let defaults = call(&mut core, json!({"op": "defaults", "network": "signet"})).unwrap();
        assert_eq!(
            defaults["relays"],
            json!(coordinator_recover::defaults::built_in().relays)
        );
        assert!(!defaults["relays"].as_array().unwrap().is_empty());
    }

    #[derive(Deserialize)]
    struct WonFixture {
        label: String,
        entry_id: String,
        funding_outpoint: String,
    }

    #[derive(Deserialize)]
    struct EventsBundle {
        coordinator_pubkey: String,
        player_secret_hex: String,
        network: String,
        escrowed_entry_id: String,
        refund_locktime: u64,
        won_entries: Vec<WonFixture>,
        events: Vec<Value>,
    }

    fn signet_destination() -> String {
        let secp = Secp256k1::new();
        let (key, _) = SecretKey::from_slice(&[0x11u8; 32])
            .unwrap()
            .x_only_public_key(&secp);
        Address::p2tr(&secp, key, None, Network::Signet).to_string()
    }

    fn run_v1_fixture_through_interface(use_kit: bool) {
        let bundle: EventsBundle = serde_json::from_str(include_str!(
            "../../coordinator-recover/tests/fixtures/v1/events.json"
        ))
        .unwrap();
        let kit_json = include_str!("../../coordinator-recover/tests/fixtures/v1/kit.json");

        let mut core = Core::new();
        let init = call(
            &mut core,
            json!({
                "op": "init",
                "nsec": bundle.player_secret_hex,
                "network": bundle.network,
            }),
        )
        .unwrap();
        assert!(!init.to_string().contains(&bundle.player_secret_hex));

        if use_kit {
            let kit_res = call(&mut core, json!({"op": "add_kit", "kit": kit_json})).unwrap();
            assert!(!kit_res["relays"].as_array().unwrap().is_empty());
        } else {
            call(
                &mut core,
                json!({"op": "set_coordinator", "pubkey": bundle.coordinator_pubkey}),
            )
            .unwrap();
            let added = call(
                &mut core,
                json!({"op": "add_events", "events": bundle.events}),
            )
            .unwrap();
            assert_eq!(added["added"], bundle.events.len());
        }

        let loaded = call(&mut core, json!({"op": "load"})).unwrap();
        assert_eq!(loaded["entries"], 1 + bundle.won_entries.len());
        assert_eq!(loaded["warnings"], json!([]));

        call(
            &mut core,
            json!({
                "op": "set_escrow_state",
                "entry_id": bundle.escrowed_entry_id,
                "state": { "kind": "live", "expires_at": bundle.refund_locktime as i64 + 86_400 },
            }),
        )
        .unwrap();

        let mut chain_answers = Vec::new();
        for won in &bundle.won_entries {
            let outpoint: OutPoint = won.funding_outpoint.parse().unwrap();
            chain_answers.push(json!({
                "tx": { "txid": outpoint.txid.to_string(), "status": { "confirmed_height": 900 } }
            }));
            chain_answers.push(json!({
                "outspend": { "outpoint": outpoint.to_string(), "outspend": { "spent_by": null, "confirmed_height": null } }
            }));
        }
        call(
            &mut core,
            json!({"op": "add_chain", "answers": chain_answers}),
        )
        .unwrap();
        call(
            &mut core,
            json!({"op": "set_tip", "height": 1000, "median_time_past": 1_899_990_000}),
        )
        .unwrap();

        let inspected = call(
            &mut core,
            json!({"op": "inspect", "now": bundle.refund_locktime + 1}),
        )
        .unwrap();
        assert_eq!(inspected["warnings"], json!([]));
        assert_eq!(inspected["missing"], json!([]));
        assert_eq!(
            inspected["reports"].as_array().unwrap().len(),
            1 + bundle.won_entries.len()
        );
        // Secret nsec and wallet seed must never appear in any output.
        let inspected_str = inspected.to_string();
        assert!(!inspected_str.contains(&bundle.player_secret_hex));
        assert!(!inspected_str.contains(&"44".repeat(32)));

        let dest = signet_destination();
        for won in &bundle.won_entries {
            let funding: OutPoint = won.funding_outpoint.parse().unwrap();

            // Step 1: outcome tx.
            let c1 = call(
                &mut core,
                json!({
                    "op": "claim",
                    "entry_id": won.entry_id,
                    "address": dest,
                    "fee_rate_sat_vb": 2.0,
                }),
            )
            .unwrap();
            assert_eq!(c1["missing"], json!([]));
            assert_eq!(c1["plan"]["steps"][0]["label"], "outcome");
            let outcome_txid: Txid = c1["plan"]["steps"][0]["txid"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();

            // Step 2: split tx after delta = 72 confirmations.
            call(
                &mut core,
                json!({
                    "op": "add_chain",
                    "answers": [
                        { "outspend": { "outpoint": funding.to_string(), "outspend": { "spent_by": outcome_txid.to_string(), "confirmed_height": 1001 } } },
                        { "outspend": { "outpoint": format!("{outcome_txid}:0"), "outspend": { "spent_by": null, "confirmed_height": null } } },
                    ]
                }),
            )
            .unwrap();
            call(
                &mut core,
                json!({"op": "set_tip", "height": 1073, "median_time_past": 0}),
            )
            .unwrap();
            let c2 = call(
                &mut core,
                json!({
                    "op": "claim",
                    "entry_id": won.entry_id,
                    "address": dest,
                    "fee_rate_sat_vb": 2.0,
                }),
            )
            .unwrap();
            assert_eq!(c2["plan"]["steps"][0]["label"], "split");
            let split_hex = c2["plan"]["steps"][0]["hex"].as_str().unwrap();
            let split_tx: Transaction =
                bitcoin::consensus::encode::deserialize_hex(split_hex).unwrap();
            let split_txid = split_tx.compute_txid();

            // Step 3: win tx after delta = 72 confirmations.
            let mut split_answers = vec![json!({
                "outspend": { "outpoint": format!("{outcome_txid}:0"), "outspend": { "spent_by": split_txid.to_string(), "confirmed_height": 1074 } }
            })];
            for vout in 0..split_tx.output.len() as u32 {
                split_answers.push(json!({
                    "outspend": { "outpoint": format!("{split_txid}:{vout}"), "outspend": { "spent_by": null, "confirmed_height": null } }
                }));
            }
            call(
                &mut core,
                json!({"op": "add_chain", "answers": split_answers}),
            )
            .unwrap();
            call(
                &mut core,
                json!({"op": "set_tip", "height": 1146, "median_time_past": 0}),
            )
            .unwrap();
            let c3 = call(
                &mut core,
                json!({
                    "op": "claim",
                    "entry_id": won.entry_id,
                    "address": dest,
                    "fee_rate_sat_vb": 2.0,
                }),
            )
            .unwrap();
            assert_eq!(
                c3["plan"]["steps"][0]["label"], "win",
                "expected win step for v1 {} (use_kit={use_kit})",
                won.label
            );
            let win_hex = c3["plan"]["steps"][0]["hex"].as_str().unwrap();
            assert!(!win_hex.contains(&bundle.player_secret_hex));
            assert!(!win_hex.contains(&"44".repeat(32)));
        }
    }

    #[test]
    fn v1_fixture_events_and_kit_claim_through_json_interface() {
        run_v1_fixture_through_interface(false);
        run_v1_fixture_through_interface(true);
    }

    #[test]
    fn ark_live_refund_and_swept_batch_through_json_interface() {
        let bundle: EventsBundle = serde_json::from_str(include_str!(
            "../../coordinator-recover/tests/fixtures/v1/events.json"
        ))
        .unwrap();
        let mut core = Core::new();
        call(
            &mut core,
            json!({"op": "init", "nsec": bundle.player_secret_hex, "network": bundle.network}),
        )
        .unwrap();
        call(
            &mut core,
            json!({"op": "set_coordinator", "pubkey": bundle.coordinator_pubkey}),
        )
        .unwrap();
        call(
            &mut core,
            json!({"op": "add_events", "events": bundle.events}),
        )
        .unwrap();
        call(&mut core, json!({"op": "load"})).unwrap();

        let targets = call(&mut core, json!({"op": "escrow_targets"})).unwrap();
        let list = targets["targets"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["entry_id"], bundle.escrowed_entry_id);
        let outpoint_str = list[0]["outpoint"].as_str().unwrap().to_owned();
        let (txid, vout_str) = outpoint_str.split_once(':').unwrap();
        let vout: u32 = vout_str.parse().unwrap();
        let amount_sat = list[0]["amount_sat"].as_u64().unwrap();

        let secp = bitcoin::secp256k1::Secp256k1::new();
        let server_sk = bitcoin::secp256k1::SecretKey::from_slice(&[31u8; 32]).unwrap();
        let server_pk = bitcoin::secp256k1::PublicKey::from_secret_key(&secp, &server_sk);
        let info = json!({
            "signerPubkey": server_pk.to_string(),
            "forfeitPubkey": server_pk.to_string(),
            "checkpointTapscript": "51",
            "dust": "330",
            "vtxoMinAmount": "330",
            "digest": "digest-1",
        });
        let live_vtxo = json!({
            "outpoint": { "txid": txid, "vout": vout },
            "amount": amount_sat.to_string(),
            "isSpent": false,
            "isUnrolled": false,
            "isSwept": false,
            "expiresAt": (bundle.refund_locktime + 86_400).to_string(),
        });

        let applied = call(
            &mut core,
            json!({
                "op": "apply_escrow_vtxos",
                "entry_id": bundle.escrowed_entry_id,
                "vtxos": { "vtxos": [live_vtxo] },
                "now": bundle.refund_locktime + 10,
            }),
        )
        .unwrap();
        assert_eq!(applied["state"]["kind"], "live");

        let dest = "tark1qqellv77udfmr20tun8dvju5vgudpf9vxe8jwhthrkn26fz96pawqfdy8nk05rsmrf8h94j26905e7n6sng8y059z8ykn2j5xcuw4xt846qj6x";
        let prep = call(
            &mut core,
            json!({
                "op": "ark_refund_prepare",
                "entry_id": bundle.escrowed_entry_id,
                "destination": dest,
                "info": info,
                "vtxo": live_vtxo,
                "now": bundle.refund_locktime + 10,
            }),
        )
        .unwrap();
        assert_eq!(prep["mode"], "live");
        let signed_ark_b64 = prep["signed_ark_tx"].as_str().unwrap();
        let signed_ark =
            coordinator_recover::ark_refund::decode_psbt_base64(signed_ark_b64).unwrap();
        assert_eq!(signed_ark.inputs[0].tap_script_sigs.len(), 1);
        let cp_b64 = prep["checkpoint_txs"][0].as_str().unwrap().to_owned();

        let finalized = call(
            &mut core,
            json!({
                "op": "ark_refund_sign_checkpoints",
                "entry_id": bundle.escrowed_entry_id,
                "signed_checkpoint_txs": [cp_b64],
            }),
        )
        .unwrap();
        let final_cp_b64 = finalized["final_checkpoint_txs"][0].as_str().unwrap();
        let final_cp = coordinator_recover::ark_refund::decode_psbt_base64(final_cp_b64).unwrap();
        assert_eq!(final_cp.inputs[0].tap_script_sigs.len(), 1);

        // Swept VTXO triggers mode="swept" and starts a recovery batch intent.
        let swept_vtxo = json!({
            "outpoint": { "txid": txid, "vout": vout },
            "amount": amount_sat.to_string(),
            "isSpent": false,
            "isUnrolled": false,
            "isSwept": true,
            "expiresAt": (bundle.refund_locktime - 1).to_string(),
        });
        let swept_prep = call(
            &mut core,
            json!({
                "op": "ark_refund_prepare",
                "entry_id": bundle.escrowed_entry_id,
                "destination": dest,
                "info": info,
                "vtxo": swept_vtxo,
                "now": bundle.refund_locktime + 10,
            }),
        )
        .unwrap();
        assert_eq!(swept_prep["mode"], "swept");

        let reg = call(
            &mut core,
            json!({
                "op": "ark_batch_start",
                "entry_id": bundle.escrowed_entry_id,
                "destination": dest,
                "info": info,
                "now": bundle.refund_locktime + 10,
            }),
        )
        .unwrap();
        assert_eq!(reg["topics"].as_array().unwrap().len(), 2);
        let proof =
            coordinator_recover::ark_refund::decode_psbt_base64(reg["proof"].as_str().unwrap())
                .unwrap();
        assert_eq!(proof.inputs[0].tap_script_sigs.len(), 1);
        assert_eq!(proof.inputs[1].tap_script_sigs.len(), 1);
    }

    #[test]
    fn v1_fixture_recovers_via_external_nip44_extension_interface() {
        let bundle: EventsBundle = serde_json::from_str(include_str!(
            "../../coordinator-recover/tests/fixtures/v1/events.json"
        ))
        .unwrap();
        let sk =
            coordinator_recover::nostr_min::SecretKey::parse(&bundle.player_secret_hex).unwrap();
        let pk_hex = sk.public_key().to_hex();

        let mut core = Core::new();
        let init = call(
            &mut core,
            json!({"op": "init_pubkey", "pubkey": pk_hex, "network": bundle.network}),
        )
        .unwrap();
        assert_eq!(init["pubkey"], pk_hex);
        call(
            &mut core,
            json!({"op": "set_coordinator", "pubkey": bundle.coordinator_pubkey}),
        )
        .unwrap();
        call(
            &mut core,
            json!({"op": "add_events", "events": bundle.events}),
        )
        .unwrap();

        // Simulate `window.nostr.nip44.decrypt` across rounds:
        // round 1 = coordinator-encrypted wallet + entry records; round 2 = self-encrypted wallet_blob.
        let mut rounds = 0;
        loop {
            let pending = call(&mut core, json!({"op": "pending_decryptions"})).unwrap();
            let reqs = pending["requests"].as_array().unwrap();
            if reqs.is_empty() {
                break;
            }
            rounds += 1;
            assert!(rounds <= 3, "external decrypt loop did not converge");
            let mut items = Vec::new();
            for req in reqs {
                let peer_hex = req["peer_pubkey"].as_str().unwrap();
                let ct = req["ciphertext"].as_str().unwrap();
                let peer = coordinator_recover::PublicKey::parse(peer_hex).unwrap();
                let pt = coordinator_recover::nostr_min::nip44::decrypt(&sk, &peer, ct).unwrap();
                items.push(json!({
                    "peer_pubkey": peer_hex,
                    "ciphertext": ct,
                    "plaintext": pt,
                }));
            }
            call(
                &mut core,
                json!({"op": "provide_decryptions", "items": items}),
            )
            .unwrap();
        }
        assert_eq!(rounds, 2);

        let loaded = call(&mut core, json!({"op": "load"})).unwrap();
        assert_eq!(loaded["entries"], 1 + bundle.won_entries.len());
        assert_eq!(loaded["warnings"], json!([]));

        let dest = signet_destination();
        let won = &bundle.won_entries[0];
        let funding: OutPoint = won.funding_outpoint.parse().unwrap();
        call(
            &mut core,
            json!({
                "op": "add_chain",
                "answers": [
                    { "tx": { "txid": funding.txid.to_string(), "status": { "confirmed_height": 900 } } },
                    { "outspend": { "outpoint": funding.to_string(), "outspend": { "spent_by": null, "confirmed_height": null } } },
                ]
            }),
        )
        .unwrap();
        call(
            &mut core,
            json!({"op": "set_tip", "height": 1000, "median_time_past": 1_899_990_000}),
        )
        .unwrap();
        let claimed = call(
            &mut core,
            json!({
                "op": "claim",
                "entry_id": won.entry_id,
                "address": dest,
                "fee_rate_sat_vb": 2.0,
            }),
        )
        .unwrap();
        assert_eq!(claimed["plan"]["steps"][0]["label"], "outcome");
    }

    #[test]
    fn init_drive_backup_unseals_inside_wasm_and_recovers_entry() {
        let bundle: EventsBundle = serde_json::from_str(include_str!(
            "../../coordinator-recover/tests/fixtures/v1/events.json"
        ))
        .unwrap();
        let passphrase = "cedar-compass-harbor-831";
        let backup = coordinator_recover::drive_backup::seal_with_params(
            &bundle.player_secret_hex,
            passphrase,
            &[],
            [7u8; 32],
            [8u8; 24],
            10,
            1,
            1,
        )
        .unwrap();
        let backup_json = serde_json::to_string(&backup).unwrap();

        let mut core = Core::new();
        assert!(call(
            &mut core,
            json!({
                "op": "init_drive_backup",
                "backup": backup_json,
                "passphrase": "wrong-passphrase-1234",
                "network": "signet",
            })
        )
        .is_err());

        let init = call(
            &mut core,
            json!({
                "op": "init_drive_backup",
                "backup": backup_json,
                "passphrase": passphrase,
                "network": "signet",
            }),
        )
        .unwrap();
        assert_eq!(init["npub"], backup.npub);
        assert!(init.get("nsec").is_none());

        call(
            &mut core,
            json!({"op": "set_coordinator", "pubkey": bundle.coordinator_pubkey}),
        )
        .unwrap();
        call(
            &mut core,
            json!({"op": "add_events", "events": bundle.events}),
        )
        .unwrap();
        let loaded = call(&mut core, json!({"op": "load"})).unwrap();
        assert_eq!(loaded["entries"], 1 + bundle.won_entries.len());
        assert_eq!(loaded["warnings"], json!([]));
    }
}
