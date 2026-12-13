//! Fault tests for recovery kit parsing, NIP-44 decryption, event verification,
//! `BatchRecovery::step`, and native WebSocket relay handling.

use std::io::Write;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use bitcoin::absolute::LockTime;
use bitcoin::hashes::{sha256, Hash};
use bitcoin::key::{Keypair, Secp256k1};
use bitcoin::transaction::Version;
use bitcoin::{Network, OutPoint, Psbt, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness};
use coordinator_ark_escrow::{EntryEscrow, EscrowTerms, RelativeTimelock};
use coordinator_recover::ark_refund::{
    encode_psbt_base64, ArkAddress, ArkServerInfo, BatchAction, BatchRecovery,
};
use coordinator_recover::escrow::Escrow;
use coordinator_recover::nostr_min::{self, Event, PublicKey, SecretKey};
use coordinator_recover::spec::{
    assemble_parts, competition_from_value, newest_by_d, EntryRecord, EscrowRecord, Kit,
    KIND_APP_DATA,
};
use coordinator_recover::{EntryKey, Error, WalletSeed};
use flate2::{write::GzEncoder, Compression};
use serde_json::json;
use uuid::Uuid;

fn sign_nostr_event(
    keys: &nostr::Keys,
    kind: u16,
    d_tag: &str,
    content: &str,
    created_at: u64,
) -> Event {
    let signed = nostr::EventBuilder::new(nostr::Kind::Custom(kind), content)
        .tags([nostr::Tag::identifier(d_tag)])
        .custom_created_at(nostr::Timestamp::from(created_at))
        .sign_with_keys(keys)
        .unwrap();
    serde_json::from_str(&serde_json::to_string(&signed).unwrap()).unwrap()
}

fn gzip_base64(bytes: &[u8]) -> String {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes).unwrap();
    BASE64.encode(encoder.finish().unwrap())
}

#[test]
fn kit_parse_rejects_corrupt_truncated_and_unsupported_versions() {
    for bad in [
        "",
        "{",
        r#"{"type":"coordinator-recovery-kit","v":1,"coordinator_pubkey":"aa""#,
        r#"{"type":"wrong-type","v":1,"coordinator_pubkey":"","user_pubkey":""}"#,
        r#"{"type":"coordinator-recovery-kit","v":0,"coordinator_pubkey":"","user_pubkey":""}"#,
        r#"{"type":"coordinator-recovery-kit","v":3,"coordinator_pubkey":"","user_pubkey":""}"#,
        r#"{"type":"coordinator-recovery-kit","v":99,"coordinator_pubkey":"","user_pubkey":""}"#,
    ] {
        assert!(Kit::parse(bad).is_err(), "expected error for: {bad}");
    }
}

#[test]
fn competition_from_value_rejects_corrupt_gzip_and_oversized_payload() {
    // Unknown encoding
    assert!(matches!(
        competition_from_value(json!({"encoding": "brotli", "data": "AA=="})),
        Err(Error::Record(_))
    ));
    // Missing data field
    assert!(matches!(
        competition_from_value(json!({"encoding": "gzip+base64"})),
        Err(Error::Record(_))
    ));
    // Corrupt base64
    assert!(matches!(
        competition_from_value(json!({"encoding": "gzip+base64", "data": "%%%not-base64%%%"})),
        Err(Error::Record(_))
    ));
    // Valid base64 but truncated/corrupt gzip
    assert!(matches!(
        competition_from_value(
            json!({"encoding": "gzip+base64", "data": BASE64.encode(b"\x1f\x8b\x08\x00")})
        ),
        Err(Error::Record(_))
    ));
    // Gzip bomb exceeding MAX_COMPETITION_BYTES (32 MiB)
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    let chunk = vec![b' '; 1024 * 1024];
    for _ in 0..33 {
        encoder.write_all(&chunk).unwrap();
    }
    let b64 = BASE64.encode(encoder.finish().unwrap());
    let err = competition_from_value(json!({"encoding": "gzip+base64", "data": b64})).unwrap_err();
    assert!(
        matches!(&err, Error::Record(msg) if msg.contains("too large")),
        "{err:?}"
    );
}

