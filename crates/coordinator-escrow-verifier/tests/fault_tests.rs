//! Fault-injection tests for `config::from_env()`, `HttpsWitness`, and `LnurlPayClient`.

use tokio::sync::Mutex;

use coordinator_escrow_verifier::config::from_env;

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

const ENV_VARS: [&str; 8] = [
    "COORDINATOR_ESCROW_LNURL_ENABLED",
    "COORDINATOR_PAYOUT_WITNESS_MODE",
    "COORDINATOR_PAYOUT_WITNESS_DATABASE",
    "COORDINATOR_PAYOUT_WITNESS_URL",
    "COORDINATOR_PAYOUT_WITNESS_LEDGER_ID",
    "COORDINATOR_PAYOUT_WITNESS_KEY_FILE",
    "COORDINATOR_LNURL_RELAY_PORT",
    "TRANSPORT_MODE",
];

struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn clear() -> Self {
        let saved = ENV_VARS
            .iter()
            .map(|&k| {
                let prev = std::env::var_os(k);
                std::env::remove_var(k);
                (k, prev)
            })
            .collect();
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in &self.saved {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[tokio::test]
async fn config_from_env_fails_closed_on_missing_or_invalid_settings() {
    let _lock = ENV_LOCK.lock().await;
    let _guard = EnvGuard::clear();

    // 1. Missing all witness config -> fails closed.
    assert!(from_env().await.is_err());

    // 2. Invalid LNURL enabled flag.
    std::env::set_var("COORDINATOR_ESCROW_LNURL_ENABLED", "yes");
    assert!(from_env().await.is_err());
    std::env::set_var("COORDINATOR_ESCROW_LNURL_ENABLED", "false");

    // 3. Invalid witness mode.
    std::env::set_var("COORDINATOR_PAYOUT_WITNESS_MODE", "memory");
    assert!(from_env().await.is_err());

    // 4. Conflicting HTTPS mode + local database path.
    std::env::set_var("COORDINATOR_PAYOUT_WITNESS_MODE", "https");
    std::env::set_var("COORDINATOR_PAYOUT_WITNESS_DATABASE", "/tmp/ledger.sqlite");
    assert!(from_env().await.is_err());
    std::env::remove_var("COORDINATOR_PAYOUT_WITNESS_DATABASE");

    // 5. Conflicting local-simulation mode + HTTPS URL.
    std::env::set_var("COORDINATOR_PAYOUT_WITNESS_MODE", "local-simulation");
    std::env::set_var("COORDINATOR_PAYOUT_WITNESS_DATABASE", "/tmp/ledger.sqlite");
    std::env::set_var(
        "COORDINATOR_PAYOUT_WITNESS_URL",
        "https://witness.example/reserve",
    );
    assert!(from_env().await.is_err());

    #[cfg(feature = "lnurl")]
    {
        std::env::set_var("COORDINATOR_PAYOUT_WITNESS_MODE", "https");
        std::env::remove_var("COORDINATOR_PAYOUT_WITNESS_DATABASE");

        // Invalid witness URL (plain HTTP)
        std::env::set_var(
            "COORDINATOR_PAYOUT_WITNESS_URL",
            "http://witness.example/reserve",
        );
        std::env::set_var(
            "COORDINATOR_PAYOUT_WITNESS_LEDGER_ID",
            uuid::Uuid::now_v7().to_string(),
        );
        let key_path =
            std::env::temp_dir().join(format!("witness-bad-key-{}.hex", uuid::Uuid::now_v7()));
        std::fs::write(&key_path, "not-valid-hex").unwrap();
        std::env::set_var("COORDINATOR_PAYOUT_WITNESS_KEY_FILE", &key_path);
        assert!(from_env().await.is_err());

        // Valid HTTPS URL, invalid hex key file
        std::env::set_var(
            "COORDINATOR_PAYOUT_WITNESS_URL",
            "https://witness.example/reserve",
        );
        assert!(from_env().await.is_err());

        // Valid hex key (wrong length)
        std::fs::write(&key_path, "abcd").unwrap();
        assert!(from_env().await.is_err());

        // Valid 32-byte hex key, invalid ledger UUID
        std::fs::write(&key_path, "11".repeat(32)).unwrap();
        std::env::set_var("COORDINATOR_PAYOUT_WITNESS_LEDGER_ID", "not-a-uuid");
        assert!(from_env().await.is_err());

        // Valid ledger UUID, invalid relay port (0)
        std::env::set_var(
            "COORDINATOR_PAYOUT_WITNESS_LEDGER_ID",
            uuid::Uuid::now_v7().to_string(),
        );
        std::env::set_var("COORDINATOR_LNURL_RELAY_PORT", "0");
        assert!(from_env().await.is_err());

        // TCP transport without explicit dangerous trust flag
        std::env::set_var("COORDINATOR_LNURL_RELAY_PORT", "8101");
        std::env::set_var("TRANSPORT_MODE", "tcp");
        assert!(from_env().await.is_err());

        let _ = std::fs::remove_file(&key_path);
    }
}

#[cfg(feature = "test-support")]
mod tls_faults {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use coordinator_escrow::lnurl_relay::{
        read_control, write_control, RelayRequest, RelayResponse,
    };
    use coordinator_escrow::payout_witness::{
        Authenticated, AuthenticationKey, Claim, Receipt, Request, Reservation, WitnessError,
    };
    use coordinator_escrow_verifier::lnurl_transport::fixtures::client_with_roots;
    use coordinator_escrow_verifier::lnurl_transport::LnurlPayClient;
    use coordinator_escrow_verifier::witness::{HttpsWitness, ReservationWitness};
    use keymeld_core::managed_socket::SocketConnector;
    use rustls::RootCertStore;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use url::Url;
    use uuid::Uuid;

    enum MockHttpAction {
        RawResponse(Vec<u8>),
        AbruptDisconnect,
        SignedWitnessError { key_hex: String, err: WitnessError },
    }

    async fn spawn_mock_tls_relay(
        host: &'static str,
        action: MockHttpAction,
    ) -> (LnurlPayClient, tokio::task::JoinHandle<()>) {
        let cert = rcgen::generate_simple_self_signed(vec![host.into()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let pin: SocketAddr = "8.8.8.8:443".parse().unwrap();
            // 1. Resolve control exchange
            let (mut s1, _) = listener.accept().await.unwrap();
            let req: RelayRequest = read_control(&mut s1).await.unwrap();
            assert!(matches!(req, RelayRequest::Resolve { .. }));
            write_control(&mut s1, &RelayResponse::Addresses(vec![pin]))
                .await
                .unwrap();

            // 2. Connect control exchange + TLS
            let (mut s2, _) = listener.accept().await.unwrap();
            let req: RelayRequest = read_control(&mut s2).await.unwrap();
            assert!(matches!(req, RelayRequest::Connect { address } if address == pin));
            write_control(&mut s2, &RelayResponse::Connected)
                .await
                .unwrap();
            let mut tls = acceptor.accept(s2).await.unwrap();

            match action {
                MockHttpAction::AbruptDisconnect => {
                    let _ = tls.shutdown().await;
                }
                MockHttpAction::RawResponse(raw) => {
                    let mut req_buf = vec![0u8; 4096];
                    let _ = tls.read(&mut req_buf).await;
                    let _ = tls.write_all(&raw).await;
                    let _ = tls.shutdown().await;
                }
                MockHttpAction::SignedWitnessError { key_hex, err } => {
                    // Read full HTTP request including Content-Length body.
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = tls.read(&mut tmp).await.unwrap();
                        assert!(n > 0);
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = std::str::from_utf8(&buf[..header_end]).unwrap();
                    let content_len: usize = headers
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let n = tls.read(&mut tmp).await.unwrap();
                        assert!(n > 0);
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let auth_req: Authenticated<Request> =
                        serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap();
                    let key = AuthenticationKey::from_hex(&key_hex).unwrap();
                    key.verify_request(&auth_req).unwrap();
                    let receipt = key
                        .sign_receipt(Receipt {
                            request: auth_req.payload,
                            result: Err(err),
                        })
                        .unwrap();
                    let body = serde_json::to_string(&receipt).unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                }
            }
        });
        let client =
            client_with_roots(SocketConnector::tcp("127.0.0.1", addr.port()), roots).unwrap();
        (client, task)
    }

    fn sample_reservation() -> Reservation {
        Reservation {
            claim: Claim {
                session_id: Uuid::now_v7(),
                user_id: Uuid::now_v7(),
                claim_id: Uuid::now_v7(),
            },
            payment_hash: [0x22; 32],
            executing: false,
        }
    }

    #[tokio::test]
    async fn https_witness_faults_500_malformed_conflict_wrong_ledger_and_disconnect() {
        let key_hex = hex::encode([0x44u8; 32]);
        let url = Url::parse("https://witness.example/reserve").unwrap();
        let ledger_id = Uuid::now_v7();

        // 1. HTTP 500 plain text -> WitnessError::Unavailable
        {
            let (client, task) = spawn_mock_tls_relay(
                "witness.example",
                MockHttpAction::RawResponse(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\n\r\nerror"
                        .to_vec(),
                ),
            )
            .await;
            let key = AuthenticationKey::from_hex(&key_hex).unwrap();
            let witness = HttpsWitness::new(client, url.clone(), ledger_id, key).unwrap();
            assert_eq!(
                witness.reserve(sample_reservation()).await,
                Err(WitnessError::Unavailable)
            );
            task.await.unwrap();
        }

        // 2. Malformed JSON -> WitnessError::Unavailable
        {
            let (client, task) = spawn_mock_tls_relay(
                "witness.example",
                MockHttpAction::RawResponse(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{not-json".to_vec(),
                ),
            )
            .await;
            let key = AuthenticationKey::from_hex(&key_hex).unwrap();
            let witness = HttpsWitness::new(client, url.clone(), ledger_id, key).unwrap();
            assert_eq!(
                witness.reserve(sample_reservation()).await,
                Err(WitnessError::Unavailable)
            );
            task.await.unwrap();
        }

        // 3. Valid JSON but invalid Receipt schema -> WitnessError::Authentication
        {
            let (client, task) = spawn_mock_tls_relay(
                "witness.example",
                MockHttpAction::RawResponse(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n{\"bad\":true}  ".to_vec(),
                ),
            )
            .await;
            let key = AuthenticationKey::from_hex(&key_hex).unwrap();
            let witness = HttpsWitness::new(client, url.clone(), ledger_id, key).unwrap();
            assert_eq!(
                witness.reserve(sample_reservation()).await,
                Err(WitnessError::Authentication)
            );
            task.await.unwrap();
        }

        // 4. Authenticated Conflict receipt -> WitnessError::Conflict
        {
            let (client, task) = spawn_mock_tls_relay(
                "witness.example",
                MockHttpAction::SignedWitnessError {
                    key_hex: key_hex.clone(),
                    err: WitnessError::Conflict,
                },
            )
            .await;
            let key = AuthenticationKey::from_hex(&key_hex).unwrap();
            let witness = HttpsWitness::new(client, url.clone(), ledger_id, key).unwrap();
            assert_eq!(
                witness.reserve(sample_reservation()).await,
                Err(WitnessError::Conflict)
            );
            task.await.unwrap();
        }

        // 5. Authenticated WrongLedger receipt -> WitnessError::WrongLedger
        {
            let (client, task) = spawn_mock_tls_relay(
                "witness.example",
                MockHttpAction::SignedWitnessError {
                    key_hex: key_hex.clone(),
                    err: WitnessError::WrongLedger,
                },
            )
            .await;
            let key = AuthenticationKey::from_hex(&key_hex).unwrap();
            let witness = HttpsWitness::new(client, url.clone(), ledger_id, key).unwrap();
            assert_eq!(
                witness.reserve(sample_reservation()).await,
                Err(WitnessError::WrongLedger)
            );
            task.await.unwrap();
        }

        // 6. Abrupt disconnect -> WitnessError::Unavailable
        {
            let (client, task) =
                spawn_mock_tls_relay("witness.example", MockHttpAction::AbruptDisconnect).await;
            let key = AuthenticationKey::from_hex(&key_hex).unwrap();
            let witness = HttpsWitness::new(client, url, ledger_id, key).unwrap();
            assert_eq!(
                witness.reserve(sample_reservation()).await,
                Err(WitnessError::Unavailable)
            );
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn lnurl_pay_client_rejects_redirect_oversized_wrong_tag_and_out_of_bounds() {
        // 1. Redirect 302 refused
        {
            let (client, task) = spawn_mock_tls_relay(
                "wallet.example",
                MockHttpAction::RawResponse(
                    b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/\r\nContent-Length: 0\r\n\r\n"
                        .to_vec(),
                ),
            )
            .await;
            let err = client
                .request_invoice("alice@wallet.example", 10_000)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("redirect"), "{err}");
            task.await.unwrap();
        }

        // 2. Oversized response (> 256 KiB)
        {
            let oversized_len = 256 * 1024 + 1;
            let resp =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {oversized_len}\r\n\r\n").into_bytes();
            let (client, task) =
                spawn_mock_tls_relay("wallet.example", MockHttpAction::RawResponse(resp)).await;
            let err = client
                .request_invoice("alice@wallet.example", 10_000)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("too large"), "{err}");
            task.await.unwrap();
        }

        // 3. Wrong LUD-06 tag
        {
            let body = json!({
                "tag": "withdrawRequest",
                "callback": "https://wallet.example/cb",
                "minSendable": 1000,
                "maxSendable": 1_000_000,
                "metadata": "[[\"text/plain\",\"payout\"]]"
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes();
            let (client, task) =
                spawn_mock_tls_relay("wallet.example", MockHttpAction::RawResponse(resp)).await;
            let err = client
                .request_invoice("alice@wallet.example", 10_000)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("payRequest"), "{err}");
            task.await.unwrap();
        }

        // 4. Out-of-bounds amount (below minSendable / above maxSendable)
        for amount_msat in [500u64, 2_000_000u64] {
            let body = json!({
                "tag": "payRequest",
                "callback": "https://wallet.example/cb",
                "minSendable": 1_000,
                "maxSendable": 1_000_000,
                "metadata": "[[\"text/plain\",\"payout\"]]"
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes();
            let (client, task) =
                spawn_mock_tls_relay("wallet.example", MockHttpAction::RawResponse(resp)).await;
            let err = client
                .request_invoice("alice@wallet.example", amount_msat)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("outside provider range"), "{err}");
            task.await.unwrap();
        }
    }
}
