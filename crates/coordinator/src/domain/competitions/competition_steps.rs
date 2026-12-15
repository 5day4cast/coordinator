//! The Coordinator's competition lifecycle, one step at a time, as `CompetitionRunners` drive it.
//! See `runners.rs`.

use super::*;
use crate::domain::competitions::{
    CompetitionSteps, CompetitionWakes, Lease, Pacing, Step, StepError, Wait, WorkerLeases,
};

/// Failed competitions stay visible for this long, then are cancelled so cleanup can run.
const FAILED_EXPIRY: time::Duration = time::Duration::hours(1);

impl Coordinator {
    /// Wake competitions' runners when their events happen.
    pub fn with_wakes(mut self, wakes: CompetitionWakes) -> Self {
        self.wakes = wakes;
        self
    }

    /// Name this process in worker leases, so singleton workers run in one coordinator at a time.
    pub fn with_lease_holder(mut self, holder: String, ttl: std::time::Duration) -> Self {
        self.worker_leases = Arc::new(WorkerLeases::new(
            self.competition_store.db_connection(),
            holder,
            ttl,
        ));
        self
    }

    /// Leases on the background workers that must run in one coordinator at a time.
    pub fn worker_leases(&self) -> &Arc<WorkerLeases> {
        &self.worker_leases
    }

    /// Run the competition's next step soon. Call it after committing the change it should see.
    pub fn wake_competition(&self, competition_id: Uuid) {
        self.wakes.wake(competition_id);
    }

    /// Save the competition only while this process still holds its lease.
    async fn save_leased(&self, competition: Competition, lease: &Lease) -> Result<(), StepError> {
        let id = competition.id;
        let saved = self
            .competition_store
            .update_competition_fenced(competition, lease)
            .await
            .map_err(|e| anyhow!("Failed to save competition {id}: {e}"))?;
        if saved {
            Ok(())
        } else {
            Err(StepError::LeaseLost)
        }
    }

    /// Advance one competition by one state.
    pub async fn advance_competition(
        &self,
        competition_id: Uuid,
        lease: &Lease,
        pacing: &Pacing,
    ) -> Result<Step, StepError> {
        let mut competition = self
            .competition_store
            .get_competition(competition_id)
            .await
            .map_err(|e| anyhow!("Failed to load competition {competition_id}: {e}"))?;
        let now = OffsetDateTime::now_utc();
        if competition.kind == crate::domain::competitions::CompetitionKind::Queued {
            // Registration, then pools: a queued competition runs no contract of its own.
            return self.advance_queued_competition(competition, lease).await;
        }

        // An Arkade batch moves the pot into the contract before the batch confirms. A pool an
        // earlier version failed, then cancelled, while it waited for that confirmation is picked
        // up again, as a stranded settlement is: nothing else would ever move its pot.
        if competition.funding_broadcasted_at.is_some()
            && competition.funding_confirmed_at.is_none()
            && (competition.failed_at.is_some() || competition.cancelled_at.is_some())
            && self
                .competition_store
                .ark_commitment(competition_id)
                .await
                .map_err(|e| {
                    anyhow!("Failed to read competition {competition_id}'s Arkade commitment: {e}")
                })?
                .is_some()
            && competition.resume_funded_kickoff()
        {
            warn!(
                "Resuming competition {competition_id}: an Arkade batch funded its contract, but \
                 it was stopped as failed or cancelled while its funding confirmed"
            );
        }
        if competition.resume_stranded_settlement() {
            warn!(
                "Resuming settlement of competition {competition_id}: its contract holds the pot \
                 on-chain, but it was stopped as failed or cancelled"
            );
        }
        if competition.is_cancelled() || competition.is_completed() {
            return Ok(Step::Finished);
        }
        if let Some(failed_at) = competition.failed_at {
            let cancel_at = failed_at + FAILED_EXPIRY;
            if now < cancel_at {
                return Ok(Step::Next(Wait::Until(cancel_at)));
            }
            competition.cancelled_at = Some(now);
            self.save_leased(competition, lease).await?;
            info!("Auto-cancelled failed competition {competition_id}");
            return Ok(Step::Finished);
        }
        if self
            .cancel_unstarted_for_settle_only(&competition, lease)
            .await
            .map_err(|e| anyhow!("Cannot cancel unstarted competition {competition_id}: {e:#}"))?
        {
            return Ok(Step::Finished);
        }
        if competition.unfilled_admission_expired(now) {
            let cancelled = self
                .competition_store
                .cancel_unfilled_at_deadline(&competition, lease)
                .await
                .map_err(|e| {
                    anyhow!("Failed to close unfilled competition {competition_id}: {e}")
                })?;
            if !cancelled {
                // The roster may have filled after our read. Reload before
                // advancing; do not release its invoices from a stale snapshot.
                return Ok(Step::Next(Wait::Now));
            }
            info!("Cancelled unfilled competition {competition_id} at entry close");
            self.release_held_invoices(competition_id).await;
            return Ok(Step::Finished);
        }
        if competition.is_expired_at(now) {
            competition.cancelled_at = Some(now);
            self.save_leased(competition, lease).await?;
            info!("Cancelled expired competition {competition_id}");
            self.release_held_invoices(competition_id).await;
            return Ok(Step::Finished);
        }
        if competition.kind == crate::domain::competitions::CompetitionKind::Pool
            && competition.event_created_at.is_none()
        {
            // A pool registers its players' deposits in a session made for it at kickoff, and
            // creates its oracle event from the queue's frozen lines. One that cannot get both
            // in time fails, and its escrows are refunded.
            if let Err(e) = self.prepare_pool(&mut competition).await {
                if now - competition.created_at < super::queued_kickoff::POOL_SETUP_DEADLINE {
                    return Err(StepError::Failed(e));
                }
                error!(
                    "Pool {competition_id} has no Keymeld session or oracle event and fails: {e:#}"
                );
                let failed_at = now;
                competition.failed_at = Some(failed_at);
                competition
                    .errors
                    .push(CompetitionError::FailedCreateTransaction(e.to_string()));
                self.save_leased(competition, lease).await?;
                return Ok(Step::Next(Wait::Until(failed_at + FAILED_EXPIRY)));
            }
        }
        if competition.kind == crate::domain::competitions::CompetitionKind::Single
            && competition.event_created_at.is_some()
            && competition.contract_parameters.is_some()
            && competition.entries_submitted_at.is_none()
        {
            // v2.22.0 held a single competition's entries until its start and built its contract
            // meanwhile. One left that way sends them to the oracle now, wherever its contract
            // is: picks no longer change once entered.
            match self.submit_entries_to_oracle(&mut competition).await {
                Ok(_) => {
                    self.save_leased(competition, lease).await?;
                    info!("Sent competition {competition_id}'s held entries to the oracle");
                    return Ok(Step::Next(Wait::Now));
                }
                // Tried again at the next step; the rest of the lifecycle carries on meanwhile.
                Err(e) => error!("Cannot send competition {competition_id}'s held entries: {e:#}"),
            }
        }
        self.renew_funding_reservation(&competition)
            .await
            .map_err(|e| anyhow!("Cannot reserve funding inputs: {e}"))?;

        // Most steps find nothing to do. Their competition is not saved again: each save
        // rewrites the whole row, signed contract included, and the database replicates it.
        let loaded = CompetitionStore::update_columns(&competition).ok();
        let status: CompetitionStatus = competition.into();
        let before = status.state_name();
        let next = self.process_status(status).await;
        let moved_to = next.state_name();
        // Name and schedule the state the next step will load, which is derived from the stored
        // fields, so the log never reports a transition the database does not hold.
        let stored = CompetitionStatus::from(next.into_competition());
        let after = stored.state_name();
        if after != moved_to {
            // Every state a step moves to has stored fields that imply it. One that does not is
            // lost on reload, so the competition repeats the same step and cannot progress.
            if self
                .reported
                .is_new("unstored state", competition_id, moved_to)
            {
                warn!(
                    "Competition {competition_id} moved to {moved_to}, but its stored fields \
                     reload it as {after}, so it cannot progress"
                );
            } else {
                debug!("Competition {competition_id} moved to {moved_to} again, stored as {after}");
            }
        }
        let wait = if after != before && stored.is_immediate_transition() {
            Wait::Now
        } else {
            Wait::Until(stored.next_check(OffsetDateTime::now_utc(), pacing.idle))
        };
        let competition = stored.into_competition();
        let died = competition.is_failed() || competition.is_cancelled();
        let failed_at = competition.failed_at;
        if loaded.is_none() || CompetitionStore::update_columns(&competition).ok() != loaded {
            self.save_leased(competition, lease).await?;
        }
        if after != before {
            info!("Competition {competition_id} transitioned {before} -> {after}");
        } else {
            debug!("Competition {competition_id} is still {after}");
        }
        if died {
            self.release_held_invoices(competition_id).await;
            return Ok(match failed_at {
                Some(failed_at) => Step::Next(Wait::Until(failed_at + FAILED_EXPIRY)),
                None => Step::Finished,
            });
        }
        Ok(Step::Next(wait))
    }