#[test]
fn assemble_parts_rejects_oversized_zero_missing_and_non_contiguous_parts() {
    let id = "0192f2a4-7b1c-7a00-8000-000000000001";
    // > MAX_PARTS (64)
    let over_manifest = json!({"competition_id": id, "encoding": "gzip+base64", "parts": 65});
    assert!(matches!(
        assemble_parts(Vec::new(), Some(&over_manifest)),
        Err(Error::Record(_))
    ));
    // 0 parts
    let zero_manifest = json!({"competition_id": id, "encoding": "gzip+base64", "parts": 0});
    assert!(matches!(
        assemble_parts(Vec::new(), Some(&zero_manifest)),
        Err(Error::Record(_))
    ));
    // Missing part count
    assert!(matches!(
        assemble_parts(vec![json!({"part": 1, "data": "abc"})], None),
        Err(Error::Record(_))
    ));
    // Missing a part -> Error::NotYet
    let manifest = json!({"competition_id": id, "encoding": "gzip+base64", "parts": 3});
    let part = |n: u64, data: &str| json!({"part": n, "parts": 3, "data": data});
    assert!(matches!(
        assemble_parts(vec![part(1, "aa"), part(3, "cc")], Some(&manifest)),
        Err(Error::NotYet(_))
    ));
    // Non-contiguous part numbering (1, 2, 4 for parts=3)
    assert!(matches!(
        assemble_parts(
            vec![part(1, "aa"), part(2, "bb"), part(4, "dd")],
            Some(&manifest)
        ),
        Err(Error::Record(_))
    ));
    // Part missing data field
    assert!(matches!(
        assemble_parts(
            vec![json!({"part": 1, "parts": 1})],
            Some(&json!({"parts": 1}))
        ),
        Err(Error::Record(_))
    ));
    // Corrupt joined plain JSON
    assert!(matches!(
        assemble_parts(
            vec![json!({"part": 1, "parts": 1, "data": "{broken"})],
            None
        ),
        Err(Error::Record(_))
    ));
}

#[test]
fn newest_by_d_rejects_spoofed_author_wrong_kind_and_tampered_signature() {
    let coordinator = nostr::Keys::generate();
    let attacker = nostr::Keys::generate();
    let coord_pk = PublicKey::parse(&coordinator.public_key().to_hex()).unwrap();

    let legit = sign_nostr_event(&coordinator, KIND_APP_DATA, "blind:wallet", "legit", 100);
    // Newer timestamp on same `d` tag, validly signed by attacker -> MUST be rejected.
    let spoofed_author = sign_nostr_event(&attacker, KIND_APP_DATA, "blind:wallet", "evil", 999);
    // Newer timestamp by coordinator, wrong kind -> MUST be rejected.
    let wrong_kind = sign_nostr_event(&coordinator, 1, "blind:wallet", "wrong-kind", 999);
    // Newer timestamp claiming coordinator pubkey, tampered content -> bad id/sig -> rejected.
    let mut tampered = sign_nostr_event(&coordinator, KIND_APP_DATA, "blind:wallet", "orig", 999);
    tampered.content = "tampered".into();

    let kept = newest_by_d(
        &[spoofed_author, wrong_kind, tampered, legit.clone()],
        &coord_pk,
    );
    assert_eq!(kept.len(), 1);
    assert_eq!(kept["blind:wallet"].content, "legit");
    assert_eq!(kept["blind:wallet"].id, legit.id);
}

