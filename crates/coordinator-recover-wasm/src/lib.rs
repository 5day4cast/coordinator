//! Minimal recovery-only WebAssembly module wrapping [`coordinator_recover::Session`].
//!
//! No `wasm-bindgen`, no browser wallet, no Keymeld, and no I/O:
//! - Single host import on `wasm32`: `env.random_bytes(ptr, len) -> i32`.
//! - Three exported functions beside linear `memory`: `alloc`, `free`, `call`.
//! - JSON UTF-8 bytes in, JSON UTF-8 bytes out (`{"ok": ...}` or `{"err": "..."}`).
//! - The player's nsec, wallet seed, entry keys, and signing stay inside this module.

use std::str::FromStr;

use bitcoin::{Address, FeeRate};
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

/// JSON command accepted by [`Core::dispatch`] and the exported WASM `call` entry point.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    /// Built-in coordinator recovery key and default relays for `network`.
    Defaults { network: String },
    /// Create (or replace) the active recovery session from `nsec` and `network`.
    Init { nsec: String, network: String },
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
}

/// Stateful wrapper around one optional [`Session`].
#[derive(Default)]
pub struct Core {
    session: Option<Session>,
}

impl Core {
    pub fn new() -> Self {
        Self { session: None }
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
                Ok(json!({
                    "pubkey": pubkey,
                    "network": network.to_string(),
                }))
            }
            Request::Reset => {
                self.session = None;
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

#[cfg(target_arch = "wasm32")]
fn verify_host_rng() -> Result<(), String> {
    let mut probe = [0u8; 32];
    let rc = unsafe { wasm_abi::random_bytes(probe.as_mut_ptr(), probe.len()) };
    probe.zeroize();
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
}
