use anyhow::{ensure, Context, Result};
use coordinator_core::{
    keymeld::{
        oracle_statement::ScoringRules,
        prepare_payout_registration, prepare_registration,
        queued::{deposit_scope, EntryConsent},
        PayoutPolicy, PreparedRegistration,
    },
    PayoutRegistrationRequest, RegistrationAssignment,
};
use uuid::Uuid;

/// The entry a ticket's payout policy lets the player make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Consent {
    /// The id the entry must be submitted with. A queued entry's is its ticket's.
    pub entry_id: Uuid,
    /// The entry waits in a queued competition until its pool forms.
    pub queued: bool,
    /// When the verified policy carries queued observation terms, whether they score as Showdown.
    pub is_showdown: Option<bool>,
    /// When the verified policy carries queued terms, whether they score as Streak.
    pub is_streak: Option<bool>,
}

/// A ticket's sealed Keymeld registration, and what its policy consents to.
pub struct PreparedTicket {
    pub registration: PreparedRegistration,
    pub consent: Consent,
}

/// Verify the assigned enclave before preparing a participant-bound envelope.
pub async fn prepare_for_ticket(
    private_key_hex: &str,
    assignment: &RegistrationAssignment,
    choice: &PayoutRegistrationRequest,
    competition_id: Uuid,
    ticket_id: Uuid,
    ticket_hash: &str,
    payout_preimage_hex: &str,
) -> Result<PreparedTicket> {
    let private_key: [u8; 32] = hex::decode(private_key_hex)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("Private key must be 32 bytes"))?;
    if let Some(json) = assignment.payout_policy.as_ref() {
        let policy: PayoutPolicy = serde_json::from_str(json)?;
        let consent = check_ticket_policy(
            &policy,
            assignment,
            choice,
            competition_id,
            ticket_id,
            ticket_hash,
        )?;
        let preimage: [u8; 32] = hex::decode(payout_preimage_hex)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("Payout preimage must be 32 bytes"))?;
        let registration =
            retry_key_read(|| prepare_payout_registration(&private_key, &preimage, assignment))
                .await
                .context("Failed to prepare payout escrow registration")?;
        Ok(PreparedTicket {
            registration,
            consent,
        })
    } else {
        let registration = retry_key_read(|| prepare_registration(&private_key, assignment))
            .await
            .context("Failed to prepare authorized Keymeld registration")?;
        Ok(PreparedTicket {
            registration,
            consent: Consent {
                entry_id: choice.entry_id,
                queued: false,
                is_showdown: None,
                is_streak: None,
            },
        })
    }
}

/// Preparation reads the enclave key and seals data locally. Retry only connection failures;
/// policy, attestation and authorization rejections must remain visible.
async fn retry_key_read<F, Fut, T>(mut prepare: F) -> Result<T, keymeld_sdk::SdkError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, keymeld_sdk::SdkError>>,
{
    use keymeld_sdk::{error::NetworkError, SdkError};
    for attempt in 0..3 {
        match prepare().await {
            Err(SdkError::Network(
                NetworkError::ConnectionFailed(_) | NetworkError::Timeout(_),
            )) if attempt < 2 => {
                tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt + 1))).await;
            }
            result => return result,
        }
    }
    unreachable!()
}