#[test]
fn nip44_decrypt_fails_closed_with_wrong_key_or_corrupt_ciphertext() {
    let alice = nostr::Keys::generate();
    let bob = nostr::Keys::generate();
    let eve = nostr::Keys::generate();

    let ct = nostr::nips::nip44::encrypt(
        alice.secret_key(),
        &bob.public_key(),
        r#"{"network":"signet","wallet_blob":"secret"}"#,
        nostr::nips::nip44::Version::V2,
    )
    .unwrap();

    let bob_sk = SecretKey::parse(&bob.secret_key().to_secret_hex()).unwrap();
    let eve_sk = SecretKey::parse(&eve.secret_key().to_secret_hex()).unwrap();
    let alice_pk = PublicKey::parse(&alice.public_key().to_hex()).unwrap();
    let eve_pk = PublicKey::parse(&eve.public_key().to_hex()).unwrap();

    // Wrong recipient secret key
    assert!(nostr_min::nip44::decrypt(&eve_sk, &alice_pk, &ct).is_err());
    // Wrong sender public key
    assert!(nostr_min::nip44::decrypt(&bob_sk, &eve_pk, &ct).is_err());
    // Empty / unsupported version / truncated
    assert!(nostr_min::nip44::decrypt(&bob_sk, &alice_pk, "").is_err());
    assert!(nostr_min::nip44::decrypt(&bob_sk, &alice_pk, "#v3payload").is_err());
    assert!(nostr_min::nip44::decrypt(&bob_sk, &alice_pk, &ct[..ct.len() / 2]).is_err());
}

fn sample_escrow_and_info() -> (Escrow, EntryKey, ArkServerInfo, Keypair) {
    let secp = Secp256k1::new();
    let seed =
        WalletSeed::from_backup(&format!("coordinator-wallet-v1:{}", hex::encode([7u8; 32])))
            .unwrap();
    let entry_id = Uuid::now_v7();
    let entry_key = seed.entry_key(Network::Signet, entry_id).unwrap();
    let server_kp = Keypair::from_seckey_slice(&secp, &[3u8; 32]).unwrap();
    let coord_kp = Keypair::from_seckey_slice(&secp, &[2u8; 32]).unwrap();
    let terms = EscrowTerms {
        player: entry_key.xonly(),
        coordinator: coord_kp.x_only_public_key().0,
        server: server_kp.x_only_public_key().0,
        refund_locktime: LockTime::from_time(1_700_000_000).unwrap(),
        exit_delay: RelativeTimelock::Seconds(512 * 168),
        unilateral_refund_delay: RelativeTimelock::Seconds(512 * 400),
    };
    let script = EntryEscrow::new(terms).unwrap();
    let entry = EntryRecord {
        network: "signet".into(),
        coordinator_pubkey: String::new(),
        user_pubkey: String::new(),
        competition_id: Uuid::nil(),
        entry_id,
        entry_pubkey: hex::encode(entry_key.point().serialize()),
        status: "escrowed".into(),
        escrow: Some(EscrowRecord {
            kind: "ark".into(),
            arkd_url: "https://mutinynet.arkade.sh".into(),
            server_pubkey: server_kp.x_only_public_key().0.to_string(),
            outpoint: Some(format!("{}:0", "ab".repeat(32))),
            amount_sat: Some(50_000),
            refund_locktime: 1_700_000_000,
            exit_delay_secs: 512 * 168,
            unilateral_refund_delay_secs: 512 * 400,
            tap_tree: script
                .vtxo_script()
                .scripts()
                .iter()
                .map(|s| hex::encode(s.as_bytes()))
                .collect(),
            created_at: 0,
        }),
        ticket: None,
        contract: None,
        updated_at: 0,
    };
    let escrow = Escrow::new(&entry, &entry_key).unwrap().unwrap();
    let info = ArkServerInfo {
        signer_pubkey: server_kp.public_key().to_string(),
        forfeit_pubkey: server_kp.public_key().to_string(),
        checkpoint_tapscript: "51".into(),
        dust: 330,
        vtxo_min_amount: Some(330),
        digest: "d".into(),
    };
    (escrow, entry_key, info, server_kp)
}