    /// Cleanup has its own work queue: cancelled competitions are excluded from active lifecycle
    /// processing, but their invoices and time-locked escrows still need retries after outages
    /// or maturity.
    ///
    /// A queued competition whose pools have all finished is marked finished too.
    ///
    /// Then the Keymeld registrations players sent before paying are deleted once nothing will
    /// use them: those of released reservations, and those of competitions that ended with no
    /// refund left to sign.
    ///
    /// Last, the Keymeld signing state of competitions paid out for longer than the retention
    /// period is deleted (`signing_retention.rs`), after this pass's refunds, which use it.
    pub async fn clean_up_competitions(&self) -> Result<(), anyhow::Error> {
        for competition_id in self
            .competition_store
            .get_competitions_pending_cleanup(self.escrow_enabled)
            .await?
        {
            self.release_held_invoices(competition_id).await;
            self.reclaim_escrows(competition_id).await;
            self.refund_ark_escrows(competition_id).await;
        }
        let finished = self.competition_store.finish_formed_queues().await?;
        if finished > 0 {
            info!("{finished} queued competitions finished with all their pools");
        }
        let purged = self.competition_store.purge_ticket_registrations().await?;
        if purged > 0 {
            debug!("Deleted {purged} Keymeld registrations that nothing will use");
        }
        if let Err(error) = self.retire_signing_state().await {
            warn!("Keymeld signing-state retention: {error:#}");
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl CompetitionSteps for Coordinator {
    async fn step(
        &self,
        competition_id: Uuid,
        lease: &Lease,
        pacing: &Pacing,
    ) -> Result<Step, StepError> {
        self.advance_competition(competition_id, lease, pacing)
            .await
    }

    async fn active_competitions(&self) -> Result<Vec<Uuid>, anyhow::Error> {
        Ok(self.competition_store.active_competition_ids().await?)
    }

    async fn clean_up(&self) -> Result<(), anyhow::Error> {
        self.clean_up_competitions().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::KeymeldSettings,
        infra::{
            bitcoin_mock::MockBitcoinClient,
            db::{DBConnection, DatabasePoolConfig, DatabaseType},
            keymeld::KeymeldService,
            lightning_mock::MockLnClient,
            lnurl_mock::MockLnurlPay,
            oracle_mock::MockOracle,
        },
    };
    use bitcoin::Network;

    fn parameters() -> ContractParameters {
        ContractParameters {
            market_maker: dlctix::MarketMaker {
                pubkey: Scalar::from_slice(&[9; 32]).unwrap().base_point_mul(),
            },
            players: [1, 3]
                .into_iter()
                .map(|key| Player {
                    pubkey: Scalar::from_slice(&[key; 32]).unwrap().base_point_mul(),
                    ticket_hash: dlctix::hashlock::sha256(&[key + 10; 32]),
                    payout_hash: dlctix::hashlock::sha256(&[key + 1; 32]),
                })
                .collect(),
            event: dlctix::EventLockingConditions {
                locking_points: vec![Scalar::from_slice(&[10; 32])
                    .unwrap()
                    .base_point_mul()
                    .into()],
                expiry: None,
            },
            outcome_payouts: BTreeMap::from([(
                Outcome::Attestation(0),
                PayoutWeights::from([(0, 100)]),
            )]),
            fee_rate: FeeRate::from_sat_per_vb_u32(1),
            funding_value: Amount::from_sat(100_000),
            relative_locktime_block_delta: 72,
            anchor: None,
            outcome_bound_splits: false,
        }
    }

    /// Without Keymeld nothing stores AwaitingSignatures, so a competition whose contract is
    /// built waits for its players' nonces as ContractCreated, the state it reloads as. It used
    /// to move to AwaitingSignatures in memory on every step, lose that on reload, and never
    /// sign.
    #[tokio::test]
    async fn a_legacy_contract_waits_for_nonces_in_the_state_it_reloads_as() {
        let directory = tempfile::tempdir().unwrap();
        let database = DBConnection::new(
            directory.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let coordinator = Coordinator::new(
            Arc::new(MockOracle::new([12; 32])),
            CompetitionStore::new(database.clone()),
            Arc::new(MockBitcoinClient::new(Network::Regtest)),
            Arc::new(MockLnClient::new()),
            Arc::new(MockLnurlPay::new(Network::Regtest)),
            Arc::new(
                KeymeldService::new(KeymeldSettings::default(), Uuid::now_v7(), &[1; 32]).unwrap(),
            ),
            None,
            72,
            1,
            "legacy-signing-test".into(),
            false,
            1,
        )
        .await
        .unwrap();
        assert!(!coordinator.is_keymeld_enabled());

        let now = OffsetDateTime::now_utc();
        let mut competition = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now + time::Duration::hours(3),
            start_observation_date: now + time::Duration::hours(1),
            end_observation_date: now + time::Duration::hours(2),
            locations: vec!["KDEN".into()],
            number_of_values_per_entry: 3,
            number_of_places_win: 1,
            total_allowed_entries: 2,
            entry_fee: 50_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(0),
            total_competition_pool: 100_000,
            relative_locktime_block_delta: Some(72),
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        competition.total_entries = 2;
        competition.total_paid_entries = 2;
        // One player has sent nonces; the other has not yet.
        competition.total_entry_nonces = 1;
        competition.contract_parameters = Some(parameters());
        competition.contracted_at = Some(now);
        competition.public_nonces = Some(SigMap {
            by_outcome: BTreeMap::new(),
            by_win_condition: BTreeMap::new(),
        });

        let status = CompetitionStatus::from(competition);
        assert_eq!(status.state_name(), "contract_created");
        let next = coordinator.process_status(status).await;
        assert_eq!(next.state_name(), "contract_created");
        assert_eq!(
            CompetitionStatus::from(next.into_competition()).state_name(),
            "contract_created",
            "the state a waiting legacy contract moves to is the one it reloads as"
        );
        database.close().await.unwrap();
    }

    /// A single competition whose seats filled, with its oracle event and contract built but its
    /// entries still with the coordinator, as v2.22.0 held them until the start. Its two paid
    /// entries picked Under for KDEN's high.
    async fn held_single(
        store: &CompetitionStore,
        database: &DBConnection,
        oracle: &MockOracle,
    ) -> (Competition, Vec<Uuid>) {
        use crate::infra::oracle::Oracle;
        let now = OffsetDateTime::now_utc();
        let start = now + time::Duration::minutes(10);
        let event = CreateEvent {
            id: Uuid::now_v7(),
            signing_date: start + time::Duration::hours(3),
            start_observation_date: start,
            end_observation_date: start + time::Duration::hours(2),
            locations: vec!["KDEN".into()],
            number_of_values_per_entry: 1,
            number_of_places_win: 1,
            total_allowed_entries: 2,
            entry_fee: 50_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(0),
            total_competition_pool: 100_000,
            relative_locktime_block_delta: Some(72),
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        };
        let created = oracle.create_event(event.clone()).await.unwrap();
        let mut competition = Competition::new(&event);
        competition.total_entries = 2;
        competition.total_paid_entries = 2;
        competition.event_announcement = Some(created.event_announcement);
        competition.event_created_at = Some(now);
        competition.contract_parameters = Some(parameters());
        competition.contracted_at = Some(now);
        store
            .add_competition_with_tickets(competition.clone(), vec![])
            .await
            .unwrap();
        store
            .update_competitions(vec![competition.clone()])
            .await
            .unwrap();
        let mut entries = Vec::new();
        for player in ["alice", "bob"] {
            let (ticket, entry) = (Uuid::now_v7(), Uuid::now_v7());
            let submission = serde_json::to_vec(&crate::infra::oracle::AddEventEntry {
                opening_pick: None,
                id: entry,
                event_id: event.id,
                expected_observations: vec![crate::infra::oracle::WeatherChoices {
                    stations: "KDEN".into(),
                    temp_high: Some(crate::infra::oracle::ValueOptions::Under),
                    temp_low: None,
                    wind_speed: None,
                }],
                captain: None,
            })
            .unwrap();
            let competition_id = event.id.to_string();
            database
                .execute_write(move |conn| {
                    Box::pin(async move {
                        sqlx::query(
                            "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_by,
                                reserved_at, paid_at, settled_at)
                             VALUES (?, ?, 'preimage', ?, ?, datetime('now'), datetime('now'),
                                datetime('now'))",
                        )
                        .bind(ticket.to_string())
                        .bind(&competition_id)
                        .bind(format!("{:064x}", ticket.as_u128()))
                        .bind(player)
                        .execute(&mut *conn)
                        .await?;
                        sqlx::query(
                            "INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey,
                                payout_hash, entry_submission)
                             VALUES (?, ?, ?, ?, ?, ?, ?)",
                        )
                        .bind(entry.to_string())
                        .bind(&competition_id)
                        .bind(ticket.to_string())
                        .bind(player)
                        .bind(format!("key-{entry}"))
                        .bind(format!("payout-{entry}"))
                        .bind(submission)
                        .execute(&mut *conn)
                        .await?;
                        Ok(())
                    })
                })
                .await
                .unwrap();
            entries.push(entry);
        }
        (competition, entries)
    }

    /// v2.22.0 held a single competition's entries until its start and built its contract
    /// meanwhile. One it left that way sends them to the oracle at its next step, once, and its
    /// contract carries on where it was.
    #[tokio::test]
    async fn a_single_competition_s_held_entries_go_to_the_oracle_at_its_next_step() {
        let directory = tempfile::tempdir().unwrap();
        let database = DBConnection::new(
            directory.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let oracle = Arc::new(MockOracle::new([12; 32]));
        let coordinator = Coordinator::new(
            oracle.clone(),
            CompetitionStore::new(database.clone()),
            Arc::new(MockBitcoinClient::new(Network::Regtest)),
            Arc::new(MockLnClient::new()),
            Arc::new(MockLnurlPay::new(Network::Regtest)),
            Arc::new(
                KeymeldService::new(KeymeldSettings::default(), Uuid::now_v7(), &[1; 32]).unwrap(),
            ),
            None,
            72,
            1,
            "held-entries-test".into(),
            false,
            1,
        )
        .await
        .unwrap();
        let store = &coordinator.competition_store;
        let lease = |id: Uuid| async move {
            store
                .acquire_lease(
                    &Lease::competition_resource(id),
                    "held-entries-test",
                    std::time::Duration::from_secs(60),
                )
                .await
                .unwrap()
                .unwrap()
        };
        // Its contract waits for nonces, so nothing else wakes it for an hour.
        let pacing = Pacing {
            idle: std::time::Duration::from_secs(3600),
            ..Pacing::default()
        };

        let (held, entries) = held_single(store, &database, &oracle).await;
        assert_eq!(
            CompetitionStatus::from(held.clone()).state_name(),
            "contract_created"
        );
        assert!(oracle.submitted_entries(&held.id).is_empty());

        let step = coordinator
            .advance_competition(held.id, &lease(held.id).await, &pacing)
            .await
            .unwrap();
        assert!(matches!(step, Step::Next(Wait::Now)));
        let sent = oracle.submitted_entries(&held.id);
        assert_eq!(sent.len(), 1);
        let mut ids: Vec<Uuid> = sent[0].entries.iter().map(|entry| entry.id).collect();
        ids.sort();
        let mut expected = entries.clone();
        expected.sort();
        assert_eq!(ids, expected);
        let reloaded = store.get_competition(held.id).await.unwrap();
        assert!(reloaded.entries_submitted_at.is_some());
        assert_eq!(
            CompetitionStatus::from(reloaded).state_name(),
            "contract_created",
            "the contract carries on where it was"
        );

        // Sent once.
        coordinator
            .advance_competition(held.id, &lease(held.id).await, &pacing)
            .await
            .unwrap();
        assert_eq!(oracle.submitted_entries(&held.id).len(), 1);
        database.close().await.unwrap();
    }

    /// A step that changes nothing skips its save, which compares the stored columns of the
    /// competition it loaded with those after the step. A reloaded competition must compare
    /// equal to its stored self, and any change must show.
    #[tokio::test]
    async fn an_unchanged_competition_compares_equal_after_a_reload() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let store = &coordinator.competition_store;
        let competition = funded_competition();
        store
            .add_competition_with_tickets(competition.clone(), vec![])
            .await
            .unwrap();
        store
            .update_competitions(vec![competition.clone()])
            .await
            .unwrap();

        let loaded = store.get_competition(competition.id).await.unwrap();
        let columns = CompetitionStore::update_columns(&loaded).unwrap();
        let reloaded = store.get_competition(competition.id).await.unwrap();
        assert_eq!(
            CompetitionStore::update_columns(&reloaded).unwrap(),
            columns
        );

        let mut errored = loaded.clone();
        errored
            .errors
            .push(CompetitionError::FailedCreateTransaction("retry".into()));
        assert_ne!(CompetitionStore::update_columns(&errored).unwrap(), columns);
        let mut completed = loaded;
        completed.completed_at = Some(OffsetDateTime::now_utc());
        assert_ne!(
            CompetitionStore::update_columns(&completed).unwrap(),
            columns
        );
        database.close().await.unwrap();
    }

    async fn test_coordinator(directory: &std::path::Path) -> (Coordinator, DBConnection) {
        let database = DBConnection::new(
            directory.to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let coordinator = Coordinator::new(
            Arc::new(MockOracle::new([12; 32])),
            CompetitionStore::new(database.clone()),
            Arc::new(MockBitcoinClient::new(Network::Regtest)),
            Arc::new(MockLnClient::new()),
            Arc::new(MockLnurlPay::new(Network::Regtest)),
            Arc::new(
                KeymeldService::new(KeymeldSettings::default(), Uuid::now_v7(), &[1; 32]).unwrap(),
            ),
            None,
            72,
            1,
            "settlement-test".into(),
            false,
            1,
        )
        .await
        .unwrap();
        (coordinator, database)
    }

    /// A filled competition whose contract funding has confirmed, so the pot is on-chain.
    fn funded_competition() -> Competition {
        let now = OffsetDateTime::now_utc();
        let mut competition = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now - time::Duration::hours(1),
            start_observation_date: now - time::Duration::hours(3),
            end_observation_date: now - time::Duration::hours(2),
            locations: vec!["KDEN".into()],
            number_of_values_per_entry: 3,
            number_of_places_win: 1,
            total_allowed_entries: 2,
            entry_fee: 50_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(0),
            total_competition_pool: 100_000,
            relative_locktime_block_delta: Some(72),
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        competition.total_entries = 2;
        competition.total_paid_entries = 2;
        competition.contract_parameters = Some(parameters());
        competition.contracted_at = Some(now - time::Duration::hours(4));
        competition.signed_at = Some(now - time::Duration::hours(4));
        competition.funding_broadcasted_at = Some(now - time::Duration::hours(4));
        competition.funding_confirmed_at = Some(now - time::Duration::hours(4));
        competition.funding_settled_at = Some(now - time::Duration::hours(4));
        competition.awaiting_attestation_at = Some(now - time::Duration::hours(4));
        competition
    }

    /// Settling a funded contract that errs (here: it has no signed contract to build the next
    /// transaction from) stays in its state to try again. It used to fail at the first error and
    /// be cancelled an hour later, leaving the pot in the contract's outputs.
    #[tokio::test]
    async fn settlement_errors_are_retried_instead_of_failing_the_competition() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let now = OffsetDateTime::now_utc();

        let mut outcome = funded_competition();
        outcome.outcome_broadcasted_at = Some(now);
        let mut delta = funded_competition();
        delta.outcome_broadcasted_at = Some(now);
        delta.delta_broadcasted_at = Some(now);

        for (competition, state) in [
            (outcome, "outcome_broadcasted"),
            (delta, "delta_broadcasted"),
        ] {
            let mut status = CompetitionStatus::from(competition);
            assert_eq!(status.state_name(), state);
            // More errors than a pre-funding step tolerates before it fails.
            for _ in 0..(KEPT_SETTLEMENT_ERRORS + 3) {
                status = coordinator.process_status(status).await;
                assert_eq!(
                    status.state_name(),
                    state,
                    "an error does not end settlement"
                );
            }
            let competition = status.into_competition();
            assert!(competition.failed_at.is_none());
            assert!(competition.cancelled_at.is_none());
            assert_eq!(
                competition.errors.len(),
                KEPT_SETTLEMENT_ERRORS,
                "the latest errors are kept, and the list stays bounded"
            );
            assert_eq!(
                CompetitionStatus::from(competition).state_name(),
                state,
                "it reloads in the state it retries from"
            );
        }
        database.close().await.unwrap();
    }

    /// An Arkade competition whose contract is built and whose keygen is done, so its next step
    /// runs the kickoff batch. Registration closed `closed_ago` before now.
    fn awaiting_kickoff(closed_ago: time::Duration) -> Competition {
        let now = OffsetDateTime::now_utc();
        let start = now - closed_ago;
        let mut competition = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: start + time::Duration::hours(3),
            start_observation_date: start,
            end_observation_date: start + time::Duration::hours(2),
            locations: vec!["KDEN".into()],
            number_of_values_per_entry: 3,
            number_of_places_win: 1,
            total_allowed_entries: 2,
            entry_fee: 50_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(0),
            total_competition_pool: 100_000,
            relative_locktime_block_delta: Some(72),
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        competition.total_entries = 2;
        competition.total_paid_entries = 2;
        competition.contract_parameters = Some(parameters());
        competition.contracted_at = Some(start);
        competition.keymeld_keygen_completed_at = Some(start);
        competition
    }

    /// The Arkade server failing every batch, as it did for thirteen minutes on 2026-09-30.
    fn server_failure() -> anyhow::Error {
        anyhow!("INTERNAL_ERROR (0): failed to create commitment tx: failed to estimate fee")
            .context("fund the pool in a batch")
    }

    #[test]
    fn a_kickoff_waits_as_long_as_a_failed_kickoff_check_would() {
        let hour = time::Duration::hours(1);
        let competition = awaiting_kickoff(time::Duration::minutes(10));
        let start = competition.event_submission.start_observation_date;
        assert_eq!(competition.kickoff_deadline(hour), start + hour);

        // Never past the point it expires waiting for signatures.
        assert_eq!(
            competition.kickoff_deadline(time::Duration::hours(5)),
            competition.contracted_at.unwrap() + time::Duration::hours(2)
        );
        let mut never_contracted = competition.clone();
        never_contracted.contracted_at = None;
        assert_eq!(never_contracted.kickoff_deadline(hour), start + hour);
    }

    /// Kickoff attempts run about a minute apart, so a competition used to fail after a few
    /// failed batches, minutes into an outage of the Arkade server, and refund every entry.
    #[test]
    fn failed_batches_before_the_deadline_leave_the_kickoff_retrying() {
        let now = OffsetDateTime::now_utc();
        let mut competition = awaiting_kickoff(time::Duration::minutes(10));
        // Earlier errors of other kinds still count toward aborting.
        competition.errors =
            vec![CompetitionError::FailedEscrowConfirmation("timed out".into()); 2];
        let deadline = now + time::Duration::minutes(50);
        let counted = crate::metrics::COMPETITION_STEP_FAILURES.get();

        let mut status = CompetitionStatus::from(competition);
        for minute in 0..12 {
            status = kickoff_failed(
                status,
                &server_failure(),
                deadline,
                now + time::Duration::minutes(minute),
            );
            assert_eq!(status.state_name(), "awaiting_signatures");
        }
        assert!(
            crate::metrics::COMPETITION_STEP_FAILURES.get() >= counted + 12,
            "each failed attempt is counted"
        );
        let competition = status.into_competition();
        assert!(competition.failed_at.is_none());
        assert_eq!(
            competition.errors.len(),
            2,
            "failed batches are not counted"
        );
        assert!(!competition.should_abort());
        assert_eq!(
            CompetitionStatus::from(competition).state_name(),
            "awaiting_signatures",
            "it reloads in the state it retries from"
        );
    }

    #[test]
    fn a_failed_batch_at_the_deadline_fails_the_competition_with_the_server_error() {
        let now = OffsetDateTime::now_utc();
        let status = CompetitionStatus::from(awaiting_kickoff(time::Duration::minutes(60)));
        let counted = crate::metrics::COMPETITION_STEP_FAILURES.get();

        let failed = kickoff_failed(status, &server_failure(), now, now);
        assert_eq!(failed.state_name(), "failed");
        assert!(crate::metrics::COMPETITION_STEP_FAILURES.get() > counted);
        let competition = failed.into_competition();
        assert!(competition.failed_at.is_some());
        let reason = competition.errors.last().unwrap().to_string();
        assert!(
            reason.contains("failed to estimate fee") && reason.contains("deadline"),
            "{reason}"
        );
    }

    #[test]
    fn other_errors_still_abort_after_six() {
        let mut competition = awaiting_kickoff(time::Duration::minutes(10));
        competition.errors = vec![CompetitionError::FailedFundingConfirmation("no tip".into()); 5];
        assert!(!competition.should_abort());
        competition
            .errors
            .push(CompetitionError::FailedFundingConfirmation("no tip".into()));
        assert!(competition.should_abort());
    }

    /// Through the step itself: a kickoff that cannot run (here Arkade is not configured) is
    /// retried until the deadline, and fails the competition after it.
    #[tokio::test]
    async fn the_kickoff_step_retries_until_its_deadline_and_then_fails() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let store = &coordinator.competition_store;

        let retrying = awaiting_kickoff(time::Duration::minutes(10));
        let late = awaiting_kickoff(time::Duration::minutes(90));
        let fee_wait = time::Duration::seconds(coordinator.kickoff_check.fee_wait_secs as i64);
        assert!(retrying.kickoff_deadline(fee_wait) > OffsetDateTime::now_utc());
        assert!(late.kickoff_deadline(fee_wait) <= OffsetDateTime::now_utc());
        for competition in [&retrying, &late] {
            store
                .add_competition_with_tickets(competition.clone(), vec![])
                .await
                .unwrap();
            store.mark_ark_funded(competition.id).await.unwrap();
        }

        let mut status = CompetitionStatus::from(retrying);
        for _ in 0..(6 + 2) {
            status = coordinator.process_status(status).await;
            assert_eq!(status.state_name(), "awaiting_signatures");
        }
        assert!(status.into_competition().errors.is_empty());

        let failed = coordinator
            .process_status(CompetitionStatus::from(late))
            .await;
        assert_eq!(failed.state_name(), "failed");
        let reason = failed.into_competition().errors.last().unwrap().to_string();
        assert!(reason.contains("Arkade is not configured"), "{reason}");
        database.close().await.unwrap();
    }

    /// Competitions an earlier version failed, then cancelled, while their contract held the pot
    /// on-chain are picked up again and settle; ones that never had a funded contract stay
    /// cancelled.
    #[tokio::test]
    async fn stranded_settlements_resume_and_unfunded_cancellations_stay() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let store = &coordinator.competition_store;
        let now = OffsetDateTime::now_utc();

        let mut stranded = funded_competition();
        stranded.outcome_broadcasted_at = Some(now - time::Duration::hours(3));
        stranded.delta_broadcasted_at = Some(now - time::Duration::hours(1));
        stranded.failed_at = Some(now - time::Duration::hours(1));
        stranded.cancelled_at = Some(now);

        let mut unfunded = funded_competition();
        unfunded.funding_broadcasted_at = None;
        unfunded.funding_confirmed_at = None;
        unfunded.funding_settled_at = None;
        unfunded.awaiting_attestation_at = None;
        unfunded.failed_at = Some(now - time::Duration::hours(1));
        unfunded.cancelled_at = Some(now);

        let mut settled = funded_competition();
        settled.outcome_broadcasted_at = Some(now - time::Duration::hours(3));
        settled.completed_at = Some(now);

        for competition in [&stranded, &unfunded, &settled] {
            store
                .add_competition_with_tickets(competition.clone(), vec![])
                .await
                .unwrap();
        }
        store
            .update_competitions(vec![stranded.clone(), unfunded.clone(), settled.clone()])
            .await
            .unwrap();

        let active = store.active_competition_ids().await.unwrap();
        assert!(
            active.contains(&stranded.id),
            "the stranded pot is swept again"
        );
        assert!(!active.contains(&unfunded.id));
        assert!(!active.contains(&settled.id));

        let mut resumed = store.get_competition(stranded.id).await.unwrap();
        assert!(resumed.resume_stranded_settlement());
        assert_eq!(
            CompetitionStatus::from(resumed.clone()).state_name(),
            "delta_broadcasted",
            "it resumes where settlement stopped"
        );
        assert!(!resumed.resume_stranded_settlement(), "only once");

        let mut unfunded = store.get_competition(unfunded.id).await.unwrap();
        assert!(!unfunded.resume_stranded_settlement());
        assert!(unfunded.is_cancelled());
        let mut settled = store.get_competition(settled.id).await.unwrap();
        assert!(!settled.resume_stranded_settlement());
        database.close().await.unwrap();
    }