/// Check a ticket's payout policy against what the synth player asked for, as a wallet does
/// before sealing its key: concrete contract terms for a single competition, or a queued
/// competition's template.
///
/// A queued entry is its ticket: its id is the ticket's, and the player's key is deposited under
/// the queue's terms, not a session, so the assignment must name the queue and the terms' digest.
pub fn check_ticket_policy(
    policy: &PayoutPolicy,
    assignment: &RegistrationAssignment,
    choice: &PayoutRegistrationRequest,
    competition_id: Uuid,
    ticket_id: Uuid,
    ticket_hash: &str,
) -> Result<Consent> {
    let consent = EntryConsent::from_policy(policy)?;
    ensure!(
        consent.entry_id() == choice.entry_id
            && consent.competition_id() == competition_id
            && hex::encode(consent.ticket_hash()) == ticket_hash
            && hex::encode(consent.payout_hash()) == choice.payout_hash
            && policy.automatic_lightning_address == choice.lightning_address
            && policy.allow_invoice_fallback == choice.allow_invoice_fallback
            && policy.release_entry_key_after_payment == choice.release_entry_key_after_payment,
        "Ticket payout policy differs from the synth entry authorization"
    );
    let EntryConsent::Queued(entry) = consent else {
        return Ok(Consent {
            entry_id: choice.entry_id,
            queued: false,
            is_showdown: None,
            is_streak: None,
        });
    };
    ensure!(
        entry.entry_id == ticket_id && assignment.user_id == ticket_id,
        "A queued entry must be its ticket"
    );
    ensure!(
        (1..=2).contains(&entry.terms.number_of_places_win),
        "A queued competition's pools pay one or two places"
    );
    let (session, digest) = deposit_scope(&entry.terms)?;
    ensure!(
        Uuid::parse_str(&assignment.session_id).ok() == Some(session.uuid())
            && assignment.manifest_hash == digest,
        "The key deposit is not scoped to the queued competition's terms"
    );
    Ok(Consent {
        entry_id: ticket_id,
        queued: true,
        is_showdown: Some(matches!(
            entry.terms.observation.scoring_rules,
            ScoringRules::Showdown | ScoringRules::ShowdownAdjusted
        )),
        is_streak: Some(entry.terms.observation.scoring_rules == ScoringRules::Streak),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use coordinator_core::keymeld::{
        oracle_statement::{LineTerms, ObservationTerms, ScoringRules},
        pools::PoolRules,
        queued::{QueuedEntryTerms, QueuedTerms},
        ArkEscrowPolicy,
    };
    use dlctix::{
        bitcoin::{FeeRate, Network},
        secp::Scalar,
        MarketMaker,
    };
    use std::collections::BTreeMap;

    #[tokio::test(start_paused = true)]
    async fn key_reads_retry_connections_but_preserve_authorization_errors() {
        use keymeld_sdk::{error::NetworkError, SdkError};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = AtomicUsize::new(0);
        let result = retry_key_read(|| async {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(SdkError::Network(NetworkError::ConnectionFailed(
                    "closed".into(),
                )))
            } else {
                Ok(7)
            }
        })
        .await
        .unwrap();
        assert_eq!(result, 7);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        attempts.store(0, Ordering::SeqCst);
        let result = retry_key_read(|| async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(SdkError::InvalidInput("attestation rejected".into()))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        attempts.store(0, Ordering::SeqCst);
        let _ = retry_key_read(|| async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(SdkError::Network(NetworkError::ConnectionFailed(
                "closed".into(),
            )))
        })
        .await;
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    const START: i64 = 1_790_000_000;

    fn terms(competition_id: Uuid) -> QueuedTerms {
        QueuedTerms {
            competition_id,
            network: Network::Signet,
            market_maker: MarketMaker {
                pubkey: Scalar::from_slice(&[3; 32]).unwrap().base_point_mul(),
            },
            // The generator's x coordinate: any valid x-only key will do.
            oracle_pubkey: "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
                .into(),
            signing_date: START + 2 * 86_400,
            expiry: (START + 3 * 86_400) as u32,
            observation: ObservationTerms {
                source: "noaa_weather".into(),
                start_observation_date: START,
                end_observation_date: START + 86_400,
                targets: vec!["KORD".into()],
                scoring_fields: vec!["temp_high".into()],
                number_of_values_per_entry: 1,
                scoring_rules: ScoringRules::Lines,
                lines: vec![LineTerms {
                    target: "KORD".into(),
                    metric: "temp_high".into(),
                    lower: -1.5,
                    upper: 1.5,
                    window_hours: 24,
                }],
            },
            number_of_places_win: 1,
            multi_place_min_players: None,
            pool_rules: PoolRules::new(2, 25).unwrap(),
            stake_sats: 1_000,
            relative_locktime_block_delta: 72,
            max_fee_rate: FeeRate::from_sat_per_vb_u32(10),
            streak: None,
        }
    }

    struct Fixture {
        queue: Uuid,
        ticket: Uuid,
        ticket_hash: [u8; 32],
        choice: PayoutRegistrationRequest,
        entry: QueuedEntryTerms,
        assignment: RegistrationAssignment,
    }

    impl Fixture {
        fn new() -> Self {
            let queue = Uuid::now_v7();
            let ticket = Uuid::now_v7();
            let ticket_hash = [5; 32];
            let choice = PayoutRegistrationRequest {
                entry_id: ticket,
                payout_hash: hex::encode([6; 32]),
                lightning_address: Some("player@example.org".into()),
                allow_invoice_fallback: true,
                release_entry_key_after_payment: true,
            };
            let entry = QueuedEntryTerms {
                terms: terms(queue),
                entry_id: ticket,
                ticket_hash,
                payout_hash: [6; 32],
            };
            let (session, digest) = deposit_scope(&entry.terms).unwrap();
            let assignment = RegistrationAssignment {
                session_id: session.as_string(),
                user_id: ticket,
                manifest_hash: digest.to_vec(),
                enclave_id: 1,
                enclave_key_epoch: 1,
                enclave_public_key: String::new(),
                gateway_url: String::new(),
                trusted_pcrs: BTreeMap::new(),
                dangerous_trust_unattested_enclaves: false,
                payout_policy: None,
            };
            Self {
                queue,
                ticket,
                ticket_hash,
                choice,
                entry,
                assignment,
            }
        }

        fn policy(&self) -> PayoutPolicy {
            PayoutPolicy {
                automatic_lightning_address: self.choice.lightning_address.clone(),
                allow_invoice_fallback: true,
                release_entry_key_after_payment: true,
                contract_terms: String::new(),
                ark_escrow: Some(ArkEscrowPolicy {
                    escrow_tap_tree: "00".into(),
                    max_fee_sats: 150,
                    max_refund_fee_sats: 100,
                    checkpoint_exit_script: "00".into(),
                }),
                queued_entry: Some(self.entry.to_json().unwrap()),
            }
        }

        fn check(&self) -> Result<Consent> {
            check_ticket_policy(
                &self.policy(),
                &self.assignment,
                &self.choice,
                self.queue,
                self.ticket,
                &hex::encode(self.ticket_hash),
            )
        }
    }

    #[test]
    fn a_queued_template_consents_to_an_entry_that_is_its_ticket() {
        let fixture = Fixture::new();
        assert_eq!(
            fixture.check().unwrap(),
            Consent {
                entry_id: fixture.ticket,
                queued: true,
                is_showdown: Some(false),
                is_streak: Some(false),
            }
        );
    }

    #[test]
    fn a_queued_template_for_another_entry_queue_or_hash_is_refused() {
        let mut other_ticket = Fixture::new();
        other_ticket.ticket = Uuid::now_v7();
        other_ticket.assignment.user_id = other_ticket.ticket;
        assert!(other_ticket.check().is_err(), "entry id must be the ticket");

        let mut other_queue = Fixture::new();
        other_queue.queue = Uuid::now_v7();
        assert!(other_queue.check().is_err());

        let mut other_hash = Fixture::new();
        other_hash.ticket_hash = [9; 32];
        assert!(other_hash.check().is_err());

        let mut other_payout = Fixture::new();
        other_payout.choice.payout_hash = hex::encode([7; 32]);
        assert!(other_payout.check().is_err());

        let fixture = Fixture::new();
        let mut other_address = fixture.policy();
        other_address.automatic_lightning_address = Some("someone@example.org".into());
        assert!(
            check_ticket_policy(
                &other_address,
                &fixture.assignment,
                &fixture.choice,
                fixture.queue,
                fixture.ticket,
                &hex::encode(fixture.ticket_hash),
            )
            .is_err(),
            "the policy must name the player's own refund address"
        );
    }

    #[test]
    fn a_queued_deposit_must_be_scoped_to_the_queue_and_its_terms() {
        let mut other_session = Fixture::new();
        other_session.assignment.session_id = Uuid::now_v7().to_string();
        assert!(other_session.check().is_err());

        let mut other_digest = Fixture::new();
        other_digest.assignment.manifest_hash = vec![0; 32];
        assert!(other_digest.check().is_err());

        let mut other_user = Fixture::new();
        other_user.assignment.user_id = Uuid::now_v7();
        assert!(other_user.check().is_err());
    }

    #[test]
    fn showdown_queued_policy_is_verified_and_flagged() {
        let mut fixture = Fixture::new();
        fixture.entry.terms.observation.scoring_rules = ScoringRules::Showdown;
        let (session, digest) = deposit_scope(&fixture.entry.terms).unwrap();
        fixture.assignment.session_id = session.uuid().to_string();
        fixture.assignment.manifest_hash = digest.to_vec();
        let consent = fixture.check().unwrap();
        assert!(consent.queued);
        assert_eq!(consent.is_showdown, Some(true));
        assert_eq!(consent.is_streak, Some(false));
    }

    #[test]
    fn streak_queued_policy_is_verified_and_flagged() {
        use coordinator_core::keymeld::oracle_statement::{StreakPickMode, StreakTerms};
        let mut fixture = Fixture::new();
        let start = fixture.entry.terms.observation.start_observation_date;
        let interval = 2 * 86_400u64;
        let total_rounds = 3u32;
        let end = start + i64::from(total_rounds) * interval as i64;
        fixture.entry.terms.signing_date = end + 3 * 3600;
        fixture.entry.terms.expiry = (end + 3 * 3600 + 86_400) as u32;
        fixture.entry.terms.observation.end_observation_date = end;
        fixture.entry.terms.observation.number_of_values_per_entry = 1;
        fixture.entry.terms.observation.scoring_rules = ScoringRules::Streak;
        fixture.entry.terms.observation.lines.clear();
        fixture.entry.terms.streak = Some(Box::new(StreakTerms {
            source: fixture.entry.terms.observation.source.clone(),
            start_observation_date: start,
            end_observation_date: end,
            targets: fixture.entry.terms.observation.targets.clone(),
            scoring_fields: fixture.entry.terms.observation.scoring_fields.clone(),
            total_rounds,
            round_interval_secs: interval,
            observation_window_secs: 86_400,
            strikes_allowed: 1,
            pick_mode: StreakPickMode::AvoidTail,
        }));
        let (session, digest) = deposit_scope(&fixture.entry.terms).unwrap();
        fixture.assignment.session_id = session.uuid().to_string();
        fixture.assignment.manifest_hash = digest.to_vec();
        let consent = fixture.check().unwrap();
        assert!(consent.queued);
        assert_eq!(consent.is_showdown, Some(false));
        assert_eq!(consent.is_streak, Some(true));
    }
}