#[test]
fn batch_recovery_step_rejects_out_of_order_malformed_and_destination_tampering() {
    let (escrow, key, info, server_kp) = sample_escrow_and_info();
    let dest_str = "tark1qqellv77udfmr20tun8dvju5vgudpf9vxe8jwhthrkn26fz96pawqfdy8nk05rsmrf8h94j26905e7n6sng8y059z8ykn2j5xcuw4xt846qj6x";
    let cosigner_secret = [9u8; 32];
    let cosigner_kp = Keypair::from_seckey_slice(&Secp256k1::new(), &cosigner_secret).unwrap();

    // Start recovery
    let (mut recovery, _reg) = BatchRecovery::start(
        &escrow,
        &key,
        Network::Signet,
        dest_str,
        &info,
        1_700_000_100,
        cosigner_secret,
    )
    .unwrap();
    let intent_id = "intent-fault-1".to_owned();
    let intent_hash = hex::encode(sha256::Hash::hash(intent_id.as_bytes()).to_byte_array());
    recovery.set_intent_id(intent_id);

    // Join batch
    let act = recovery
        .step(
            &json!({
                "batchStarted": {
                    "id": "batch-1",
                    "intentIdHashes": [intent_hash],
                    "batchExpiry": (512 * 168).to_string()
                }
            }),
            &mut |_| {},
        )
        .unwrap();
    assert!(matches!(act, BatchAction::ConfirmRegistration { .. }));

    // Out-of-order batchFinalized before tree signed -> must fail closed.
    let err = recovery
        .step(
            &json!({
                "batchFinalized": {
                    "id": "batch-1",
                    "commitmentTxid": "11".repeat(32)
                }
            }),
            &mut |_| {},
        )
        .unwrap_err();
    assert!(
        err.contains("before this intent's VTXO tree was signed"),
        "{err}"
    );

    // Malformed treeTx (invalid base64 PSBT) -> must fail closed.
    assert!(recovery
        .step(
            &json!({
                "treeTx": {
                    "id": "batch-1",
                    "batchIndex": 0,
                    "tx": "!!!not-base64!!!"
                }
            }),
            &mut |_| {},
        )
        .is_err());

    // Malformed treeSigningStarted missing our cosigner pubkey -> must fail closed.
    let err = recovery
        .step(
            &json!({
                "treeSigningStarted": {
                    "id": "batch-1",
                    "cosignersPubkeys": [server_kp.public_key().to_string()],
                    "unsignedCommitmentTx": "invalid"
                }
            }),
            &mut |_| {},
        )
        .unwrap_err();
    assert!(err.contains("does not ask this intent's cosigner"), "{err}");

    // Destination tampering: tree leaf pays attacker's script instead of `dest_str`.
    let attacker_spk = ScriptBuf::new_p2tr(
        &Secp256k1::new(),
        Keypair::from_seckey_slice(&Secp256k1::new(), &[42u8; 32])
            .unwrap()
            .x_only_public_key()
            .0,
        None,
    );
    let dest = ArkAddress::decode(dest_str).unwrap();
    assert_ne!(attacker_spk, dest.to_p2tr_script_pubkey());
    let commitment_psbt = Psbt::from_unsigned_tx(Transaction {
        version: Version::non_standard(3),
        lock_time: LockTime::ZERO,
        input: Vec::new(),
        output: vec![TxOut {
            value: escrow.amount,
            script_pubkey: attacker_spk.clone(),
        }],
    })
    .unwrap();
    let leaf_psbt = Psbt::from_unsigned_tx(Transaction {
        version: Version::non_standard(3),
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(commitment_psbt.unsigned_tx.compute_txid(), 0),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::MAX,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: escrow.amount,
            script_pubkey: attacker_spk,
        }],
    })
    .unwrap();

    recovery
        .step(
            &json!({
                "treeTx": {
                    "id": "batch-1",
                    "batchIndex": 0,
                    "tx": encode_psbt_base64(&leaf_psbt)
                }
            }),
            &mut |_| {},
        )
        .unwrap();

    let err = recovery
        .step(
            &json!({
                "treeSigningStarted": {
                    "id": "batch-1",
                    "cosignersPubkeys": [
                        cosigner_kp.public_key().to_string(),
                        server_kp.public_key().to_string()
                    ],
                    "unsignedCommitmentTx": encode_psbt_base64(&commitment_psbt)
                }
            }),
            &mut |_| {},
        )
        .unwrap_err();
    assert!(
        err.contains("does not pay") || err.contains("VTXO tree"),
        "expected destination-tampering rejection, got: {err}"
    );

    // BatchFailed for our batch fails closed.
    let err = recovery
        .step(
            &json!({
                "batchFailed": {
                    "id": "batch-1",
                    "reason": "server aborted"
                }
            }),
            &mut |_| {},
        )
        .unwrap_err();
    assert!(err.contains("failed"), "{err}");

    // Ensure gzip_base64 helper is exercised cleanly on valid competition too.
    let comp = r#"{"competition_id":"0192f2a4-7b1c-7a00-8000-000000000001"}"#;
    let wrapped = json!({"encoding": "gzip+base64", "data": gzip_base64(comp.as_bytes())});
    assert_eq!(
        competition_from_value(wrapped)
            .unwrap()
            .competition_id
            .to_string(),
        "0192f2a4-7b1c-7a00-8000-000000000001"
    );
}