    /// A competition still taking entries, that nobody has entered yet.
    fn open_competition() -> Competition {
        let now = OffsetDateTime::now_utc();
        Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now + time::Duration::hours(30),
            start_observation_date: now + time::Duration::hours(6),
            end_observation_date: now + time::Duration::hours(24),
            locations: vec!["KDEN".into()],
            number_of_values_per_entry: 1,
            number_of_places_win: 1,
            total_allowed_entries: 3,
            entry_fee: 5_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(5),
            total_competition_pool: 15_000,
            relative_locktime_block_delta: Some(72),
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        })
    }

    async fn lease(coordinator: &Coordinator, competition_id: Uuid) -> Lease {
        coordinator
            .competition_store
            .acquire_lease(
                &Lease::competition_resource(competition_id),
                "settle-only-test",
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap()
            .expect("a free lease")
    }

    /// In settle-only mode nothing takes new money: no competition is created, no ticket issued
    /// and no entry accepted. Without it the same requests get past the mode.
    #[tokio::test]
    async fn settle_only_mode_refuses_competitions_tickets_and_entries() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let coordinator =
            coordinator.with_settle_only(true, crate::config::SettleOnlyUnstarted::Refund);
        assert!(coordinator.settle_only());
        let open = open_competition();
        coordinator
            .competition_store
            .add_competition_with_tickets(open.clone(), vec![])
            .await
            .unwrap();

        let created = coordinator
            .create_competition(open_competition().event_submission)
            .await;
        assert!(matches!(created, Err(Error::SettleOnly)), "{created:?}");
        let btc_pubkey: BitcoinPublicKey =
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
                .parse()
                .unwrap();
        let ticket = coordinator
            .request_ticket("player".into(), open.id, btc_pubkey)
            .await;
        assert!(matches!(ticket, Err(Error::SettleOnly)));
        let entry = coordinator
            .add_entry(
                "player".into(),
                AddEntry {
                    opening_pick: None,
                    id: Uuid::now_v7(),
                    ticket_id: Uuid::now_v7(),
                    ephemeral_pubkey: btc_pubkey.to_string(),
                    payout_hash: hex::encode([1; 32]),
                    event_id: open.id,
                    expected_observations: vec![],
                    captain: None,
                    encrypted_keymeld_private_key: None,
                    keymeld_auth_pubkey: None,
                    keymeld_registration_context: None,
                    keymeld_escrow_policy: None,
                },
            )
            .await;
        assert!(matches!(entry, Err(Error::SettleOnly)));
        assert_eq!(Error::SettleOnly.to_string(), "Entries are paused");
        database.close().await.unwrap();

        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        assert!(!coordinator.settle_only());
        let ticket = coordinator
            .request_ticket("player".into(), Uuid::now_v7(), btc_pubkey)
            .await;
        assert!(!matches!(ticket, Err(Error::SettleOnly)));
        database.close().await.unwrap();
    }

    /// In settle-only mode a competition that has not kicked off is cancelled, so cleanup
    /// refunds it, while one whose contract is funded keeps settling. With unstarted
    /// competitions kicked off instead, an open one is left to run.
    #[tokio::test]
    async fn settle_only_mode_refunds_unstarted_competitions_and_settles_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let coordinator =
            coordinator.with_settle_only(true, crate::config::SettleOnlyUnstarted::Refund);
        let store = &coordinator.competition_store;
        let open = open_competition();
        let funded = funded_competition();
        assert!(!super::super::settle_only::has_kicked_off(&open));
        assert!(super::super::settle_only::has_kicked_off(&funded));
        for competition in [&open, &funded] {
            store
                .add_competition_with_tickets(competition.clone(), vec![])
                .await
                .unwrap();
        }
        store
            .update_competitions(vec![funded.clone()])
            .await
            .unwrap();

        let pacing = Pacing::default();
        let step = coordinator
            .advance_competition(open.id, &lease(&coordinator, open.id).await, &pacing)
            .await
            .unwrap();
        assert!(matches!(step, Step::Finished));
        assert!(store.get_competition(open.id).await.unwrap().is_cancelled());

        let step = coordinator
            .advance_competition(funded.id, &lease(&coordinator, funded.id).await, &pacing)
            .await;
        assert!(!matches!(step, Ok(Step::Finished)));
        let funded = store.get_competition(funded.id).await.unwrap();
        assert!(!funded.is_cancelled() && funded.failed_at.is_none());
        database.close().await.unwrap();

        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let coordinator =
            coordinator.with_settle_only(true, crate::config::SettleOnlyUnstarted::Kickoff);
        let open = open_competition();
        coordinator
            .competition_store
            .add_competition_with_tickets(open.clone(), vec![])
            .await
            .unwrap();
        let step = coordinator
            .advance_competition(
                open.id,
                &lease(&coordinator, open.id).await,
                &Pacing::default(),
            )
            .await
            .unwrap();
        assert!(!matches!(step, Step::Finished));
        assert!(!coordinator
            .competition_store
            .get_competition(open.id)
            .await
            .unwrap()
            .is_cancelled());
        database.close().await.unwrap();
    }

    /// A funded competition waiting for its funding to confirm, with no funding transaction to
    /// look up, so every check of it fails as a chain outage does.
    fn funding_unreadable() -> Competition {
        let mut competition = funded_competition();
        competition.funding_confirmed_at = None;
        competition.funding_settled_at = None;
        competition.awaiting_attestation_at = None;
        competition.funding_transaction = None;
        competition
    }

    /// Chain checks that fail while the funding confirms are retried, backing off, and never
    /// fail the competition: six in a row used to fail it for good with the pot in the contract.
    #[tokio::test]
    async fn funding_checks_that_cannot_read_the_chain_keep_retrying_and_back_off() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let idle = std::time::Duration::from_secs(15);

        let mut status = CompetitionStatus::from(funding_unreadable());
        assert_eq!(status.state_name(), "funding_broadcasted");
        let now = OffsetDateTime::now_utc();
        assert_eq!(status.next_check(now, idle), now + idle);
        for _ in 0..(KEPT_SETTLEMENT_ERRORS + 4) {
            status = coordinator.process_status(status).await;
            assert_eq!(status.state_name(), "funding_broadcasted");
        }
        let now = OffsetDateTime::now_utc();
        assert_eq!(
            status.next_check(now, idle),
            now + crate::domain::competitions::states::MAX_FUNDING_CHECK_BACKOFF,
            "repeated failures back off to the longest wait"
        );
        let competition = status.into_competition();
        assert!(competition.failed_at.is_none() && competition.cancelled_at.is_none());
        assert_eq!(competition.errors.len(), KEPT_SETTLEMENT_ERRORS);
        assert_eq!(competition.failed_funding_checks(), KEPT_SETTLEMENT_ERRORS);
        assert_eq!(
            CompetitionStatus::from(competition.clone()).state_name(),
            "funding_broadcasted",
            "it reloads in the state it retries from"
        );

        // The gauge counts it while its checks fail.
        let store = &coordinator.competition_store;
        store
            .add_competition_with_tickets(competition.clone(), vec![])
            .await
            .unwrap();
        store
            .update_competitions(vec![competition.clone()])
            .await
            .unwrap();
        assert_eq!(
            store
                .competition_state_counts()
                .await
                .unwrap()
                .funding_checks_failing,
            1
        );
        database.close().await.unwrap();
    }

    #[test]
    fn funding_checks_back_off_from_idle_to_five_minutes() {
        use crate::domain::competitions::states::{funding_check_retry, MAX_FUNDING_CHECK_BACKOFF};
        let now = OffsetDateTime::now_utc();
        let idle = std::time::Duration::from_secs(15);
        assert_eq!(funding_check_retry(now, idle, 0), now + idle);
        assert_eq!(funding_check_retry(now, idle, 1), now + idle * 2);
        assert_eq!(funding_check_retry(now, idle, 3), now + idle * 8);
        assert_eq!(
            funding_check_retry(now, idle, 5),
            now + MAX_FUNDING_CHECK_BACKOFF
        );
        assert_eq!(
            funding_check_retry(now, idle, usize::MAX),
            now + MAX_FUNDING_CHECK_BACKOFF
        );
        // An idle period longer than the cap is never shortened.
        let long = std::time::Duration::from_secs(3600);
        assert_eq!(funding_check_retry(now, long, 4), now + long);
    }

    /// A pool an Arkade batch funded, that an earlier version failed and cancelled while its
    /// funding confirmed, is swept again and resumes: its pot is in the contract. One without a
    /// stored commitment stays cancelled.
    #[tokio::test]
    async fn a_cancelled_pool_whose_batch_funded_it_resumes() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let store = &coordinator.competition_store;
        let now = OffsetDateTime::now_utc();

        let stranded_pool = |id_hint: u8| {
            let mut pool = funding_unreadable();
            pool.funding_transaction = Some(Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![],
                output: vec![TxOut {
                    value: Amount::from_sat(100_000 + u64::from(id_hint)),
                    script_pubkey: ScriptBuf::new(),
                }],
            });
            pool.failed_at = Some(now - time::Duration::hours(2));
            pool.cancelled_at = Some(now - time::Duration::hours(1));
            pool
        };
        let funded = stranded_pool(1);
        let unfunded = stranded_pool(2);
        for pool in [&funded, &unfunded] {
            store
                .add_competition_with_tickets(pool.clone(), vec![])
                .await
                .unwrap();
            store.update_competitions(vec![pool.clone()]).await.unwrap();
            store.mark_ark_funded(pool.id).await.unwrap();
        }
        let commitment = funded.funding_transaction.clone().unwrap();
        store
            .store_ark_commitment(
                funded.id,
                crate::domain::ArkCommitment {
                    batch_id: "batch".into(),
                    commitment_tx: bitcoin::consensus::encode::serialize_hex(&commitment),
                    funding_vout: 0,
                },
            )
            .await
            .unwrap();

        let active = store.active_competition_ids().await.unwrap();
        assert!(
            active.contains(&funded.id),
            "the funded pool is swept again"
        );
        assert!(!active.contains(&unfunded.id));

        let step = coordinator
            .advance_competition(
                funded.id,
                &lease(&coordinator, funded.id).await,
                &Pacing::default(),
            )
            .await
            .unwrap();
        assert!(!matches!(step, Step::Finished));
        let resumed = store.get_competition(funded.id).await.unwrap();
        assert!(resumed.failed_at.is_none() && resumed.cancelled_at.is_none());
        assert!(
            resumed.funding_confirmed_at.is_some(),
            "it carries on from its funding confirmation"
        );

        let mut unfunded = store.get_competition(unfunded.id).await.unwrap();
        let mut settled = unfunded.clone();
        settled.completed_at = Some(now);
        assert!(!settled.resume_funded_kickoff());
        assert!(
            unfunded.resume_funded_kickoff(),
            "only the caller checks the batch"
        );
        database.close().await.unwrap();
    }

    /// A competition's oracle steps are tried again until a pool's setup deadline after it
    /// became ready for them, then it fails. It used to fail at the first oracle error.
    #[tokio::test]
    async fn oracle_steps_retry_until_their_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let now = OffsetDateTime::now_utc();
        let ready = |created: OffsetDateTime| {
            let mut competition = open_competition();
            competition.created_at = created;
            competition.total_entries = 3;
            competition.total_paid_entries = 3;
            competition.escrow_funds_confirmed_at = Some(created);
            competition.event_created_at = Some(created);
            competition
        };

        // No entry reaches the oracle: there is none in the database.
        let mut status = CompetitionStatus::from(ready(now - time::Duration::minutes(10)));
        assert_eq!(status.state_name(), "event_created");
        for _ in 0..(KEPT_SETTLEMENT_ERRORS + 2) {
            status = coordinator.process_status(status).await;
            assert_eq!(status.state_name(), "event_created");
        }
        let competition = status.into_competition();
        assert!(competition.failed_at.is_none());
        assert_eq!(competition.errors.len(), KEPT_SETTLEMENT_ERRORS);

        let late = coordinator
            .process_status(CompetitionStatus::from(ready(
                now - super::super::queued_kickoff::POOL_SETUP_DEADLINE
                    - time::Duration::minutes(1),
            )))
            .await;
        assert_eq!(late.state_name(), "failed");
        let reason = late.into_competition().errors.last().unwrap().to_string();
        assert!(reason.contains("No paid entries"), "{reason}");
        database.close().await.unwrap();
    }

    #[test]
    fn an_oracle_step_deadline_counts_from_when_the_competition_was_ready() {
        let now = OffsetDateTime::now_utc();
        let mut competition = open_competition();
        competition.created_at = now - time::Duration::days(3);
        assert_eq!(
            oracle_step_deadline(&competition),
            competition.created_at + super::super::queued_kickoff::POOL_SETUP_DEADLINE
        );
        competition.escrow_funds_confirmed_at = Some(now - time::Duration::minutes(5));
        assert_eq!(
            oracle_step_deadline(&competition),
            now - time::Duration::minutes(5) + super::super::queued_kickoff::POOL_SETUP_DEADLINE
        );
        competition.event_created_at = Some(now);
        assert_eq!(
            oracle_step_deadline(&competition),
            now + super::super::queued_kickoff::POOL_SETUP_DEADLINE
        );

        let status = CompetitionStatus::from(competition.clone());
        let error = CompetitionError::FailedSubmitEntries("oracle unreachable".into());
        let kept = oracle_step_failed(
            status.clone(),
            error.clone(),
            now + time::Duration::MINUTE,
            now,
        );
        assert_eq!(kept.state_name(), status.state_name());
        let failed = oracle_step_failed(status, error, now, now);
        assert_eq!(failed.state_name(), "failed");
    }

    #[tokio::test]
    async fn lease_loss_rejects_stale_fenced_update_and_preserves_state() {
        let directory = tempfile::tempdir().unwrap();
        let (coordinator, database) = test_coordinator(directory.path()).await;
        let store = &coordinator.competition_store;
        let now = OffsetDateTime::now_utc();

        // A failed competition past `FAILED_EXPIRY`: advancing it writes
        // `cancelled_at = Some(now)` via `save_leased` -> `update_competition_fenced`.
        let mut expired = open_competition();
        expired.failed_at = Some(now - FAILED_EXPIRY - time::Duration::minutes(1));
        store
            .add_competition_with_tickets(expired.clone(), vec![])
            .await
            .unwrap();
        store
            .update_competitions(vec![expired.clone()])
            .await
            .unwrap();

        let resource = Lease::competition_resource(expired.id);
        let stale_lease = store
            .acquire_lease(&resource, "holder-a", std::time::Duration::from_secs(30))
            .await
            .unwrap()
            .expect("holder-a acquires lease");
        store.release_lease(&stale_lease).await.unwrap();

        let current_lease = store
            .acquire_lease(&resource, "holder-b", std::time::Duration::from_secs(30))
            .await
            .unwrap()
            .expect("holder-b acquires lease with higher fencing token");
        assert!(current_lease.token > stale_lease.token);

        // Stale holder attempts to advance & persist: fenced update must fail with LeaseLost.
        let err = coordinator
            .advance_competition(expired.id, &stale_lease, &Pacing::default())
            .await
            .unwrap_err();
        assert!(matches!(err, StepError::LeaseLost), "{err:?}");
        let unchanged = store.get_competition(expired.id).await.unwrap();
        assert!(
            unchanged.cancelled_at.is_none(),
            "stale lease must not mutate competition state"
        );

        // Current lease holder advances and persists cleanly.
        let step = coordinator
            .advance_competition(expired.id, &current_lease, &Pacing::default())
            .await
            .unwrap();
        assert!(matches!(step, Step::Finished));
        let cancelled = store.get_competition(expired.id).await.unwrap();
        assert!(cancelled.cancelled_at.is_some());

        database.close().await.unwrap();
    }
}