#[cfg(feature = "native")]
mod ws_relay_faults {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use bitcoin::hashes::{sha1, Hash};
    use coordinator_recover::native::relays::fetch_detailed;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_faulty_ws(mode: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = match stream.read(&mut buf).await {
                    Ok(n) if n > 0 => n,
                    _ => return,
                };
                match mode {
                    "oversized_headers" => {
                        let header = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nX-Junk: {}\r\n\r\n",
                            "A".repeat(20 * 1024)
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                    }
                    "abrupt_eof_handshake" => {
                        let _ = stream.write_all(b"HTTP/1.1 101 Switching").await;
                    }
                    "oversized_frame" | "abrupt_eof_frame" => {
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let key = req
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("sec-websocket-key")
                                    .then(|| v.trim().to_owned())
                            })
                            .unwrap_or_default();
                        let accept = BASE64.encode(
                            sha1::Hash::hash(
                                format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
                            )
                            .as_byte_array(),
                        );
                        let resp = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                             Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        // Read client REQ frame so client starts awaiting next_text.
                        let _ = stream.read(&mut buf).await;
                        if mode == "oversized_frame" {
                            // Unmasked text frame declaring 9 MiB payload (> 8 MiB MAX_MESSAGE).
                            let mut hdr = vec![0x81u8, 127u8];
                            hdr.extend_from_slice(&(9u64 * 1024 * 1024).to_be_bytes());
                            let _ = stream.write_all(&hdr).await;
                        } else {
                            // Start a 100-byte text frame then drop the TCP connection mid-frame.
                            let _ = stream.write_all(&[0x81u8, 100u8, b'[']).await;
                        }
                    }
                    _ => unreachable!(),
                }
            }
        });
        format!("ws://127.0.0.1:{}", addr.port())
    }

    #[tokio::test]
    async fn websocket_rejects_oversized_headers_oversized_frames_and_abrupt_eof() {
        let oversized_hdr = spawn_faulty_ws("oversized_headers").await;
        let abrupt_hdr = spawn_faulty_ws("abrupt_eof_handshake").await;
        let oversized_frame = spawn_faulty_ws("oversized_frame").await;
        let abrupt_frame = spawn_faulty_ws("abrupt_eof_frame").await;

        let (events, reports) = fetch_detailed(
            &[
                oversized_hdr.clone(),
                abrupt_hdr.clone(),
                oversized_frame.clone(),
                abrupt_frame.clone(),
            ],
            &[json!({"kinds": [30078]})],
        )
        .await;
        assert!(events.is_empty());
        assert_eq!(reports.len(), 4);
        let report_for = |url: &str| {
            reports
                .iter()
                .find(|r| r.relay == url)
                .unwrap_or_else(|| panic!("missing report for {url}: {reports:?}"))
        };
        let r_hdr = report_for(&oversized_hdr);
        assert!(
            r_hdr
                .error
                .as_deref()
                .is_some_and(|e| e.contains("too long")),
            "{r_hdr:?}"
        );
        let r_abrupt_hdr = report_for(&abrupt_hdr);
        assert!(
            r_abrupt_hdr
                .error
                .as_deref()
                .is_some_and(|e| e.contains("closed")),
            "{r_abrupt_hdr:?}"
        );
        let r_frame = report_for(&oversized_frame);
        assert!(
            r_frame
                .error
                .as_deref()
                .is_some_and(|e| e.contains("too large")),
            "{r_frame:?}"
        );
        let r_abrupt_frame = report_for(&abrupt_frame);
        assert!(
            r_abrupt_frame
                .error
                .as_deref()
                .is_some_and(|e| e.contains("closed")),
            "{r_abrupt_frame:?}"
        );
    }
}
