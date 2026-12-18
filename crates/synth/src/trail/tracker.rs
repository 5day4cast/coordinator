//! Following each run's money until it settles, and saving what was found as the run's trail.
//!
//! Every few seconds the tracker looks at the competition of each run whose money it still
//! follows. When the competition moved on, it looks everything up again: the competition, each
//! player's entry and payout, ark-swapd's swaps, the funding, outcome and closing transactions,
//! and the payments on the Lightning nodes synth can reach. Once the money settles, the run gets a
//! last step saying how. Money that is stuck fails the run, and is looked at every so often until
//! it moves, so its trail can say where it was held and how it left.
//!
//! Synth only reads for third parties, and authorizes fallback refund invoices only for its own
//! synthetic entries in expired competitions so synthetic pools settle instead of accumulating in
//! `owed_winners`.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use coordinator_escrow::payout_protocol::{
    InvoiceAuthorizationContext, SignedInvoiceAuthorization,
};
use log::{info, warn};
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::{
    combined_money, ended, judge, ChainTx, EntryPayment, EntryTrace, Evidence, Held, LatePayment,
    Money, PayeeCheck, PayoutSeen, PayoutState, PoolTrail, RefundSeen, RouteHop, SwapSeen, Trail,
    VtxoSeen,
};
use crate::ark_swap::{ArkSwap, Swap};
use crate::client::competitions::{CompetitionKind, CompetitionResponse, OperatorCompetition};
use crate::client::entries::InvoiceFallbackRequest;
use crate::client::CoordinatorClient;
use crate::crypto::keys::SynthUser;
use crate::db::{SynthDb, TestRun, TestStep, Verdict};
use crate::events::{Event, Events};
use crate::lnd::{Lnd, LndConfig, NodeIdentity, Tracked};
use crate::settlement::{Decided, Settlement};

/// How synth follows runs' money, and where it points people to look it up.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TrailConfig {
    /// How often the followed runs' competitions are looked at, and how often a run's trail is
    /// refreshed for the first two minutes after its competition moves.
    pub interval_secs: u64,
    /// How often a run's trail is refreshed while its competition does not move: payouts show up
    /// on the nodes and in ark-swapd without the competition's state changing.
    pub slow_interval_secs: u64,
    /// Settlement grace after the latest known event, contract, or refund milestone.
    /// Missing evidence after this interval is unverified and continues to be checked.
    pub follow_timeout_secs: u64,
    /// How long synth keeps watching stuck money for it to move, from when it found it stuck.
    pub stuck_watch_secs: u64,
    /// A mempool.space-style explorer for the chain the contracts settle on, for links and fees.
    pub explorer_url: String,
    /// The oracle's public site, for links to each competition's event.
    pub oracle_url: String,
    /// The Arkade server, whose indexer says whether an escrow output was spent or swept and
    /// when it expires. Without it the run page shows the command to look it up.
    pub arkd_url: Option<String>,
    /// The node serving the players' Lightning Address. With it, synth checks that each payout
    /// paid that node rather than just that some invoice settled.
    pub payee: Option<PayeeConfig>,
}

impl Default for TrailConfig {
    fn default() -> Self {
        Self {
            interval_secs: 20,
            slow_interval_secs: REFRESH_AT_LEAST_EVERY.as_secs(),
            follow_timeout_secs: 8 * 3600,
            stuck_watch_secs: 14 * 24 * 3600,
            explorer_url: "https://mutinynet.com".to_string(),
            oracle_url: "https://4casttruth.win".to_string(),
            arkd_url: None,
            payee: None,
        }
    }
}

/// The node the players' payouts and refunds should reach.
#[derive(Debug, Clone, Deserialize)]
pub struct PayeeConfig {
    /// Its public key. Without it, it is asked of `lnd`, which needs a macaroon that may read
    /// the node's info; an `invoices:read` macaroon may not.
    #[serde(default)]
    pub pubkey: Option<String>,
    /// The node itself, with a macaroon that may read invoices, to confirm a payout on the
    /// payee's side.
    #[serde(default)]
    pub lnd: Option<LndConfig>,
}

/// How long a run's trail may go without a full look, even if its competition seems not to move:
/// the default `slow_interval_secs`.
const REFRESH_AT_LEAST_EVERY: Duration = Duration::from_secs(5 * 60);

/// How long after a run's competition moves its trail is refreshed every `interval_secs`, to see
/// the money follow: an entry paid, the kickoff, the attestation, a payout.
const FAST_AFTER_CHANGE: Duration = Duration::from_secs(2 * 60);

/// The most outpoints asked of the Arkade indexer at once, and the page size it is asked for.
const INDEXER_PAGE: usize = 100;

/// How often stuck money is looked at, to notice it move.
const STUCK_RECHECK: Duration = Duration::from_secs(15 * 60);

/// How often ark-swapd is asked for swaps that record no escrow output.
const UNRECORDED_SWAPS_EVERY: Duration = Duration::from_secs(5 * 60);

/// How often the coordinator is asked which competitions that never ran hold escrows.
const UNREFUNDED_EVERY: Duration = Duration::from_secs(5 * 60);

/// How soon it is asked again after it did not answer, so refunds are not unseen for long.
const UNREFUNDED_RETRY: Duration = Duration::from_secs(60);

/// Minimum wait between player-authorized expiry refund attempts for the same synthetic entry.
const EXPIRY_CLAIM_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// A Lightning node synth can reach, by the name it gives itself.
struct Node {
    lnd: Lnd,
    identity: OnceCell<NodeIdentity>,
    /// Its key as configured, for a node synth may not ask: a payee's macaroon may only read
    /// invoices, and asking a node who it is takes `info:read`.
    pubkey: Option<String>,
}

impl Node {
    fn new(lnd: Lnd) -> Self {
        Self::known_as(lnd, None)
    }

    fn known_as(lnd: Lnd, pubkey: Option<String>) -> Self {
        Self {
            lnd,
            identity: OnceCell::new(),
            pubkey,
        }
    }

    async fn identity(&self) -> Option<&NodeIdentity> {
        self.identity
            .get_or_try_init(|| self.lnd.identity())
            .await
            .ok()
    }

    async fn is(&self, pubkey: &str) -> bool {
        if self.pubkey.as_deref() == Some(pubkey) {
            return true;
        }
        self.identity()
            .await
            .is_some_and(|identity| identity.pubkey == pubkey)
    }

    async fn name(&self) -> String {
        match (self.identity().await, &self.pubkey) {
            (Some(identity), _) if !identity.alias.is_empty() => identity.alias.clone(),
            (Some(identity), _) => identity.pubkey.chars().take(12).collect(),
            (None, Some(pubkey)) => pubkey.chars().take(12).collect(),
            (None, None) => "an unreachable node".to_string(),
        }
    }
}

/// The node payouts should reach: its key, and the node itself if synth may read its invoices.
pub struct Payee {
    pub pubkey: Option<String>,
    pub lnd: Option<Lnd>,
}

/// What ark-swapd last said about swaps that record no escrow output.
#[derive(Debug, Clone)]
pub struct UnrecordedSwaps {
    pub checked_at: OffsetDateTime,
    pub swaps: Vec<Swap>,
    pub error: Option<String>,
}

/// A competition that never ran whose funded escrows are not all refunded, whoever paid them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unrefunded {
    pub competition_id: Uuid,
    pub state: String,
    /// When it was cancelled or failed, or when its window opened without it filling.
    pub stopped: OffsetDateTime,
    pub escrowed: u64,
    pub unrefunded: u64,
    /// The entry fees not returned yet, if the coordinator gave the entry fee.
    pub sats: Option<u64>,
    /// When the first escrow not refunded yet can be, if the coordinator says.
    pub opens_at: Option<OffsetDateTime>,
}

/// What the coordinator last said about competitions that never ran and still hold escrows.
#[derive(Debug, Clone)]
pub struct UnrefundedCompetitions {
    /// When it was last asked.
    pub checked_at: OffsetDateTime,
    /// When it last listed them, which `competitions` holds; None until it first does. A failed
    /// ask keeps the last list, so refunds still owed stay in view while it is retried.
    pub listed_at: Option<OffsetDateTime>,
    pub competitions: Vec<Unrefunded>,
    /// Why the last ask failed, if it did.
    pub error: Option<String>,
}

/// The competitions that never ran and hold escrows not refunded yet, the oldest stop first.
pub fn unrefunded(competitions: &[OperatorCompetition], now: OffsetDateTime) -> Vec<Unrefunded> {
    let mut found: Vec<Unrefunded> = competitions
        .iter()
        .filter(|competition| competition.unrefunded() > 0)
        .filter_map(|competition| {
            let refunds = competition.refunds?;
            Some(Unrefunded {
                competition_id: competition.id,
                state: competition.state.clone(),
                stopped: competition.did_not_run(now)?,
                escrowed: refunds.escrowed,
                unrefunded: competition.unrefunded(),
                sats: competition
                    .entry_fee()
                    .map(|fee| fee * competition.unrefunded()),
                opens_at: refunds.opens_at,
            })
        })
        .collect();
    found.sort_by_key(|competition| competition.stopped);
    found
}

#[derive(Clone)]
pub struct Tracker {
    inner: Arc<Inner>,
}

struct Inner {
    client: CoordinatorClient,
    db: SynthDb,
    events: Events,
    /// The payer, first when there is one, and the other nodes synth reaches: where entries,
    /// payouts and refunds are paid from, and where ark-swapd's invoices are.
    nodes: Vec<Node>,
    has_payer: bool,
    payee_pubkey: Option<String>,
    payee_node: Option<Node>,
    ark_swap: Option<ArkSwap>,
    http: reqwest::Client,
    config: TrailConfig,
    /// Runs being refreshed now, so a page asking twice does not look everything up twice.
    busy: Mutex<HashSet<String>>,
    /// Each followed run's competition as last looked at, and when its trail was last refreshed.
    seen: Mutex<HashMap<String, Seen>>,
    unrecorded: Mutex<Option<(Instant, UnrecordedSwaps)>>,
    unrefunded: Mutex<Option<(Instant, UnrefundedCompetitions)>>,
    /// Per-entry timestamp of the last player-authorized expiry refund claim attempt.
    expiry_claim_attempts: Mutex<HashMap<Uuid, Instant>>,
    #[cfg(test)]
    lnurl_base_override: Option<String>,
}

impl Tracker {
    /// `payer` is the node the scenarios pay entries from; `others` are the other nodes synth
    /// reaches, such as the one the coordinator pays from.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: CoordinatorClient,
        db: SynthDb,
        events: Events,
        payer: Option<Lnd>,
        others: Vec<Lnd>,
        payee: Option<Payee>,
        ark_swap: Option<ArkSwap>,
        config: TrailConfig,
    ) -> Result<Self> {
        let (payee_pubkey, payee_node) = match payee {
            Some(payee) => {
                let node = payee
                    .lnd
                    .map(|lnd| Node::known_as(lnd, payee.pubkey.clone()));
                (payee.pubkey, node)
            }
            None => (None, None),
        };
        Ok(Self {
            inner: Arc::new(Inner {
                client,
                db,
                events,
                has_payer: payer.is_some(),
                nodes: payer.into_iter().chain(others).map(Node::new).collect(),
                payee_pubkey,
                payee_node,
                ark_swap,
                http: reqwest::Client::builder()
                    .user_agent(crate::client::USER_AGENT)
                    .timeout(Duration::from_secs(10))
                    .build()?,
                config,
                busy: Mutex::default(),
                seen: Mutex::default(),
                unrecorded: Mutex::default(),
                unrefunded: Mutex::default(),
                expiry_claim_attempts: Mutex::default(),
                #[cfg(test)]
                lnurl_base_override: None,
            }),
        })
    }

    pub fn config(&self) -> &TrailConfig {
        &self.inner.config
    }

    /// Where ark-swapd is, for naming lookups an operator can repeat.
    pub fn ark_swap_url(&self) -> Option<&str> {
        self.inner.ark_swap.as_ref().map(ArkSwap::url)
    }

    /// What ark-swapd last said about swaps that record no escrow output, if synth asks it.
    pub fn unrecorded_swaps(&self) -> Option<UnrecordedSwaps> {
        self.inner
            .unrecorded
            .lock()
            .expect("unrecorded swaps lock")
            .as_ref()
            .map(|(_, swaps)| swaps.clone())
    }

    /// What the coordinator last said about competitions that never ran and still hold escrows.
    pub fn unrefunded_competitions(&self) -> Option<UnrefundedCompetitions> {
        self.inner
            .unrefunded
            .lock()
            .expect("unrefunded competitions lock")
            .as_ref()
            .map(|(_, found)| found.clone())
    }

    /// Follow the runs' money for as long as synth runs.
    pub async fn run(&self) {
        info!(
            "Following each run's money every {}s for two minutes after its competition moves \
             and every {}s otherwise, with {}s of grace after lifecycle milestones",
            self.inner.config.interval_secs,
            self.inner.config.slow_interval_secs,
            self.inner.config.follow_timeout_secs
        );
        loop {
            if let Err(e) = self.tick().await {
                warn!("Cannot follow the runs' money: {e:#}");
            }
            tokio::time::sleep(Duration::from_secs(self.inner.config.interval_secs)).await;
        }
    }

    async fn tick(&self) -> Result<()> {
        let runs = self.inner.db.runs_to_follow().await?;
        self.prune_seen(&runs);
        // Every due run is looked up first, so the Arkade indexer is asked about all their escrow
        // outputs together.
        let mut due = Vec::new();
        for run in &runs {
            let Some(competition_id) = competition_of(run) else {
                continue;
            };
            match self.follow(run, competition_id).await {
                Ok(Some(gathered)) => due.push(gathered),
                Ok(None) => {}
                Err(e) => warn!("Cannot follow run {}'s money: {e:#}", run.id),
            }
        }
        let vtxos = self
            .vtxos(due.iter().flat_map(|(gathered, _)| gathered.outpoints()))
            .await;
        for (gathered, fingerprint) in due {
            let run_id = gathered.run.id.clone();
            let concluded = self.conclude(gathered, &vtxos).await;
            self.finish(&run_id);
            match concluded {
                Ok(_) => self.saw(&run_id, fingerprint, Instant::now()),
                Err(e) => warn!("Cannot follow run {run_id}'s money: {e:#}"),
            }
        }
        self.check_unrecorded_swaps().await;
        self.check_unrefunded_competitions().await;
        Ok(())
    }

    fn prune_seen(&self, runs: &[TestRun]) {
        let followed: HashSet<&str> = runs.iter().map(|run| run.id.as_str()).collect();
        self.inner
            .seen
            .lock()
            .expect("seen lock")
            .retain(|id, _| followed.contains(id.as_str()));
    }

    /// Look at a run's competition, and look the run's money up if it moved or is due, but for
    /// its escrow outputs; with the competition's fingerprint. Stuck money is only looked at
    /// every so often.
    async fn follow(
        &self,
        run: &TestRun,
        competition_id: Uuid,
    ) -> Result<Option<(Gathered, String)>> {
        let last = self
            .inner
            .seen
            .lock()
            .expect("seen lock")
            .get(&run.id)
            .cloned();
        if matches!(
            run.money.as_deref(),
            Some("stuck" | "unverified" | "timed_out")
        ) && last
            .as_ref()
            .is_some_and(|seen| seen.refreshed.elapsed() < STUCK_RECHECK)
        {
            return Ok(None);
        }
        let competition = self.inner.client.get_competition(&competition_id).await;
        let fingerprint = format!(
            "{}|{}",
            run.status,
            competition
                .as_ref()
                .map(fingerprint)
                .unwrap_or_else(|_| "unavailable".into())
        );
        let config = &self.inner.config;
        let due = is_due(
            last.as_ref(),
            &fingerprint,
            Duration::from_secs(config.interval_secs),
            Duration::from_secs(config.slow_interval_secs),
            Instant::now(),
        );
        if !due || !self.start(&run.id) {
            return Ok(None);
        }
        match self.gather(run, competition_id, competition).await {
            Ok(gathered) => Ok(Some((gathered, fingerprint))),
            Err(e) => {
                self.finish(&run.id);
                Err(e)
            }
        }
    }

    /// Note that a run's trail was refreshed at `now` with its competition as `fingerprint`.
    fn saw(&self, run_id: &str, fingerprint: String, now: Instant) {
        let mut seen = self.inner.seen.lock().expect("seen lock");
        let changed = match seen.get(run_id) {
            Some(last) if last.fingerprint == fingerprint => last.changed,
            Some(_) => Some(now),
            // A run first seen, as every run is when synth starts, starts at the slow cadence.
            None => None,
        };
        seen.insert(
            run_id.to_string(),
            Seen {
                fingerprint,
                refreshed: now,
                changed,
            },
        );
    }

    /// Refresh a run's trail in the background, unless it is being refreshed already: for a page
    /// showing a run nobody has followed yet.
    pub fn request(&self, run_id: &str) {
        if !self.start(run_id) {
            return;
        }
        let tracker = self.clone();
        let run_id = run_id.to_string();
        tokio::spawn(async move {
            if let Err(e) = tracker.refresh(&run_id).await {
                warn!("Cannot trace run {run_id}'s money: {e:#}");
            }
            tracker.finish(&run_id);
        });
    }

    /// Look everything about a run's money up now. None for a run with no competition.
    async fn refresh(&self, run_id: &str) -> Result<Option<Trail>> {
        let Some(run) = self.inner.db.get_run(run_id).await? else {
            return Ok(None);
        };
        let Some(competition_id) = competition_of(&run) else {
            return Ok(None);
        };
        let competition = self.inner.client.get_competition(&competition_id).await;
        self.refresh_run(&run, competition_id, competition)
            .await
            .map(Some)
    }

    fn start(&self, run_id: &str) -> bool {
        self.inner
            .busy
            .lock()
            .expect("busy lock")
            .insert(run_id.to_string())
    }

    fn finish(&self, run_id: &str) {
        self.inner.busy.lock().expect("busy lock").remove(run_id);
    }

    async fn refresh_run(
        &self,
        run: &TestRun,
        competition_id: Uuid,
        competition: Result<CompetitionResponse>,
    ) -> Result<Trail> {
        let gathered = self.gather(run, competition_id, competition).await?;
        let vtxos = self.vtxos(gathered.outpoints()).await;
        self.conclude(gathered, &vtxos).await
    }

    /// Look everything about a run's money up but its escrow outputs, which the Arkade indexer
    /// is asked about for every run due at once.
    async fn gather(
        &self,
        run: &TestRun,
        competition_id: Uuid,
        competition: Result<CompetitionResponse>,
    ) -> Result<Gathered> {
        let steps = self.inner.db.get_steps(&run.id).await?;
        let entries = entries_of(&steps);
        let previous = self.inner.db.get_trail(&run.id).await?;
        let queue = competition
            .as_ref()
            .ok()
            .or_else(|| previous.as_ref()?.competition.as_ref());
        if !queue.is_some_and(|queue| queue.kind == CompetitionKind::Queued) {
            return self
                .gather_scope(run, competition_id, competition, entries, previous, &steps)
                .await;
        }
        // Retain previously declared pools through partial coordinator responses.
        let mut pool_ids: Vec<Uuid> = queue
            .into_iter()
            .flat_map(|queue| &queue.pools)
            .map(|pool| pool.competition_id)
            .chain(
                previous
                    .iter()
                    .flat_map(|trail| &trail.pools)
                    .map(|pool| pool.trail.competition_id),
            )
            .collect();
        pool_ids.sort();
        pool_ids.dedup();
        let invalid_pools = pool_ids.contains(&competition_id) || pool_ids.len() > 128;
        pool_ids.retain(|id| *id != competition_id);
        pool_ids.truncate(128);
        let mut placement = self
            .place_entries(competition_id, &pool_ids, entries, previous.as_ref())
            .await;
        if invalid_pools {
            placement.uncertain += 1;
            placement
                .gaps
                .push("the queue declared an invalid or oversized child-pool set".into());
        }
        let mut children = Vec::new();
        for pool_id in pool_ids {
            let response = self
                .inner
                .client
                .get_competition(&pool_id)
                .await
                .and_then(|pool| {
                    anyhow::ensure!(
                        pool.id == pool_id
                            && pool.kind == CompetitionKind::Pool
                            && pool.parent_id == Some(competition_id),
                        "pool {pool_id} does not belong to queue {competition_id}"
                    );
                    Ok(pool)
                });
            let prior = previous
                .as_ref()
                .and_then(|trail| {
                    trail
                        .pools
                        .iter()
                        .find(|pool| pool.trail.competition_id == pool_id)
                })
                .map(|pool| pool.trail.clone());
            let entries = placement.pools.remove(&pool_id).unwrap_or_default();
            children.push(
                self.gather_scope(run, pool_id, response, entries, prior, &[])
                    .await?,
            );
        }
        let mut root = self
            .gather_scope(
                run,
                competition_id,
                competition,
                placement.root,
                previous,
                &steps,
            )
            .await?;
        root.unverified_entries += placement.uncertain;
        root.trail.gaps.extend(placement.gaps);
        root.trail.follow_until = root
            .trail
            .follow_until
            .into_iter()
            .chain(children.iter().filter_map(|pool| pool.trail.follow_until))
            .max();
        root.pools = children;
        Ok(root)
    }

    /// Resolve each submitted ticket using the player's authenticated entry list.
    /// Persisted assignments survive outages; conflicting evidence remains unknown.
    async fn place_entries(
        &self,
        root_id: Uuid,
        pool_ids: &[Uuid],
        entries: Vec<EntryTrace>,
        previous: Option<&Trail>,
    ) -> Placement {
        let players = self.players(&entries).await;
        let mut listed = HashMap::new();
        let competitions: Vec<_> = std::iter::once(root_id)
            .chain(pool_ids.iter().copied())
            .collect();
        for (user, player) in &players {
            listed.insert(
                user.clone(),
                self.inner
                    .client
                    .list_entries_in(&player.nostr_keys, &competitions)
                    .await,
            );
        }
        let mut placement = Placement::default();
        for mut entry in entries {
            let prior_pool = previous.and_then(|trail| {
                trail.pools.iter().find(|pool| {
                    entry
                        .ticket_id
                        .is_some_and(|ticket| pool.ticket_ids.contains(&ticket))
                })
            });
            if let Some(id) = prior_pool.and_then(|pool| {
                entry
                    .ticket_id
                    .and_then(|ticket| pool.entry_ids.get(&ticket))
            }) {
                entry.entry_id = Some(*id);
            }
            let prior = prior_pool.map(|pool| pool.trail.competition_id);
            let mut owner = prior.unwrap_or(root_id);
            if entry.entry_submitted || entry.submission_attempts > 0 {
                match (listed.get(&entry.user), players.get(&entry.user)) {
                    (Some(Ok(rows)), Some(player)) => {
                        let matches: Vec<_> = rows
                            .iter()
                            .filter(|row| entry.ticket_id == Some(row.ticket_id))
                            .collect();
                        match matches.as_slice() {
                            [row]
                                if row.pubkey == player.nostr_keys.public_key().to_hex()
                                    && (row.event_id == root_id
                                        || pool_ids.contains(&row.event_id))
                                    && prior.is_none_or(|prior| prior == row.event_id) =>
                            {
                                owner = row.event_id;
                                entry.entry_id = Some(row.id);
                            }
                            [] if prior.is_none() => {}
                            _ => {
                                placement.uncertain += 1;
                                placement.gaps.push(format!("{}'s ticket placement is missing, conflicting, or outside the queue", entry.user));
                            }
                        }
                    }
                    _ if prior.is_some() => {
                        placement.gaps.push(format!(
                            "{}'s entry list is unavailable; retained its recorded pool",
                            entry.user
                        ));
                    }
                    _ => {
                        placement.uncertain += 1;
                        placement.gaps.push(format!(
                            "{}'s ticket placement could not be verified",
                            entry.user
                        ));
                    }
                }
            }
            if owner == root_id {
                placement.root.push(entry);
            } else {
                placement.pools.entry(owner).or_default().push(entry);
            }
        }
        placement
    }

    async fn gather_scope(
        &self,
        run: &TestRun,
        competition_id: Uuid,
        competition: Result<CompetitionResponse>,
        entries: Vec<EntryTrace>,
        previous_trail: Option<Trail>,
        steps: &[TestStep],
    ) -> Result<Gathered> {
        let now = OffsetDateTime::now_utc();
        let previous = previous_trail.as_ref();
        let mut gaps = Vec::new();

        let competition = match competition {
            Ok(competition) => Some(competition),
            Err(e) => {
                gaps.push(format!(
                    "the coordinator did not answer for the competition: {e:#}"
                ));
                None
            }
        };
        let settlement = competition
            .as_ref()
            .and_then(Settlement::of)
            .or_else(|| previous?.settlement.clone());
        let is_ended = competition.as_ref().is_some_and(refunds_due)
            || previous
                .and_then(|previous| previous.competition.as_ref())
                .is_some_and(refunds_due);
        // Held money is looked at closely: the invoice's state, and the escrow output's.
        let inspect = is_ended || previous.is_some_and(|p| matches!(p.money, Money::Stuck { .. }));
        let players = self.players(&entries).await;

        let late_payments = self.late_payments(&entries, previous, &mut gaps).await;
        let unverified_entries = unverified_entries(steps, &entries, &late_payments);
        if unverified_entries > 0 {
            gaps.push(format!(
                "{unverified_entries} entry payment(s) could not be verified either way"
            ));
        }
        let swaps = self.swaps(&entries, previous, inspect, &mut gaps).await;
        let funding_tx = match competition.as_ref().and_then(CompetitionResponse::funding) {
            Some((txid, vout)) => Some(
                self.chain_tx(
                    txid,
                    vout,
                    previous.and_then(|p| p.funding_tx.as_ref()),
                    &mut gaps,
                )
                .await,
            ),
            None => previous.and_then(|p| p.funding_tx.clone()),
        };
        let outcome_tx = match competition
            .as_ref()
            .and_then(CompetitionResponse::outcome_txid)
        {
            Some(txid) => Some(
                self.chain_tx(
                    txid,
                    None,
                    previous.and_then(|p| p.outcome_tx.as_ref()),
                    &mut gaps,
                )
                .await,
            ),
            None => previous.and_then(|p| p.outcome_tx.clone()),
        };
        let closing_txs = match &competition {
            Some(competition)
                if competition.delta_broadcasted_at.is_some()
                    || competition.expiry_broadcasted_at.is_some() =>
            {
                self.closing_txs(
                    funding_tx.as_ref(),
                    outcome_tx.as_ref(),
                    previous,
                    &mut gaps,
                )
                .await
            }
            _ => previous.map(|p| p.closing_txs.clone()).unwrap_or_default(),
        };
        let payouts = self
            .payouts(
                competition_id,
                &entries,
                &players,
                settlement.as_ref(),
                previous,
                &mut gaps,
            )
            .await;
        let refunds = if is_ended {
            self.refunds(competition_id, &entries, &players, previous, &mut gaps)
                .await
        } else {
            Vec::new()
        };

        let follow_until = settlement_deadline(
            run,
            competition.as_ref(),
            &entries,
            previous,
            &self.inner.config,
        );
        let trail = Trail {
            pools: Vec::new(),
            follow_until,
            refreshed_at: now,
            competition_id,
            competition: competition
                .clone()
                .map(CompetitionResponse::slim)
                .or_else(|| previous?.competition.clone()),
            settlement,
            swaps,
            late_payments,
            payouts,
            refunds,
            funding_tx,
            outcome_tx,
            closing_txs,
            money: Money::Following,
            held: None,
            gaps,
        };
        Ok(Gathered {
            pools: Vec::new(),
            run: run.clone(),
            entries,
            previous: previous_trail,
            trail,
            unverified_entries,
            inspect_vtxos: inspect && self.inner.config.arkd_url.is_some(),
            now,
        })
    }

    /// Fill in a run's escrow outputs from what the Arkade indexer said of them, judge where its
    /// money stands, and save the trail.
    async fn conclude(&self, mut gathered: Gathered, vtxos: &Vtxos) -> Result<Trail> {
        let reused_hashes = reused_payout_hashes(&gathered);
        for pool in &mut gathered.pools {
            conclude_scope(pool, vtxos, &reused_hashes);
        }
        conclude_scope(&mut gathered, vtxos, &reused_hashes);
        gathered.trail.pools = gathered
            .pools
            .into_iter()
            .map(|pool| PoolTrail {
                ticket_ids: pool
                    .entries
                    .iter()
                    .filter_map(|entry| entry.ticket_id)
                    .collect(),
                entry_ids: pool
                    .entries
                    .iter()
                    .filter_map(|entry| Some((entry.ticket_id?, entry.entry_id?)))
                    .collect(),
                trail: pool.trail,
            })
            .collect();
        gathered.trail.money = combined_money(&gathered.trail.money, &gathered.trail.pools);
        gathered.trail.held = include_pool_holdings(
            held(
                &gathered.trail,
                &gathered.entries,
                gathered
                    .previous
                    .as_ref()
                    .and_then(|trail| trail.held.clone()),
                gathered.now,
            ),
            &gathered.trail.pools,
            &gathered.trail.money,
        );
        self.record(&gathered.run, &gathered.trail, gathered.previous.as_ref())
            .await?;
        Ok(gathered.trail)
    }

    /// Save the trail, with the step its verdict adds and the run it fails, together.
    async fn record(&self, run: &TestRun, trail: &Trail, previous: Option<&Trail>) -> Result<()> {
        let was = previous.map(|p| p.money.label());
        let changed = was != Some(trail.money.label());
        // A run followed only after it finished, as when this version first starts, keeps the
        // status it finished with: its verdict is recorded, but history is not rewritten.
        let backfill = previous.is_none() && run.status != "running";
        let details = serde_json::to_string(&trail.money)?;
        let error = trail.money.reason().filter(|_| !trail.money.is_good());
        let step = match &trail.money {
            Money::Following => None,
            Money::Stuck { .. } if changed => Some("money_stuck"),
            Money::Unverified { .. } if changed => Some("money_unverified"),
            _ if changed && trail.money.is_final() => Some("money_settled"),
            _ => None,
        };
        let fail = match (&trail.money, error) {
            (Money::Stuck { .. }, Some(reason)) if changed && !backfill => {
                info!("Run {}'s money is stuck: {reason}", run.id);
                Some(format!("Its steps passed, but {reason}"))
            }
            _ => None,
        };
        let since = run
            .completed_at
            .as_deref()
            .and_then(parse_time)
            .map(|at| (OffsetDateTime::now_utc() - at).whole_milliseconds().max(0) as i64)
            .unwrap_or(0);
        let follow = keep_following(
            trail,
            OffsetDateTime::now_utc(),
            self.inner.config.stuck_watch_secs,
        );
        self.inner
            .db
            .record_money(
                &run.id,
                &Verdict {
                    trail,
                    follow,
                    step: step.map(|name| (name, since, error, details.as_str())),
                    fail_passed_run: fail.as_deref(),
                },
            )
            .await?;
        if let Some(step) = step {
            self.inner.events.send(Event::StepFinished {
                run_id: run.id.clone(),
                step: step.to_string(),
                passed: error.is_none(),
            });
        }
        self.inner.events.send(Event::TrailUpdated {
            run_id: run.id.clone(),
        });
        Ok(())
    }

    /// The scenario's players, by name, with the keys their requests are signed with.
    async fn players(&self, entries: &[EntryTrace]) -> HashMap<String, SynthUser> {
        let names: HashSet<&str> = entries.iter().map(|entry| entry.user.as_str()).collect();
        self.inner
            .db
            .list_users()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|user| names.contains(user.name.as_str()))
            .filter_map(|user| {
                let player = SynthUser::from_secret_key(&user.name, &user.nostr_secret_key).ok()?;
                Some((user.name, player))
            })
            .collect()
    }

    /// What the payer says of each entry payment its step did not see finish. A definite answer
    /// (paid, failed, or never made) is kept and not asked again; a payment in flight is asked
    /// about again next time.
    async fn late_payments(
        &self,
        entries: &[EntryTrace],
        previous: Option<&Trail>,
        gaps: &mut Vec<String>,
    ) -> Vec<LatePayment> {
        let mut found = Vec::new();
        for entry in entries.iter().filter(|entry| entry.may_have_paid()) {
            let Some(hash) = entry.payment_hash.clone() else {
                continue;
            };
            if let Some(known) = previous.and_then(|p| {
                p.late_payments
                    .iter()
                    .find(|late| late.payment_hash == hash)
            }) {
                found.push(known.clone());
                continue;
            }
            let Some(payer) = self.inner.nodes.first().filter(|_| self.inner.has_payer) else {
                gaps.push(format!(
                    "no payer node is configured to say whether {}'s entry was paid",
                    entry.user
                ));
                continue;
            };
            let payment = match payer.lnd.track(&hash).await {
                Ok(Tracked::Succeeded(paid)) => {
                    let identity = payer.identity().await.cloned().unwrap_or_default();
                    Some(EntryPayment {
                        payer_alias: identity.alias,
                        payer_pubkey: identity.pubkey,
                        preimage: paid.preimage,
                        fee_msat: paid.fee_msat,
                        route: paid
                            .route
                            .into_iter()
                            .map(|hop| RouteHop {
                                chan_id: hop.chan_id,
                                pubkey: hop.pub_key,
                                alias: None,
                            })
                            .collect(),
                    })
                }
                Ok(Tracked::Failed | Tracked::NeverMade) => None,
                Ok(Tracked::InFlight) => {
                    gaps.push(format!("{}'s entry payment is still in flight", entry.user));
                    continue;
                }
                Err(e) => {
                    gaps.push(format!(
                        "{}'s entry payment on {}: {e:#}",
                        entry.user,
                        payer.name().await
                    ));
                    continue;
                }
            };
            found.push(LatePayment {
                user: entry.user.clone(),
                payment_hash: hash,
                payment,
            });
        }
        found
    }

    /// Each entry's swap into its escrow, from ark-swapd. A swap ark-swapd is done with is not
    /// looked up again. With `inspect`, the entry invoice's state and the escrow output are looked
    /// up too.
    async fn swaps(
        &self,
        entries: &[EntryTrace],
        previous: Option<&Trail>,
        inspect: bool,
        gaps: &mut Vec<String>,
    ) -> Vec<SwapSeen> {
        let earlier = |hash: &str| {
            previous?
                .swaps
                .iter()
                .find(|swap| swap.payment_hash == hash)
                .cloned()
        };
        let traced: Vec<&EntryTrace> = entries
            .iter()
            .filter(|entry| entry.payment_hash.is_some() && !entry.settled_by_test_endpoint)
            .filter(|entry| entry.paid || entry.may_have_paid())
            .collect();
        let Some(ark_swap) = &self.inner.ark_swap else {
            if !traced.is_empty() {
                gaps.push(
                    "ark-swapd is not configured, so the escrow swaps are not looked up".into(),
                );
            }
            return previous.map(|p| p.swaps.clone()).unwrap_or_default();
        };
        let mut swaps = Vec::new();
        for entry in traced {
            let hash = entry.payment_hash.as_deref().unwrap_or_default();
            let mut swap = match earlier(hash) {
                Some(swap) if swap.is_final() => swap,
                earlier => match ark_swap.swap_for(hash).await {
                    Ok(Some(found)) => SwapSeen {
                        user: entry.user.clone(),
                        payment_hash: found.payment_hash,
                        id: found.id,
                        state: found.state,
                        amount_sat: found.amount_sat,
                        escrow_address: found.escrow_address,
                        escrow_vtxo: found.escrow_vtxo,
                        ark_txid: found.ark_txid,
                        error: found.error,
                        invoice_state: earlier.as_ref().and_then(|e| e.invoice_state.clone()),
                        vtxo: earlier.and_then(|e| e.vtxo),
                    },
                    Ok(None) => {
                        gaps.push(format!(
                            "ark-swapd has no swap for {}'s payment",
                            entry.user
                        ));
                        continue;
                    }
                    Err(e) => {
                        // Keep what was known, and go on to the other entries' swaps.
                        gaps.push(format!("ark-swapd's swap for {}: {e:#}", entry.user));
                        match earlier {
                            Some(earlier) => earlier,
                            None => continue,
                        }
                    }
                },
            };
            if inspect {
                self.inspect_swap(entry, &mut swap, gaps).await;
            }
            swaps.push(swap);
        }
        swaps
    }

    /// Look up what holds an entry's money: its invoice on the node that issued it. Its escrow
    /// output is asked of the Arkade server's indexer with every other due run's; see `vtxos`.
    async fn inspect_swap(&self, entry: &EntryTrace, swap: &mut SwapSeen, gaps: &mut Vec<String>) {
        let issuer = entry
            .invoice
            .as_deref()
            .and_then(|invoice| {
                invoice
                    .trim()
                    .parse::<lightning_invoice::Bolt11Invoice>()
                    .ok()
            })
            .map(|invoice| payee_of(&invoice));
        if swap.invoice_state.as_deref() != Some("SETTLED") {
            if let Some(node) = self.node_with(issuer.as_deref()).await {
                match node.lnd.lookup_invoice(&swap.payment_hash).await {
                    Ok(Some(invoice)) => swap.invoice_state = Some(invoice.state),
                    Ok(None) => swap.invoice_state = Some("not found".into()),
                    Err(e) => gaps.push(format!("{}'s entry invoice: {e:#}", entry.user)),
                }
            }
        }
    }

    /// Ask the Arkade indexer about `outpoints`, at most `INDEXER_PAGE` in each request, and
    /// never one request per outpoint. An outpoint missing from the answer is one the indexer
    /// does not know.
    async fn vtxos(&self, outpoints: impl IntoIterator<Item = String>) -> Vtxos {
        let Some(arkd) = &self.inner.config.arkd_url else {
            return Vtxos::new();
        };
        let mut outpoints: Vec<String> = outpoints.into_iter().collect();
        outpoints.sort();
        outpoints.dedup();
        let mut answers = Vtxos::new();
        for asked in outpoints.chunks(INDEXER_PAGE) {
            match indexed_vtxos(&self.inner.http, arkd, asked).await {
                Ok(found) => answers.extend(found.into_iter().map(|(at, vtxo)| (at, Ok(vtxo)))),
                Err(e) => {
                    let e = format!("{e:#}");
                    answers.extend(asked.iter().map(|at| (at.clone(), Err(e.clone()))));
                }
            }
        }
        answers
    }

    /// The reachable node with this public key.
    async fn node_with(&self, pubkey: Option<&str>) -> Option<&Node> {
        let pubkey = pubkey?;
        for node in self.inner.nodes.iter().chain(&self.inner.payee_node) {
            if node.is(pubkey).await {
                return Some(node);
            }
        }
        None
    }

    /// A transaction as the explorer sees it. One already confirmed with its fee known is not
    /// looked up again, and one the explorer cannot find now keeps what was known of it.
    async fn chain_tx(
        &self,
        txid: String,
        vout: Option<u32>,
        previous: Option<&ChainTx>,
        gaps: &mut Vec<String>,
    ) -> ChainTx {
        let previous = previous.filter(|p| p.txid == txid);
        if let Some(known) = previous.filter(|p| p.confirmed && p.fee_sat.is_some()) {
            return known.clone();
        }
        #[derive(Deserialize)]
        struct Found {
            fee: Option<u64>,
            status: Status,
            #[serde(default)]
            vout: Vec<Output>,
        }
        #[derive(Deserialize)]
        struct Status {
            confirmed: bool,
        }
        #[derive(Deserialize)]
        struct Output {
            value: u64,
        }
        match self.explorer::<Found>(&format!("tx/{txid}")).await {
            Ok(found) => ChainTx {
                txid,
                vout,
                fee_sat: found.fee,
                value_sat: Some(found.vout.iter().map(|output| output.value).sum()),
                confirmed: found.status.confirmed,
            },
            Err(e) => {
                gaps.push(format!("the explorer did not find {txid}: {e:#}"));
                previous.cloned().unwrap_or(ChainTx {
                    txid,
                    vout,
                    fee_sat: None,
                    value_sat: None,
                    confirmed: false,
                })
            }
        }
    }

    /// What spent the outcome's outputs, or the funding output other than the outcome: the delta
    /// or expiry transactions, where a pot that was not paid out went.
    async fn closing_txs(
        &self,
        funding: Option<&ChainTx>,
        outcome: Option<&ChainTx>,
        previous: Option<&Trail>,
        gaps: &mut Vec<String>,
    ) -> Vec<ChainTx> {
        #[derive(Deserialize)]
        struct Outspend {
            spent: bool,
            #[serde(default)]
            txid: Option<String>,
        }
        let mut spenders = Vec::new();
        if let Some(outcome) = outcome {
            match self
                .explorer::<Vec<Outspend>>(&format!("tx/{}/outspends", outcome.txid))
                .await
            {
                Ok(outspends) => spenders.extend(
                    outspends
                        .into_iter()
                        .filter(|outspend| outspend.spent)
                        .filter_map(|outspend| outspend.txid),
                ),
                Err(e) => gaps.push(format!("what spent the outcome's outputs: {e:#}")),
            }
        }
        if let Some((funding, vout)) = funding.and_then(|f| Some((f, f.vout?))) {
            match self
                .explorer::<Outspend>(&format!("tx/{}/outspend/{vout}", funding.txid))
                .await
            {
                Ok(outspend) => spenders.extend(
                    outspend
                        .txid
                        .filter(|txid| outcome.is_none_or(|outcome| &outcome.txid != txid)),
                ),
                Err(e) => gaps.push(format!("what spent the contract's funding: {e:#}")),
            }
        }
        spenders.sort();
        spenders.dedup();
        if spenders.is_empty() {
            return previous.map(|p| p.closing_txs.clone()).unwrap_or_default();
        }
        let mut closing = Vec::new();
        for txid in spenders {
            let known = previous.and_then(|p| p.closing_txs.iter().find(|tx| tx.txid == txid));
            closing.push(self.chain_tx(txid, None, known, gaps).await);
        }
        closing
    }

    async fn explorer<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!(
            "{}/api/{path}",
            self.inner.config.explorer_url.trim_end_matches('/')
        );
        let response = self.inner.http.get(&url).send().await?;
        anyhow::ensure!(response.status().is_success(), "{}", response.status());
        Ok(response.json().await?)
    }

    /// Each entered player's payout: their share, and what the coordinator and the reachable
    /// nodes say about paying it.
    async fn payouts(
        &self,
        competition_id: Uuid,
        entries: &[EntryTrace],
        players: &HashMap<String, SynthUser>,
        settlement: Option<&Settlement>,
        previous: Option<&Trail>,
        gaps: &mut Vec<String>,
    ) -> Vec<PayoutSeen> {
        let mut payouts = Vec::new();
        // An interrupted HTTP request can have reached the coordinator before synth saved
        // its response. Check durable submission intent without claiming it was accepted.
        for entry in entries
            .iter()
            .filter(|entry| entry.entry_submitted || entry.submission_attempts > 0)
        {
            let (Some(entry_id), Some(player)) = (entry.entry_id, players.get(&entry.user)) else {
                continue;
            };
            let listed = match self
                .inner
                .client
                .list_entries(&player.nostr_keys, Some(&competition_id))
                .await
            {
                Ok(listed) => listed,
                Err(e) => {
                    gaps.push(format!("{}'s entries: {e:#}", entry.user));
                    payouts.extend(
                        previous
                            .and_then(|p| p.payouts.iter().find(|p| p.entry_id == entry_id))
                            .cloned(),
                    );
                    continue;
                }
            };
            let Some(listed) = listed.into_iter().find(|listed| {
                listed.event_id == competition_id
                    && (listed.id == entry_id || Some(listed.ticket_id) == entry.ticket_id)
            }) else {
                continue;
            };
            let entry_id = listed.id;
            let share = settlement.and_then(|settlement| {
                settlement
                    .shares
                    .iter()
                    .find(|share| share.pubkey == listed.ephemeral_pubkey)
            });
            let invoice = listed.payout_ln_invoice.as_deref().and_then(|invoice| {
                invoice
                    .trim()
                    .parse::<lightning_invoice::Bolt11Invoice>()
                    .ok()
            });
            let mut payout = PayoutSeen {
                user: entry.user.clone(),
                entry_id,
                pubkey: listed.ephemeral_pubkey.clone(),
                weight: share.map_or(0, |share| share.weight),
                owed_sats: share.map_or(0, |share| share.owed_sats),
                sent_at: listed.paid_out_at,
                invoice: listed.payout_ln_invoice.clone(),
                amount_sats: invoice
                    .as_ref()
                    .and_then(|i| i.amount_milli_satoshis())
                    .map(|msat| msat / 1000),
                payment_hash: invoice.as_ref().map(|i| i.payment_hash().to_string()),
                payee_pubkey: invoice.as_ref().map(payee_of),
                lightning_address: entry.lightning_address.clone(),
                ..PayoutSeen::default()
            };
            let earlier = previous.and_then(|p| {
                p.payouts
                    .iter()
                    .find(|p| p.payment_hash.is_some() && p.payment_hash == payout.payment_hash)
            });
            payout.payee = self.payee_check_of(&payout).await;
            // A confirmed payout is not looked up again, unless the payee's node could now
            // confirm it on its side.
            let settled = earlier.filter(|earlier| {
                earlier.is_confirmed()
                    && payout.payee != PayeeCheck::OtherNode
                    && (earlier.payee == PayeeCheck::SettledOnPayee
                        || self.inner.payee_node.is_none())
            });
            match settled {
                Some(earlier) => {
                    payout.amount_sats = earlier.amount_sats;
                    payout.preimage = earlier.preimage.clone();
                    payout.fee_msat = earlier.fee_msat;
                    payout.paid_by = earlier.paid_by.clone();
                    payout.payee_alias = earlier.payee_alias.clone();
                    if earlier.payee == PayeeCheck::SettledOnPayee {
                        payout.payee = PayeeCheck::SettledOnPayee;
                    }
                }
                None => {
                    if payout.sent_at.is_some() {
                        self.look_up_payout(&mut payout).await;
                    }
                    if payout.payee_alias.is_none() {
                        payout.payee_alias = match earlier {
                            Some(earlier) => earlier.payee_alias.clone(),
                            None => self.alias_of(payout.payee_pubkey.as_deref()).await,
                        };
                    }
                }
            }
            if settlement.is_some_and(|s| s.decided == Some(Decided::Expired))
                && payout.owed_sats > 0
                && payout.sent_at.is_none()
                && payout.invoice.is_none()
            {
                self.maybe_claim_expired_refund(
                    competition_id,
                    entry_id,
                    player,
                    &listed.ephemeral_pubkey,
                    entry.lightning_address.as_deref(),
                )
                .await;
            }
            payouts.push(payout);
        }
        payouts
    }

    /// Expected payee Lightning node public key, when configured or readable from `payee_node`.
    async fn expected_payee_pubkey(&self) -> Option<String> {
        match (&self.inner.payee_pubkey, &self.inner.payee_node) {
            (Some(pubkey), _) => Some(pubkey.clone()),
            (None, Some(node)) => node
                .identity()
                .await
                .map(|identity| identity.pubkey.clone()),
            (None, None) => None,
        }
    }

    /// Submit a player-authorized fallback invoice for one of synth's own entries in an expired
    /// competition so the coordinator can pay the refund instead of letting it time out into
    /// `owed_winners`.
    async fn maybe_claim_expired_refund(
        &self,
        competition_id: Uuid,
        entry_id: Uuid,
        player: &SynthUser,
        listed_ephemeral_pubkey: &str,
        entry_lightning_address: Option<&str>,
    ) {
        {
            let now = Instant::now();
            let mut attempts = self
                .inner
                .expiry_claim_attempts
                .lock()
                .expect("expiry claim attempts lock");
            attempts.retain(|_, attempted_at| {
                now.duration_since(*attempted_at) < EXPIRY_CLAIM_COOLDOWN
            });
            if attempts.contains_key(&entry_id) {
                return;
            }
            attempts.insert(entry_id, now);
        }

        let info = match self
            .inner
            .client
            .get_payout_authorization(&player.nostr_keys, competition_id, entry_id)
            .await
        {
            Ok(info) => info,
            Err(error) => {
                warn!(
                    "Competition {competition_id} entry {entry_id} ({}): cannot read expiry payout authorization: {error:#}",
                    player.name
                );
                return;
            }
        };
        if !info.allow_invoice_fallback || info.status != "Awaiting payout" {
            return;
        }
        if info.competition_id != competition_id
            || info.entry_id != entry_id
            || info.amount_msat == 0
        {
            warn!(
                "Competition {competition_id} entry {entry_id} ({}): ignoring mismatched payout authorization metadata",
                player.name
            );
            return;
        }
        let Some(lightning_address) = info
            .automatic_lightning_address
            .as_deref()
            .or(entry_lightning_address)
        else {
            warn!(
                "Competition {competition_id} entry {entry_id} ({}): no Lightning Address configured for expiry refund claim",
                player.name
            );
            return;
        };
        let ephemeral = match player.derive_ephemeral_key(&entry_id) {
            Ok(key) => key,
            Err(error) => {
                warn!(
                    "Competition {competition_id} entry {entry_id} ({}): cannot derive entry key for expiry refund: {error:#}",
                    player.name
                );
                return;
            }
        };
        if ephemeral.public_key != listed_ephemeral_pubkey {
            warn!(
                "Competition {competition_id} entry {entry_id} ({}): derived ephemeral key {} differs from listed {}; refusing to sign expiry refund",
                player.name, ephemeral.public_key, listed_ephemeral_pubkey
            );
            return;
        }

        let invoice = match self
            .fetch_expiry_invoice(lightning_address, info.amount_msat)
            .await
        {
            Ok(invoice) => invoice,
            Err(error) => {
                warn!(
                    "Competition {competition_id} entry {entry_id} ({}): cannot fetch LNURL invoice from {lightning_address}: {error:#}",
                    player.name
                );
                return;
            }
        };
        let parsed = match lightning_invoice::Bolt11Invoice::from_str(&invoice) {
            Ok(parsed) => parsed,
            Err(error) => {
                warn!(
                    "Competition {competition_id} entry {entry_id} ({}): invalid BOLT11 invoice from {lightning_address}: {error}",
                    player.name
                );
                return;
            }
        };
        if parsed.amount_milli_satoshis() != Some(info.amount_msat) || parsed.is_expired() {
            warn!(
                "Competition {competition_id} entry {entry_id} ({}): refusing invoice with mismatched amount or expired timestamp",
                player.name
            );
            return;
        }
        if let Some(expected_payee) = self.expected_payee_pubkey().await {
            let actual_payee = payee_of(&parsed);
            if actual_payee != expected_payee {
                warn!(
                    "Competition {competition_id} entry {entry_id} ({}): refusing expiry refund invoice targeting unexpected payee {actual_payee} (expected {expected_payee})",
                    player.name
                );
                return;
            }
        }

        let keygen_session_id = match coordinator_escrow::SessionId::parse(&info.keygen_session_id)
        {
            Ok(id) => id,
            Err(error) => {
                warn!(
                    "Competition {competition_id} entry {entry_id} ({}): invalid keygen_session_id {:?}: {error}",
                    player.name, info.keygen_session_id
                );
                return;
            }
        };
        let now = OffsetDateTime::now_utc().unix_timestamp() as u64;
        let context = InvoiceAuthorizationContext {
            keygen_session_id,
            user_id: coordinator_escrow::UserId::from(info.user_id),
            claim_id: Uuid::now_v7(),
            competition_id,
            entry_id,
            contract_digest: info.contract_digest,
            invoice_digest: coordinator_escrow::payout::invoice_digest(&invoice),
            amount_msat: info.amount_msat,
            expires_at: now.saturating_add(300),
        };
        let authorization = match SignedInvoiceAuthorization::sign(&ephemeral.secret_bytes, context)
        {
            Ok(authorization) => authorization,
            Err(error) => {
                warn!(
                    "Competition {competition_id} entry {entry_id} ({}): failed to sign expiry refund authorization: {error}",
                    player.name
                );
                return;
            }
        };
        let request = InvoiceFallbackRequest {
            invoice,
            authorization,
        };
        match self
            .inner
            .client
            .submit_invoice_fallback(&player.nostr_keys, competition_id, entry_id, &request)
            .await
        {
            Ok(claim_id) => {
                info!(
                    "Competition {competition_id} entry {entry_id} ({}): submitted player-authorized expiry refund claim {claim_id} ({} sats)",
                    player.name,
                    info.amount_msat / 1000
                );
            }
            Err(error) => {
                warn!(
                    "Competition {competition_id} entry {entry_id} ({}): expiry refund claim rejected: {error:#}",
                    player.name
                );
            }
        }
    }

    async fn fetch_expiry_invoice(
        &self,
        lightning_address: &str,
        amount_msat: u64,
    ) -> Result<String> {
        #[cfg(test)]
        if let Some(base) = &self.inner.lnurl_base_override {
            let (user, _) = crate::lnurl::parse_lightning_address(lightning_address)?;
            let url = format!("{base}/.well-known/lnurlp/{user}");
            return crate::lnurl::fetch_invoice_from_url(&self.inner.http, &url, amount_msat).await;
        }
        crate::lnurl::fetch_invoice(&self.inner.http, lightning_address, amount_msat).await
    }

    /// Whether the payout's invoice pays the configured payee, as far as its key tells.
    async fn payee_check_of(&self, payout: &PayoutSeen) -> PayeeCheck {
        let expected = self.expected_payee_pubkey().await;
        match (expected, &payout.payee_pubkey) {
            (Some(expected), Some(payee)) if &expected == payee => PayeeCheck::Matches,
            (Some(_), Some(_)) => PayeeCheck::OtherNode,
            _ => PayeeCheck::Unchecked,
        }
    }

    /// Find a payout on the nodes synth can reach: the preimage and fee from the node that paid
    /// it, and, when synth reaches the payee's node, whether that node was paid.
    async fn look_up_payout(&self, payout: &mut PayoutSeen) {
        let Some(hash) = payout.payment_hash.clone() else {
            return;
        };
        for node in &self.inner.nodes {
            if let Ok(Some(paid)) = node.lnd.payment(&hash).await {
                payout.amount_sats = Some(paid.value_sat);
                payout.preimage = Some(paid.preimage);
                payout.fee_msat = Some(paid.fee_msat);
                payout.paid_by = Some(node.name().await);
                break;
            }
        }
        if payout.payee == PayeeCheck::OtherNode {
            return;
        }
        let Some(node) = self.node_with(payout.payee_pubkey.as_deref()).await else {
            return;
        };
        if let Ok(Some(invoice)) = node.lnd.lookup_invoice(&hash).await {
            if invoice.state == "SETTLED" {
                payout.amount_sats = Some(invoice.amt_paid_sat);
                payout.preimage = Some(invoice.preimage);
                payout.payee_alias = Some(node.name().await);
                if self
                    .inner
                    .payee_node
                    .as_ref()
                    .is_some_and(|payee| std::ptr::eq(payee, node))
                {
                    payout.payee = PayeeCheck::SettledOnPayee;
                }
            }
        }
    }

    async fn alias_of(&self, pubkey: Option<&str>) -> Option<String> {
        let pubkey = pubkey?;
        if let Some(node) = self.node_with(Some(pubkey)).await {
            return Some(node.name().await);
        }
        self.inner
            .nodes
            .first()?
            .lnd
            .alias_of(pubkey)
            .await
            .ok()
            .flatten()
    }

    /// Each paid ticket's refund, once its competition ended. A settled one whose payment was
    /// found is not looked up again.
    async fn refunds(
        &self,
        competition_id: Uuid,
        entries: &[EntryTrace],
        players: &HashMap<String, SynthUser>,
        previous: Option<&Trail>,
        gaps: &mut Vec<String>,
    ) -> Vec<RefundSeen> {
        let mut refunds = Vec::new();
        for entry in entries
            .iter()
            .filter(|entry| entry.paid || entry.may_have_paid())
        {
            let (Some(ticket_id), Some(player)) = (entry.ticket_id, players.get(&entry.user))
            else {
                continue;
            };
            let earlier =
                previous.and_then(|p| p.refunds.iter().find(|r| r.ticket_id == ticket_id));
            if let Some(done) = earlier.filter(|r| {
                r.is_settled()
                    && r.updated_at.is_some()
                    && (r.payment_hash.is_none() || r.preimage.is_some())
            }) {
                refunds.push(done.clone());
                continue;
            }
            match self
                .inner
                .client
                .check_ticket_refund(&player.nostr_keys, &competition_id, &ticket_id)
                .await
            {
                Ok(Some(refund)) => {
                    let mut seen = RefundSeen {
                        user: entry.user.clone(),
                        ticket_id,
                        state: refund.state,
                        paid_sats: refund.paid_sats,
                        ark_txid: refund.ark_txid,
                        invoice: refund.invoice,
                        payment_hash: refund.payment_hash,
                        preimage: None,
                        fee_msat: None,
                        paid_by: None,
                        written_off: refund.written_off,
                        created_at: refund.created_at,
                        updated_at: Some(refund.updated_at),
                    };
                    if let Some(hash) = seen.payment_hash.clone() {
                        for node in &self.inner.nodes {
                            if let Ok(Some(paid)) = node.lnd.payment(&hash).await {
                                seen.preimage = Some(paid.preimage);
                                seen.fee_msat = Some(paid.fee_msat);
                                seen.paid_by = Some(node.name().await);
                                break;
                            }
                        }
                    }
                    refunds.push(seen);
                }
                Ok(None) => {}
                Err(e) => {
                    gaps.push(format!("{}'s refund: {e:#}", entry.user));
                    refunds.extend(earlier.cloned());
                }
            }
        }
        refunds
    }

    /// Ask the coordinator, every few minutes, which competitions that never ran still hold
    /// escrows, and sooner after it did not answer. Its competition list is large, so pages never
    /// wait on it.
    async fn check_unrefunded_competitions(&self) {
        let due = self
            .inner
            .unrefunded
            .lock()
            .expect("unrefunded competitions lock")
            .as_ref()
            .is_none_or(|(at, found)| {
                let every = if found.error.is_some() {
                    UNREFUNDED_RETRY
                } else {
                    UNREFUNDED_EVERY
                };
                at.elapsed() >= every
            });
        if !due {
            return;
        }
        let now = OffsetDateTime::now_utc();
        let checked = match self.inner.client.list_operator_competitions().await {
            Ok(competitions) => {
                crate::server::metrics::UNREFUNDED_LAST_LISTED.set(now.unix_timestamp() as f64);
                UnrefundedCompetitions {
                    checked_at: now,
                    listed_at: Some(now),
                    competitions: unrefunded(&competitions, now),
                    error: None,
                }
            }
            Err(e) => {
                warn!("The coordinator did not list competitions holding escrows: {e:#}");
                crate::server::metrics::UNREFUNDED_CHECK_FAILURES.inc();
                let (listed_at, competitions) = self
                    .inner
                    .unrefunded
                    .lock()
                    .expect("unrefunded competitions lock")
                    .as_ref()
                    .map(|(_, found)| (found.listed_at, found.competitions.clone()))
                    .unwrap_or_default();
                UnrefundedCompetitions {
                    checked_at: now,
                    listed_at,
                    competitions,
                    error: Some(format!("{e:#}")),
                }
            }
        };
        *self
            .inner
            .unrefunded
            .lock()
            .expect("unrefunded competitions lock") = Some((Instant::now(), checked));
    }

    /// Ask ark-swapd, every few minutes, for swaps that record no escrow output.
    async fn check_unrecorded_swaps(&self) {
        let Some(ark_swap) = &self.inner.ark_swap else {
            return;
        };
        let due = self
            .inner
            .unrecorded
            .lock()
            .expect("unrecorded swaps lock")
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= UNRECORDED_SWAPS_EVERY);
        if !due {
            return;
        }
        let checked = match ark_swap.swaps_without_escrow_vtxo().await {
            Ok(swaps) => UnrecordedSwaps {
                checked_at: OffsetDateTime::now_utc(),
                swaps,
                error: None,
            },
            Err(e) => UnrecordedSwaps {
                checked_at: OffsetDateTime::now_utc(),
                swaps: Vec::new(),
                error: Some(format!("{e:#}")),
            },
        };
        *self.inner.unrecorded.lock().expect("unrecorded swaps lock") =
            Some((Instant::now(), checked));
    }
}

/// The node an invoice pays.
fn payee_of(invoice: &lightning_invoice::Bolt11Invoice) -> String {
    invoice
        .payee_pub_key()
        .copied()
        .unwrap_or_else(|| invoice.recover_payee_pub_key())
        .to_string()
}

/// Arkade outputs by `txid:vout`, from the server's indexer, in one request per page of at most
/// `INDEXER_PAGE`. Outputs it does not know are left out.
async fn indexed_vtxos(
    http: &reqwest::Client,
    arkd: &str,
    outpoints: &[String],
) -> Result<HashMap<String, VtxoSeen>> {
    #[derive(Deserialize)]
    struct Found {
        #[serde(default)]
        vtxos: Vec<Indexed>,
        #[serde(default)]
        page: Option<Page>,
    }
    #[derive(Deserialize)]
    struct Page {
        #[serde(default, deserialize_with = "number")]
        next: u64,
        #[serde(default, deserialize_with = "number")]
        total: u64,
    }
    #[derive(Deserialize)]
    struct Outpoint {
        txid: String,
        #[serde(default, deserialize_with = "number")]
        vout: u64,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Indexed {
        outpoint: Outpoint,
        #[serde(default, deserialize_with = "number")]
        amount: u64,
        #[serde(default, deserialize_with = "number", alias = "expires_at")]
        expires_at: u64,
        #[serde(default, alias = "is_spent")]
        is_spent: bool,
        #[serde(default, alias = "is_swept")]
        is_swept: bool,
        #[serde(default, alias = "spent_by")]
        spent_by: String,
        #[serde(default, alias = "settled_by")]
        settled_by: String,
    }
    fn number<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Number {
            Text(String),
            Plain(u64),
        }
        match Number::deserialize(deserializer)? {
            Number::Text(text) if text.is_empty() => Ok(0),
            Number::Text(text) => text.parse().map_err(serde::de::Error::custom),
            Number::Plain(number) => Ok(number),
        }
    }
    let non_empty = |text: String| Some(text).filter(|text| !text.is_empty());
    let url = format!("{}/v1/indexer/vtxos", arkd.trim_end_matches('/'));
    let mut query: Vec<(&str, String)> = outpoints
        .iter()
        .map(|outpoint| ("outpoints", outpoint.clone()))
        .collect();
    query.push(("page.size", INDEXER_PAGE.to_string()));
    let mut found = HashMap::new();
    let mut index = 0;
    loop {
        let permit =
            tokio::time::timeout(Duration::from_secs(10), ark_grpc::vtxo_request_permit(arkd))
                .await
                .context("the Arkade indexer is backing off; defer this lookup")??;
        // Count attempts at the outbound boundary, including every page. Do not
        // log the URL query: it contains players' outpoints.
        log::info!(target: "ark_indexer", "ark_indexer_request protocol=rest method=GetVtxos page={index} outpoints={}", outpoints.len());
        let response = http
            .get(&url)
            .query(&query)
            .query(&[("page.index", index)])
            .send()
            .await
            .context("ask the Arkade indexer")?;
        // Trouble at the indexer, or a refusal of us, backs every lookup off. A
        // refusal of this lookup, or a page that fails to decode, is an answer.
        let status = response.status();
        anyhow::ensure!(
            !ark_grpc::http_status_backs_off(status.as_u16()),
            "{status}"
        );
        let body = response.bytes().await.context("read the Arkade indexer")?;
        permit.succeeded();
        anyhow::ensure!(status.is_success(), "{status}");
        let page: Found = serde_json::from_slice(&body).context("read the Arkade indexer")?;
        found.extend(page.vtxos.into_iter().map(|vtxo| {
            (
                format!("{}:{}", vtxo.outpoint.txid, vtxo.outpoint.vout),
                VtxoSeen {
                    amount_sat: vtxo.amount,
                    // The indexer gives seconds; some versions give milliseconds.
                    expires_at: Some(vtxo.expires_at)
                        .filter(|at| *at > 0)
                        .map(|at| if at > 10_000_000_000 { at / 1000 } else { at } as i64),
                    spent: vtxo.is_spent,
                    swept: vtxo.is_swept,
                    spent_by: non_empty(vtxo.spent_by),
                    settled_by: non_empty(vtxo.settled_by),
                },
            )
        }));
        // Pages of `INDEXER_PAGE` outpoints fit in one page of answers; a further page is
        // followed only if the indexer says there is one.
        match page.page {
            Some(page) if page.next > index && page.next < page.total => index = page.next,
            _ => break,
        }
    }
    Ok(found)
}

/// What is held while money is stuck, and what happened to it once it moved.
fn held(
    trail: &Trail,
    entries: &[EntryTrace],
    previous: Option<Held>,
    now: OffsetDateTime,
) -> Option<Held> {
    match (&trail.money, previous) {
        (Money::Stuck { reason, since }, previous) => {
            let (sats, nearest_expiry) = holding(trail, entries, now);
            Some(match previous.filter(|held| held.until.is_none()) {
                // Keep when it was first held, but say why it is held now: refunds that went
                // through since then change the reason ("1 of 2 escrows were refunded").
                Some(held) => Held {
                    reason: reason.clone(),
                    sats,
                    nearest_expiry,
                    ..held
                },
                None => Held {
                    since: *since,
                    found: now,
                    reason: reason.clone(),
                    sats,
                    nearest_expiry,
                    until: None,
                    then: None,
                },
            })
        }
        (Money::Following | Money::Unverified { .. }, previous) => previous,
        (moved, Some(held)) if held.until.is_none() => Some(Held {
            until: Some(now),
            then: Some(match moved {
                Money::Refunded => {
                    let txids: Vec<&str> = trail
                        .refunds
                        .iter()
                        .filter_map(|refund| refund.ark_txid.as_deref())
                        .collect();
                    if txids.is_empty() {
                        "refunded".to_string()
                    } else {
                        format!("refunded by Arkade transaction {}", txids.join(", "))
                    }
                }
                Money::PaidOut => "paid out to the winners".to_string(),
                Money::WrittenOff { reason } => format!("written off: {reason}"),
                other => format!("it moved on: {}", other.words()),
            }),
            ..held
        }),
        (_, previous) => previous,
    }
}

/// Each newly stuck child receives its full watch interval even if another held money earlier.
fn keep_following(trail: &Trail, now: OffsetDateTime, watch_secs: u64) -> bool {
    let watch = time::Duration::seconds(i64::try_from(watch_secs).unwrap_or(i64::MAX));
    let own_pending = match trail.money {
        Money::Stuck { .. } => trail
            .held
            .as_ref()
            .is_none_or(|held| now - held.found <= watch),
        _ => !trail.money.is_final(),
    };
    own_pending
        || trail
            .pools
            .iter()
            .any(|pool| keep_following(&pool.trail, now, watch_secs))
}

/// Add every still-held child liability to the queue's dashboard total.
fn include_pool_holdings(own: Option<Held>, pools: &[PoolTrail], money: &Money) -> Option<Held> {
    if !matches!(money, Money::Stuck { .. }) {
        return own;
    }
    let mut total = own?;
    if total.until.is_some() {
        return Some(total);
    }
    for child in pools
        .iter()
        .filter_map(|pool| pool.trail.held.as_ref())
        .filter(|held| held.until.is_none())
    {
        total.sats = total.sats.saturating_add(child.sats);
        total.since = total.since.min(child.since);
        total.found = total.found.min(child.found);
        total.nearest_expiry = total
            .nearest_expiry
            .into_iter()
            .chain(child.nearest_expiry)
            .min();
    }
    Some(total)
}

/// What stuck money amounts to, in sats, and the soonest one of its escrows expires or opens its
/// refund leaf after `now`. Escrows hold it until the contract is funded; the contract holds it
/// after.
fn holding(trail: &Trail, entries: &[EntryTrace], now: OffsetDateTime) -> (u64, Option<i64>) {
    let contracted = trail.competition.as_ref().is_some_and(super::contracted);
    if contracted {
        let states = super::payout_states(&trail.payouts, trail.ended());
        let unpaid: u64 = trail
            .payouts
            .iter()
            .zip(&states)
            .filter(|(_, state)| state.is_owed() && **state != PayoutState::Paid)
            .map(|(payout, _)| payout.owed_sats)
            .sum();
        let pot = trail.settlement.as_ref().map(|s| s.pot_sats);
        return (if unpaid > 0 { unpaid } else { pot.unwrap_or(0) }, None);
    }
    let mut sats = 0;
    let mut nearest: Option<i64> = None;
    for entry in trail.paid_entries(entries) {
        // A written-off refund is no longer owed: nothing holds it for anyone to move.
        if trail
            .refund_of(entry)
            .is_some_and(|refund| refund.is_settled() || refund.written_off)
        {
            continue;
        }
        let swap = trail.swap_of(entry);
        sats += swap
            .map(|swap| swap.amount_sat)
            .or(entry.amount_sats)
            .unwrap_or(0);
        let expiries = [
            swap.and_then(|swap| swap.vtxo.as_ref()?.expires_at),
            entry.escrow.map(|escrow| escrow.refund_at),
        ];
        for at in expiries
            .into_iter()
            .flatten()
            .filter(|at| *at > now.unix_timestamp())
        {
            nearest = Some(nearest.map_or(at, |nearest| nearest.min(at)));
        }
    }
    (sats, nearest)
}

/// The entries a run's steps recorded, finished or not.
pub fn entries_of(steps: &[TestStep]) -> Vec<EntryTrace> {
    steps
        .iter()
        .filter(|step| step.step_name.ends_with("_enter"))
        .filter_map(|step| step.details_json.as_deref())
        .filter_map(|details| serde_json::from_str::<EntryTrace>(details).ok())
        .collect()
}

/// How many entries may have moved money that synth cannot account for: an entry step whose
/// details are missing or unreadable, and an entry that reached paying without its step seeing the
/// payment end, which the paying node could not answer for either.
fn unverified_entries(
    steps: &[TestStep],
    entries: &[EntryTrace],
    late_payments: &[LatePayment],
) -> usize {
    let unreadable = steps
        .iter()
        .filter(|step| step.step_name.ends_with("_enter"))
        .filter(|step| {
            step.details_json
                .as_deref()
                .and_then(|details| serde_json::from_str::<serde_json::Value>(details).ok())
                .filter(|details| details.get("paid").is_some_and(|paid| paid.is_boolean()))
                .and_then(|details| serde_json::from_value::<EntryTrace>(details).ok())
                .is_none()
        })
        .count();
    let unanswered = entries
        .iter()
        .filter(|entry| {
            entry.may_have_paid()
                && !late_payments
                    .iter()
                    .any(|late| Some(&late.payment_hash) == entry.payment_hash.as_ref())
        })
        .count();
    unreadable + unanswered
}

/// What was last seen of a followed run.
#[derive(Debug, Clone)]
struct Seen {
    /// Its competition, as `fingerprint` gives it.
    fingerprint: String,
    /// When its trail was last refreshed.
    refreshed: Instant,
    /// When its competition was last seen to move, if it was since synth started.
    changed: Option<Instant>,
}

/// Whether a run's trail is due a refresh at `now`, its competition being `fingerprint`: at once
/// when the competition moved, every `fast` for `FAST_AFTER_CHANGE` after, and every `slow`
/// otherwise.
fn is_due(
    last: Option<&Seen>,
    fingerprint: &str,
    fast: Duration,
    slow: Duration,
    now: Instant,
) -> bool {
    let Some(last) = last else {
        return true;
    };
    if last.fingerprint != fingerprint {
        return true;
    }
    let moved_lately = last
        .changed
        .is_some_and(|changed| now.saturating_duration_since(changed) < FAST_AFTER_CHANGE);
    let every = if moved_lately { fast } else { slow };
    now.saturating_duration_since(last.refreshed) >= every
}

/// Arkade outputs by `txid:vout`, as the indexer answered for them, or why it did not.
type Vtxos = HashMap<String, std::result::Result<VtxoSeen, String>>;

#[derive(Default)]
struct Placement {
    root: Vec<EntryTrace>,
    pools: HashMap<Uuid, Vec<EntryTrace>>,
    uncertain: usize,
    gaps: Vec<String>,
}

fn refunds_due(competition: &CompetitionResponse) -> bool {
    ended(competition)
        || (competition.kind == CompetitionKind::Queued && competition.pools_formed_at.is_some())
}

/// Zero is an entitlement only when the contract explicitly excludes this player from its outcome.
fn payout_terms_known(settlement: Option<&Settlement>, payouts: &[PayoutSeen]) -> bool {
    settlement.is_some_and(|settlement| {
        settlement.decided.is_some()
            && settlement.shares.iter().any(|share| share.weight > 0)
            && payouts.iter().all(|payout| {
                settlement.shares.iter().any(|share| {
                    share.pubkey == payout.pubkey
                        && share.weight == payout.weight
                        && share.owed_sats == payout.owed_sats
                })
            })
    })
}

/// A receipt cannot settle separate liabilities in different competitions.
fn reused_payout_hashes(gathered: &Gathered) -> HashSet<String> {
    let mut owners = HashMap::new();
    let mut reused = HashSet::new();
    for trail in
        std::iter::once(&gathered.trail).chain(gathered.pools.iter().map(|pool| &pool.trail))
    {
        for payout in trail.payouts.iter().filter(|payout| payout.owed_sats > 0) {
            let Some(hash) = payout.payment_hash.as_ref() else {
                continue;
            };
            let hash = hash.to_ascii_lowercase();
            if owners
                .insert(hash.clone(), trail.competition_id)
                .is_some_and(|owner| owner != trail.competition_id)
            {
                reused.insert(hash);
            }
        }
    }
    reused
}

/// Conclude one competition without writing a partial parent verdict.
fn conclude_scope(gathered: &mut Gathered, vtxos: &Vtxos, reused_hashes: &HashSet<String>) {
    let asked = gathered.own_outpoints();
    let trail = &mut gathered.trail;
    for swap in &mut trail.swaps {
        let Some(outpoint) = swap.escrow_vtxo.as_ref().filter(|o| asked.contains(*o)) else {
            continue;
        };
        match vtxos.get(outpoint) {
            Some(Ok(found)) => swap.vtxo = Some(found.clone()),
            Some(Err(error)) => trail.gaps.push(format!("the Arkade indexer: {error}")),
            None => trail.gaps.push(format!(
                "the Arkade indexer does not know {}'s escrow output",
                swap.user
            )),
        }
    }
    trail.money = judge(&Evidence {
        running: gathered.run.status == "running",
        competition: trail.competition.as_ref(),
        decided: trail
            .settlement
            .as_ref()
            .is_some_and(|settlement| settlement.decided.is_some()),
        payout_terms_known: payout_terms_known(trail.settlement.as_ref(), &trail.payouts),
        payouts: &trail.payouts,
        refunds: &trail.refunds,
        paid_entries: trail.paid_entries(&gathered.entries).len(),
        unverified_entries: gathered.unverified_entries,
        give_up: gathered.run.status != "running"
            && trail
                .follow_until
                .is_some_and(|until| gathered.now >= until),
        refunds_open_at: trail
            .paid_entries(&gathered.entries)
            .iter()
            .filter_map(|entry| entry.escrow)
            .filter_map(|escrow| OffsetDateTime::from_unix_timestamp(escrow.refund_at).ok())
            .max(),
        now: gathered.now,
    });
    if trail.payouts.iter().any(|payout| {
        payout.owed_sats > 0
            && payout
                .payment_hash
                .as_ref()
                .is_some_and(|hash| reused_hashes.contains(&hash.to_ascii_lowercase()))
    }) {
        let reason =
            "a payout payment hash is reused by another competition; settlement cannot be verified";
        trail.gaps.push(reason.into());
        trail.money = Money::Unverified {
            reason: reason.into(),
        };
    }
    trail.held = held(
        trail,
        &gathered.entries,
        gathered
            .previous
            .as_ref()
            .and_then(|trail| trail.held.clone()),
        gathered.now,
    );
}

/// A run's money, looked up but for its escrow outputs and not judged yet.
struct Gathered {
    pools: Vec<Gathered>,
    run: TestRun,
    entries: Vec<EntryTrace>,
    previous: Option<Trail>,
    trail: Trail,
    unverified_entries: usize,
    /// Held money is looked at closely, down to its escrow outputs, when the indexer is known.
    inspect_vtxos: bool,
    now: OffsetDateTime,
}

impl Gathered {
    /// The escrow outputs to ask the Arkade indexer about: those that can still change. One seen
    /// spent or swept, or whose entry's refund has settled, is not asked about again.
    fn outpoints(&self) -> Vec<String> {
        self.own_outpoints()
            .into_iter()
            .chain(self.pools.iter().flat_map(Gathered::own_outpoints))
            .collect()
    }

    fn own_outpoints(&self) -> Vec<String> {
        if !self.inspect_vtxos {
            return Vec::new();
        }
        self.trail
            .swaps
            .iter()
            .filter(|swap| {
                !swap
                    .vtxo
                    .as_ref()
                    .is_some_and(|vtxo| vtxo.spent || vtxo.swept)
            })
            .filter(|swap| {
                !self
                    .entries
                    .iter()
                    .filter(|entry| entry.payment_hash.as_ref() == Some(&swap.payment_hash))
                    .any(|entry| {
                        self.trail
                            .refund_of(entry)
                            .is_some_and(RefundSeen::is_settled)
                    })
            })
            .filter_map(|swap| swap.escrow_vtxo.clone())
            .collect()
    }
}

fn competition_of(run: &TestRun) -> Option<Uuid> {
    run.competition_id.as_deref()?.parse().ok()
}

/// What changes when a competition moves on in a way that matters to its money.
fn fingerprint(competition: &CompetitionResponse) -> String {
    format!(
        "{}|{}|{}|{:?}|{}",
        competition
            .state
            .as_deref()
            .unwrap_or(competition.inferred_status()),
        competition.total_paid_entries,
        competition.total_paid_out_entries,
        competition.funding_outpoint,
        competition.attestation.is_some(),
    )
}

fn parse_time(at: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).ok()
}

/// Keep the grace anchored to contract terms, never to when an HTTP refresh happens.
/// Persist the greatest deadline so a later outage or a slim response cannot shorten it.
fn settlement_deadline(
    run: &TestRun,
    competition: Option<&CompetitionResponse>,
    entries: &[EntryTrace],
    previous: Option<&Trail>,
    config: &TrailConfig,
) -> Option<OffsetDateTime> {
    let mut milestones = Vec::new();
    milestones.extend(parse_time(&run.started_at));
    if let Some(competition) = competition {
        for name in ["end_observation_date", "signing_date"] {
            milestones.extend(
                competition
                    .event_submission
                    .get(name)
                    .and_then(serde_json::Value::as_str)
                    .and_then(parse_time),
            );
        }
        milestones.extend(
            competition
                .event_announcement
                .as_ref()
                .and_then(|announcement| announcement.get("expiry"))
                .and_then(serde_json::Value::as_i64)
                .and_then(|at| OffsetDateTime::from_unix_timestamp(at).ok()),
        );
        milestones.extend(
            [
                competition.completed_at,
                competition.cancelled_at,
                competition.failed_at,
                competition.outcome_broadcasted_at,
                competition.expiry_broadcasted_at,
            ]
            .into_iter()
            .flatten(),
        );
    }
    milestones.extend(
        entries
            .iter()
            .filter_map(|entry| entry.escrow)
            .filter_map(|escrow| {
                escrow
                    .refund_at
                    .checked_add(i64::from(escrow.solo_delay_secs))
            })
            .filter_map(|at| OffsetDateTime::from_unix_timestamp(at).ok()),
    );
    let grace =
        time::Duration::seconds(i64::try_from(config.follow_timeout_secs).unwrap_or(i64::MAX));
    let deadline = milestones
        .into_iter()
        .max()
        .and_then(|at| at.checked_add(grace));
    deadline
        .into_iter()
        .chain(previous.and_then(|trail| trail.follow_until))
        .max()
}

/// Open the nodes a tracker can look payments up on: the payer, and the node entries are paid to.
pub fn nodes(configs: &[&LndConfig]) -> Vec<Lnd> {
    configs
        .iter()
        .filter_map(|config| {
            Lnd::new(config)
                .context("open a node to trace payments on")
                .map_err(|e| warn!("{e:#}"))
                .ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse, routing::get, Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        tracker: Tracker,
        server: tokio::task::JoinHandle<()>,
        /// Where the one server answers.
        url: String,
        _data: tempfile::TempDir,
    }

    /// One server answers for the coordinator, the payer's node, the explorer, and ark-swapd.
    async fn fixture(router: Router, with_payer: bool, with_ark_swap: bool) -> Fixture {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let data = tempfile::tempdir().unwrap();
        let db = SynthDb::new(data.path().join("synth.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let payer = with_payer.then(|| {
            let macaroon = data.path().join("test.macaroon");
            std::fs::write(&macaroon, [0u8]).unwrap();
            Lnd::new(&LndConfig {
                rest_url: url.clone(),
                macaroon_file: macaroon,
                tls_cert_file: None,
                fee_limit_sats: 100,
                payment_timeout_secs: 1,
            })
            .unwrap()
        });
        let ark_swap = with_ark_swap.then(|| {
            let token = data.path().join("token");
            std::fs::write(&token, "secret").unwrap();
            ArkSwap::new(&crate::ark_swap::ArkSwapConfig {
                url: url.clone(),
                token_file: token,
            })
            .unwrap()
        });
        Fixture {
            tracker: Tracker::new(
                CoordinatorClient::new(&url, None),
                db,
                Events::new(),
                payer,
                Vec::new(),
                None,
                ark_swap,
                TrailConfig {
                    follow_timeout_secs: 0,
                    explorer_url: url.clone(),
                    ..TrailConfig::default()
                },
            )
            .unwrap(),
            server,
            url,
            _data: data,
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl Fixture {
        fn db(&self) -> &SynthDb {
            &self.tracker.inner.db
        }

        fn follow_for(&mut self, secs: u64) {
            Arc::get_mut(&mut self.tracker.inner)
                .unwrap()
                .config
                .follow_timeout_secs = secs;
        }

        /// A finished run that made a competition and entered `entries`.
        async fn run(&self, competition_id: Uuid, entries: &[serde_json::Value]) -> TestRun {
            let db = self.db();
            let run_id = db.create_run("full_lifecycle", None).await.unwrap();
            let details = serde_json::json!({ "competition_id": competition_id }).to_string();
            db.add_step(&run_id, "create_competition", 1, None, Some(&details))
                .await
                .unwrap();
            for entry in entries {
                db.add_step(
                    &run_id,
                    &format!("user_{}_enter", entry["user"].as_str().unwrap()),
                    1,
                    None,
                    Some(&entry.to_string()),
                )
                .await
                .unwrap();
            }
            db.complete_run(&run_id, None).await.unwrap();
            db.get_run(&run_id).await.unwrap().unwrap()
        }
    }

    fn competition(id: Uuid, json: serde_json::Value) -> CompetitionResponse {
        let mut base = serde_json::json!({
            "id": id,
            "created_at": "2026-09-24T01:00:00Z",
            "event_submission": {},
        });
        base.as_object_mut()
            .unwrap()
            .extend(json.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[tokio::test]
    async fn queue_tracking_waits_for_child_payouts_and_retains_placements_across_outages() {
        use std::sync::atomic::AtomicBool;
        let queue_id = Uuid::now_v7();
        let paid_pool = Uuid::now_v7();
        let cancelled_pool = Uuid::now_v7();
        let tickets = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
        let accepted = [Uuid::now_v7(), Uuid::now_v7()];
        let listed = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let completed = Arc::new(AtomicBool::new(false));
        let terms_known = Arc::new(AtomicBool::new(false));
        let unavailable = Arc::new(AtomicBool::new(false));
        let refunds = Arc::new(Mutex::new(Vec::new()));
        let entries_state = listed.clone();
        let entries_down = unavailable.clone();
        let pool_done = completed.clone();
        let pool_terms = terms_known.clone();
        let requested_refunds = refunds.clone();
        let router = Router::new()
            .route("/api/v1/entries", get(move || {
                let listed = entries_state.clone();
                let unavailable = entries_down.clone();
                async move {
                    if unavailable.load(Ordering::SeqCst) {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    Json(listed.lock().unwrap().clone()).into_response()
                }
            }))
            .route("/api/v1/competitions/{id}", get(move |axum::extract::Path(id): axum::extract::Path<Uuid>| {
                let completed = pool_done.clone();
                let terms_known = pool_terms.clone();
                async move {
                    let mut value = serde_json::json!({
                        "id":id, "created_at":"2026-09-24T01:00:00Z", "event_submission":{},
                        "kind":"pool", "parent_id":queue_id,
                    });
                    if id == cancelled_pool {
                        value["cancelled_at"] = "2026-09-24T03:00:00Z".into();
                    } else if completed.load(Ordering::SeqCst) {
                        value["completed_at"] = "2026-09-24T03:00:00Z".into();
                    }
                    if id == paid_pool && terms_known.load(Ordering::SeqCst) {
                        let known: serde_json::Value = serde_json::from_str(include_str!("../fixtures/lab-competition.json")).unwrap();
                        for field in ["contract_parameters", "event_announcement", "attestation"] {
                            value[field] = known[field].clone();
                        }
                        value["contract_parameters"]["outcome_payouts"]["att3"] = serde_json::json!({"1":100});
                    }
                    Json(value)
                }
            }))
            .route("/api/v1/competitions/{id}/tickets/{ticket}/refund", get(move |axum::extract::Path((id,ticket)): axum::extract::Path<(Uuid,Uuid)>| {
                let refunds = requested_refunds.clone();
                async move {
                    refunds.lock().unwrap().push((id,ticket));
                    Json(serde_json::json!({"state":"settled","paid_sats":1000,"ark_txid":null,"updated_at":1}))
                }
            }));
        let fixture = fixture(router, false, false).await;
        let mut traces = Vec::new();
        for (index, name) in ["alice", "bob", "carol"].into_iter().enumerate() {
            let user = fixture.db().get_or_create_user(name).await.unwrap();
            traces.push(serde_json::json!({
                "user":name, "nostr_pubkey":user.nostr_pubkey, "paid":true,
                "amount_sats":1000, "ticket_id":tickets[index], "entry_id":tickets[index],
                "entry_submitted":index < 2,
            }));
            if index < 2 {
                listed.lock().unwrap().push(serde_json::json!({
                    "id":accepted[index], "ticket_id":tickets[index],
                    "event_id":if index == 0 { paid_pool } else { cancelled_pool },
                    "pubkey":user.nostr_pubkey, "ephemeral_pubkey":if index == 0 { "020033e61d10ed276d0e2799f036f6367e7ba25182f82231acb52ffc5572f9b7f5" } else { name },
                    "signed_at":null,"paid_at":null,"paid_out_at":null,
                }));
            }
        }
        let run = fixture.run(queue_id, &traces).await;
        let queue = competition(
            queue_id,
            serde_json::json!({
                "kind":"queued", "pools_formed_at":"2026-09-24T03:00:00Z",
                "pools":[{"competition_id":paid_pool,"pool_index":0,"players":2},
                         {"competition_id":cancelled_pool,"pool_index":1,"players":2}],
            }),
        );
        let pending = fixture
            .tracker
            .refresh_run(&run, queue_id, Ok(queue.clone()))
            .await
            .unwrap();
        assert!(
            !pending.money.is_good(),
            "a completed queue cannot hide an unfinished pool"
        );
        assert_eq!(pending.pools.len(), 2);
        assert!(pending
            .pools
            .iter()
            .any(|pool| pool.trail.competition_id == paid_pool && pool.ticket_ids == [tickets[0]]));
        assert!(refunds.lock().unwrap().contains(&(queue_id, tickets[2])));
        assert!(refunds
            .lock()
            .unwrap()
            .contains(&(cancelled_pool, tickets[1])));
        completed.store(true, Ordering::SeqCst);
        let missing_terms = fixture
            .tracker
            .refresh_run(&run, queue_id, Ok(queue.clone()))
            .await
            .unwrap();
        assert!(
            !missing_terms.money.is_good(),
            "completed without settlement terms cannot prove zero entitlement"
        );
        terms_known.store(true, Ordering::SeqCst);
        let settled = fixture
            .tracker
            .refresh_run(&run, queue_id, Ok(queue.clone()))
            .await
            .unwrap();
        assert_eq!(settled.money, Money::PaidOut);
        assert_eq!(
            settled
                .pools
                .iter()
                .find(|pool| pool.trail.competition_id == paid_pool)
                .unwrap()
                .trail
                .payouts
                .len(),
            1
        );
        unavailable.store(true, Ordering::SeqCst);
        let mut retained = fixture
            .tracker
            .gather(&run, queue_id, Ok(queue))
            .await
            .unwrap();
        assert!(retained.entries.iter().all(|entry| entry.user == "carol"));
        assert_eq!(
            retained
                .pools
                .iter()
                .map(|pool| pool.entries.len())
                .sum::<usize>(),
            2
        );
        assert!(
            retained
                .pools
                .iter()
                .flat_map(|pool| &pool.entries)
                .all(|entry| entry.entry_id.is_some_and(|id| accepted.contains(&id))),
            "accepted entry IDs survive entry-list outages"
        );
        let saved = fixture.db().get_trail(&run.id).await.unwrap().unwrap();
        assert_eq!(
            saved.pools.len(),
            2,
            "ticket placement survives a database round trip"
        );
        let since = time::macros::datetime!(2026-09-24 03:00:00 UTC);
        let mut root_held = Held {
            since: since + time::Duration::HOUR,
            found: since + time::Duration::HOUR,
            reason: "pool liabilities remain held".into(),
            sats: 0,
            nearest_expiry: None,
            until: None,
            then: None,
        };
        let mut children = saved.pools.clone();
        for child in &mut children {
            child.trail.held = Some(Held {
                since,
                found: since,
                sats: 1000,
                nearest_expiry: Some(99),
                ..root_held.clone()
            });
        }
        root_held = include_pool_holdings(
            Some(root_held),
            &children,
            &Money::Stuck {
                reason: "pool liabilities remain held".into(),
                since,
            },
        )
        .unwrap();
        assert_eq!(root_held.sats, 2000);
        assert_eq!(root_held.nearest_expiry, Some(99));
        assert_eq!(root_held.since, since);
        assert_eq!(root_held.found, since);
        for pool in &mut retained.pools {
            pool.trail.payouts = vec![PayoutSeen {
                owed_sats: 1000,
                payment_hash: Some("ab".repeat(32)),
                ..PayoutSeen::default()
            }];
        }
        let conflicting = fixture
            .tracker
            .conclude(retained, &HashMap::new())
            .await
            .unwrap();
        assert!(matches!(conflicting.money, Money::Unverified { .. }));
        assert!(conflicting.pools.iter().all(|pool| matches!(&pool.trail.money, Money::Unverified { reason } if reason.contains("reused"))));
    }

    #[tokio::test]
    async fn a_lost_submission_response_is_recovered_by_ticket_without_assuming_acceptance() {
        let competition_id = Uuid::now_v7();
        let ticket_id = Uuid::now_v7();
        let accepted_id = Uuid::now_v7();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let fixture = fixture(
            Router::new().route(
                "/api/v1/entries",
                get(move || {
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!([{
                            "id": accepted_id,
                            "event_id": competition_id,
                            "ticket_id": ticket_id,
                            "pubkey": "player",
                            "ephemeral_pubkey": "entry-key",
                            "signed_at": null,
                            "paid_at": null,
                            "paid_out_at": null
                        }]))
                    }
                }),
            ),
            false,
            false,
        )
        .await;
        let players =
            HashMap::from([("alice".to_string(), SynthUser::new_random("alice").unwrap())]);
        let interrupted = EntryTrace {
            user: "alice".into(),
            entry_id: Some(Uuid::now_v7()),
            ticket_id: Some(ticket_id),
            paid: true,
            submission_attempts: 1,
            ..EntryTrace::default()
        };
        let never_submitted = EntryTrace {
            submission_attempts: 0,
            ..interrupted.clone()
        };
        let rejected = EntryTrace {
            ticket_id: Some(Uuid::now_v7()),
            ..interrupted.clone()
        };
        let mut gaps = Vec::new();
        let payouts = fixture
            .tracker
            .payouts(
                competition_id,
                &[interrupted.clone(), never_submitted, rejected],
                &players,
                None,
                None,
                &mut gaps,
            )
            .await;

        assert!(gaps.is_empty());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "only attempted submissions"
        );
        assert_eq!(payouts.len(), 1, "unaccepted attempts do not gain a payout");
        assert_eq!(payouts[0].entry_id, accepted_id, "use the coordinator's id");
        assert_eq!(payouts[0].pubkey, "entry-key");
        assert!(!interrupted.entry_submitted, "intent is not acceptance");
    }

    /// A failed ask for the competitions that never ran keeps the last list, so refunds still
    /// owed stay on the dashboard, and asks again after a minute rather than five.
    #[tokio::test]
    async fn a_failed_unrefunded_check_keeps_the_last_list_and_asks_again_sooner() {
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = asked.clone();
        let cancelled = serde_json::json!([{
            "id": Uuid::now_v7(),
            "state": "cancelled",
            "event_submission": {
                "entry_fee": 1000,
                "start_observation_date": "2026-09-28T21:00:00Z",
            },
            "total_paid_entries": 5,
            "milestones": [{ "name": "cancelled", "at": "2026-09-28T21:26:00Z" }],
            "refunds": { "escrowed": 5, "refunded": 1, "opens_at": "2026-09-29T21:26:00Z" },
        }]);
        let fixture = fixture(
            Router::new().route(
                "/api/v1/admin/competitions",
                get(move || {
                    let asked = counted.clone();
                    let cancelled = cancelled.clone();
                    async move {
                        match asked.fetch_add(1, Ordering::SeqCst) {
                            0 => Json(cancelled).into_response(),
                            _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        }
                    }
                }),
            ),
            false,
            false,
        )
        .await;
        let tracker = &fixture.tracker;
        // Pretend the last ask was `by` earlier than it was.
        let backdate = |by: Duration| {
            let mut last = tracker.inner.unrefunded.lock().unwrap();
            let (at, _) = last.as_mut().unwrap();
            *at = at.checked_sub(by).expect("the clock has run for minutes");
        };

        tracker.check_unrefunded_competitions().await;
        let listed = tracker.unrefunded_competitions().unwrap();
        assert!(listed.error.is_none());
        assert_eq!(listed.competitions.len(), 1);
        assert_eq!(listed.competitions[0].unrefunded, 4);
        tracker.check_unrefunded_competitions().await;
        assert_eq!(asked.load(Ordering::SeqCst), 1, "not due yet");

        backdate(UNREFUNDED_EVERY);
        tracker.check_unrefunded_competitions().await;
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        let failed = tracker.unrefunded_competitions().unwrap();
        assert!(failed.error.as_deref().is_some_and(|e| e.contains("503")));
        assert_eq!(
            failed.competitions, listed.competitions,
            "the last list stays"
        );
        assert_eq!(failed.listed_at, listed.listed_at);
        assert!(failed.checked_at >= listed.checked_at);

        tracker.check_unrefunded_competitions().await;
        assert_eq!(asked.load(Ordering::SeqCst), 2, "not within the minute");
        backdate(UNREFUNDED_RETRY);
        tracker.check_unrefunded_competitions().await;
        assert_eq!(
            asked.load(Ordering::SeqCst),
            3,
            "asked again after a minute"
        );
    }

    #[tokio::test]
    async fn an_unavailable_competition_is_unverified_without_a_second_fetch() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let fixture = fixture(
            Router::new().fallback(move |uri: axum::http::Uri| {
                let calls = counted.clone();
                async move {
                    // The operator's competition list is asked for separately, once a tick.
                    if uri.path() != "/api/v1/admin/competitions" {
                        calls.fetch_add(1, Ordering::SeqCst);
                    }
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
            false,
            false,
        )
        .await;
        let alice = serde_json::json!({
            "user": "alice", "nostr_pubkey": "00", "paid": true, "amount_sats": 1000
        });
        let run = fixture.run(Uuid::now_v7(), &[alice]).await;

        fixture.tracker.tick().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one coordinator lookup");
        let trail = fixture.db().get_trail(&run.id).await.unwrap().unwrap();
        assert!(matches!(trail.money, Money::Unverified { .. }));
        assert!(trail.gaps.iter().any(|gap| gap.contains("503")));
        assert_eq!(
            fixture.db().get_run(&run.id).await.unwrap().unwrap().status,
            "passed",
            "money synth could not verify does not fail the run"
        );
        assert_eq!(fixture.db().runs_to_follow().await.unwrap().len(), 1);
        fixture.tracker.tick().await.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "unverified evidence is retried at the slower cadence"
        );
        assert!(
            !fixture.tracker.inner.seen.lock().unwrap().is_empty(),
            "unverified runs retain their refresh cadence"
        );
    }

    #[tokio::test]
    async fn incomplete_entry_evidence_remains_followed_after_its_deadline() {
        let payment = serde_json::json!({
            "user": "alice", "nostr_pubkey": "00", "paid": false,
            "ticket_id": Uuid::now_v7(), "payment_hash": "00".repeat(32)
        })
        .to_string();
        for details in [
            None,
            Some("{bad json"),
            Some("{}"),
            Some(r#"{"user":"alice","nostr_pubkey":"00"}"#),
            // No payer node is configured to say whether this one was paid.
            Some(payment.as_str()),
        ] {
            let mut fixture = fixture(Router::new(), false, false).await;
            fixture.follow_for(3600);
            let db = fixture.db().clone();
            let competition_id = Uuid::now_v7();
            let run = fixture.run(competition_id, &[]).await;
            db.add_step(&run.id, "user_alice_enter", 1, None, details)
                .await
                .unwrap();
            let competition = competition(competition_id, serde_json::json!({}));

            let trail = fixture
                .tracker
                .refresh_run(&run, competition_id, Ok(competition.clone()))
                .await
                .unwrap();
            assert!(matches!(trail.money, Money::Following), "{details:?}");
            assert!(trail
                .gaps
                .iter()
                .any(|gap| gap.contains("could not be verified")));

            fixture.follow_for(0);
            let mut gathered = fixture
                .tracker
                .gather(&run, competition_id, Ok(competition))
                .await
                .unwrap();
            assert!(
                gathered
                    .trail
                    .follow_until
                    .is_some_and(|until| until > gathered.now),
                "a shorter configured grace cannot shorten the persisted deadline"
            );
            gathered.now = gathered.trail.follow_until.unwrap() + time::Duration::SECOND;
            let trail = fixture
                .tracker
                .conclude(gathered, &HashMap::new())
                .await
                .unwrap();
            assert!(
                matches!(trail.money, Money::Unverified { .. }),
                "{details:?}"
            );
            assert_eq!(db.runs_to_follow().await.unwrap().len(), 1);
        }
    }

    fn track_route(hash: &str, response: serde_json::Value) -> Router {
        let hash = hash.to_string();
        Router::new()
            .route(
                "/v2/router/track/{hash}",
                get(
                    move |axum::extract::Path(asked): axum::extract::Path<String>| {
                        let response = response.clone();
                        let hash = hash.clone();
                        async move {
                            use base64::{engine::general_purpose::URL_SAFE, Engine};
                            if URL_SAFE.decode(&asked).map(hex::encode).ok() == Some(hash) {
                                Json(response).into_response()
                            } else {
                                StatusCode::NOT_FOUND.into_response()
                            }
                        }
                    },
                ),
            )
            .route(
                "/v1/getinfo",
                get(|| async {
                    Json(serde_json::json!({"identity_pubkey": "thor", "alias": "thor"}))
                }),
            )
    }

    /// A restart mid-payment leaves the entry's step with the ticket and hash but not the
    /// payment. The payer says whether it went out: here it did, so the entry counts as paid.
    #[tokio::test]
    async fn an_entry_paid_while_synth_restarted_is_found_on_the_payer() {
        let hash = "cd".repeat(32);
        let paid = serde_json::json!({"result": {
            "payment_hash": hash, "payment_preimage": "ef".repeat(32),
            "status": "SUCCEEDED", "value_sat": "1100", "fee_msat": "20"
        }});
        let fixture = fixture(track_route(&hash, paid), true, false).await;
        let competition_id = Uuid::now_v7();
        let interrupted = serde_json::json!({
            "user": "alice", "nostr_pubkey": "00", "paid": false, "amount_sats": 1100,
            "ticket_id": Uuid::now_v7(), "payment_hash": hash
        });
        let run = fixture.run(competition_id, &[interrupted]).await;
        let created = competition(competition_id, serde_json::json!({}));
        let trail = fixture
            .tracker
            .refresh_run(&run, competition_id, Ok(created))
            .await
            .unwrap();
        assert_eq!(trail.late_payments.len(), 1);
        let entries = entries_of(&fixture.db().get_steps(&run.id).await.unwrap());
        assert_eq!(trail.paid_entries(&entries).len(), 1);
        assert_eq!(
            trail.late_payment(&entries[0]).unwrap().fee_msat,
            20,
            "the payer's record of the payment"
        );
        assert!(
            !matches!(trail.money, Money::NothingPaid),
            "{:?}",
            trail.money
        );
    }

    /// The payer never made the payment: nothing went out, and that is a definite answer.
    #[tokio::test]
    async fn an_entry_the_payer_never_paid_moved_no_money() {
        let hash = "cd".repeat(32);
        let never = serde_json::json!({"error": {"code": 5, "message": "payment isn't initiated"}});
        let fixture = fixture(track_route(&hash, never), true, false).await;
        let competition_id = Uuid::now_v7();
        let interrupted = serde_json::json!({
            "user": "alice", "nostr_pubkey": "00", "paid": false, "amount_sats": 1100,
            "ticket_id": Uuid::now_v7(), "payment_hash": hash
        });
        let run = fixture.run(competition_id, &[interrupted]).await;
        let trail = fixture
            .tracker
            .refresh_run(
                &run,
                competition_id,
                Ok(competition(competition_id, serde_json::json!({}))),
            )
            .await
            .unwrap();
        assert_eq!(trail.money, Money::NothingPaid);
    }

    /// Stuck money on a run synth followed fails the run, in the same write as the trail and the
    /// step saying so. A run first traced after it finished keeps its status.
    #[tokio::test]
    async fn stuck_money_fails_a_followed_run_but_not_a_backfilled_one() {
        let fixture = fixture(Router::new(), false, false).await;
        let competition_id = Uuid::now_v7();
        let alice = serde_json::json!({
            "user": "alice", "nostr_pubkey": "00", "paid": true, "amount_sats": 1100,
            "ticket_id": Uuid::now_v7(), "payment_hash": "ab".repeat(32)
        });
        let an_hour_ago = (OffsetDateTime::now_utc() - time::Duration::hours(1))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let cancelled = competition(
            competition_id,
            serde_json::json!({ "cancelled_at": an_hour_ago }),
        );

        let backfilled = fixture
            .run(competition_id, std::slice::from_ref(&alice))
            .await;
        let trail = fixture
            .tracker
            .refresh_run(&backfilled, competition_id, Ok(cancelled.clone()))
            .await
            .unwrap();
        assert!(matches!(trail.money, Money::Stuck { .. }));
        let run = fixture.db().get_run(&backfilled.id).await.unwrap().unwrap();
        assert_eq!(run.status, "passed", "history is not rewritten");
        assert_eq!(trail.held.as_ref().unwrap().sats, 1100);

        let followed = fixture.run(competition_id, &[alice]).await;
        let mut running = followed.clone();
        running.status = "running".into();
        fixture
            .tracker
            .refresh_run(&running, competition_id, Ok(cancelled.clone()))
            .await
            .unwrap();
        fixture
            .tracker
            .refresh_run(&followed, competition_id, Ok(cancelled))
            .await
            .unwrap();
        let run = fixture.db().get_run(&followed.id).await.unwrap().unwrap();
        assert_eq!(run.status, "failed");
        assert!(run.error_message.unwrap().contains("before its contract"));
        let steps = fixture.db().get_steps(&followed.id).await.unwrap();
        assert_eq!(steps.last().unwrap().step_name, "money_stuck");
        assert_eq!(
            fixture.db().runs_to_follow().await.unwrap().len(),
            2,
            "stuck money is watched until it moves"
        );
    }

    /// Once stuck money moves, the trail says where it was held and how it left.
    #[test]
    fn money_that_moves_keeps_where_it_was_held() {
        let since = time::macros::datetime!(2026-09-24 03:00:00 UTC);
        let later = time::macros::datetime!(2026-09-24 09:00:00 UTC);
        let mut trail = Trail {
            follow_until: None,
            pools: Vec::new(),
            refreshed_at: later,
            competition_id: Uuid::now_v7(),
            competition: None,
            settlement: None,
            swaps: Vec::new(),
            late_payments: Vec::new(),
            payouts: Vec::new(),
            refunds: vec![RefundSeen {
                user: "alice".into(),
                ticket_id: Uuid::now_v7(),
                state: "settled".into(),
                paid_sats: 1080,
                ark_txid: Some("ff".into()),
                invoice: None,
                payment_hash: None,
                preimage: None,
                fee_msat: None,
                paid_by: None,
                written_off: false,
                created_at: None,
                updated_at: None,
            }],
            funding_tx: None,
            outcome_tx: None,
            closing_txs: Vec::new(),
            money: Money::Refunded,
            held: None,
            gaps: Vec::new(),
        };
        let earlier = Held {
            since,
            found: since,
            reason: "not refunded".into(),
            sats: 1090,
            nearest_expiry: None,
            until: None,
            then: None,
        };
        trail.money = Money::Unverified {
            reason: "payee is unavailable".into(),
        };
        assert_eq!(
            held(&trail, &[], Some(earlier.clone()), later),
            Some(earlier.clone()),
            "missing evidence does not prove held money moved"
        );
        trail.money = Money::Following;
        assert_eq!(
            held(&trail, &[], Some(earlier.clone()), later),
            Some(earlier.clone())
        );
        trail.money = Money::Refunded;
        let moved = held(&trail, &[], Some(earlier.clone()), later).unwrap();
        assert_eq!(moved.since, since);
        assert_eq!(moved.until, Some(later));
        assert_eq!(
            moved.then.as_deref(),
            Some("refunded by Arkade transaction ff")
        );
        trail.held = Some(moved.clone());
        assert_eq!(
            held(&trail, &[], Some(moved.clone()), later),
            Some(moved),
            "the record stays once the money moved"
        );
    }

    /// While money stays stuck, the stuck-money table gives the current reason, not the one from
    /// when it was first found: it read "0 of 2 escrows were refunded" after one had been.
    #[test]
    fn stuck_money_keeps_its_reason_current() {
        let since = time::macros::datetime!(2026-09-25 07:57:00 UTC);
        let found = time::macros::datetime!(2026-09-25 18:18:00 UTC);
        let later = time::macros::datetime!(2026-09-25 23:00:00 UTC);
        let now_reason = "the competition was cancelled at 07:57 UTC before its contract, and 1 \
                          of 2 escrows were refunded";
        let trail = Trail {
            follow_until: None,
            pools: Vec::new(),
            refreshed_at: later,
            competition_id: Uuid::now_v7(),
            competition: None,
            settlement: None,
            swaps: Vec::new(),
            late_payments: Vec::new(),
            payouts: Vec::new(),
            refunds: Vec::new(),
            funding_tx: None,
            outcome_tx: None,
            closing_txs: Vec::new(),
            money: Money::Stuck {
                reason: now_reason.into(),
                since,
            },
            held: None,
            gaps: Vec::new(),
        };
        let earlier = Held {
            since,
            found,
            reason: "the competition was cancelled at 07:57 UTC before its contract, and 0 of 2 \
                     escrows were refunded"
                .into(),
            sats: 2200,
            nearest_expiry: None,
            until: None,
            then: None,
        };
        let still = held(&trail, &[], Some(earlier), later).unwrap();
        assert_eq!(still.reason, now_reason);
        assert_eq!(still.since, since, "when it was first held stays");
        assert_eq!(still.found, found);
        assert_eq!(still.until, None);
    }

    /// An explorer that cannot answer now does not undo what it said before.
    #[tokio::test]
    async fn an_explorer_error_keeps_a_confirmed_transaction_confirmed() {
        let fixture = fixture(Router::new(), false, false).await;
        let known = ChainTx {
            txid: "aa".into(),
            vout: Some(0),
            fee_sat: None,
            value_sat: Some(3000),
            confirmed: true,
        };
        let mut gaps = Vec::new();
        let tx = fixture
            .tracker
            .chain_tx("aa".into(), Some(0), Some(&known), &mut gaps)
            .await;
        assert_eq!(tx, known);
        assert_eq!(gaps.len(), 1);
    }

    /// ark-swapd failing for one entry does not drop the others' swaps.
    #[tokio::test]
    async fn an_ark_swapd_error_for_one_entry_keeps_the_rest() {
        let bob_hash = "bb".repeat(32);
        let found = serde_json::json!({
            "id": Uuid::now_v7(), "escrow_address": "tark1bob", "amount_sat": 1090,
            "payment_hash": bob_hash, "state": "settled", "escrow_vtxo": "ee:0"
        });
        let router = Router::new().route(
            "/v1/swaps",
            get(
                move |axum::extract::Query(query): axum::extract::Query<
                    HashMap<String, String>,
                >| {
                    let found = found.clone();
                    async move {
                        if query.get("payment_hash").map(String::as_str)
                            == found["payment_hash"].as_str()
                        {
                            Json(found).into_response()
                        } else {
                            StatusCode::INTERNAL_SERVER_ERROR.into_response()
                        }
                    }
                },
            ),
        );
        let fixture = fixture(router, false, true).await;
        let entry = |user: &str, hash: &str| EntryTrace {
            user: user.into(),
            payment_hash: Some(hash.into()),
            paid: true,
            ..EntryTrace::default()
        };
        let entries = [entry("alice", &"aa".repeat(32)), entry("bob", &bob_hash)];
        let mut gaps = Vec::new();
        let swaps = fixture
            .tracker
            .swaps(&entries, None, false, &mut gaps)
            .await;
        assert_eq!(swaps.len(), 1);
        assert_eq!(swaps[0].escrow_address, "tark1bob");
        assert!(gaps.iter().any(|gap| gap.contains("alice")));
    }

    #[tokio::test]
    async fn payout_confirmation_uses_amount_observed_by_either_lightning_node() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use sha2::{Digest, Sha256};

        let preimage = [42u8; 32];
        let hash = hex::encode(Sha256::digest(preimage));
        for payer_visible in [true, false] {
            let paid = serde_json::json!({"result": {
                "payment_hash": hash, "payment_preimage": hex::encode(preimage),
                "status": "SUCCEEDED", "value_sat": "900", "fee_msat": "20"
            }});
            let invoice = serde_json::json!({
                "state": "SETTLED", "r_preimage": STANDARD.encode(preimage), "amt_paid_sat": "900"
            });
            let router = Router::new()
                .route(
                    "/v2/router/track/{hash}",
                    get(move || {
                        let paid = paid.clone();
                        async move {
                            if payer_visible {
                                Json(paid).into_response()
                            } else {
                                StatusCode::NOT_FOUND.into_response()
                            }
                        }
                    }),
                )
                .route(
                    "/v1/getinfo",
                    get(|| async {
                        Json(serde_json::json!({"identity_pubkey": "payee", "alias": "test node"}))
                    }),
                )
                .route(
                    "/v1/invoice/{hash}",
                    get(move || async move { Json(invoice) }),
                );
            let fixture = fixture(router, true, false).await;

            // The invoice asks for 1000, but the observed payment delivered only 900.
            let mut short = PayoutSeen {
                owed_sats: 1000,
                amount_sats: Some(1000),
                payment_hash: Some(hash.clone()),
                payee_pubkey: Some("payee".into()),
                ..PayoutSeen::default()
            };
            fixture.tracker.look_up_payout(&mut short).await;
            assert_eq!(short.amount_sats, Some(900));
            assert!(
                !short.is_confirmed(),
                "an invoice amount cannot hide a short payment"
            );

            // An amountless invoice can still be proven paid from the node's receipt.
            let mut amountless = PayoutSeen {
                owed_sats: 900,
                amount_sats: None,
                preimage: None,
                ..short
            };
            fixture.tracker.look_up_payout(&mut amountless).await;
            assert_eq!(amountless.amount_sats, Some(900));
            assert!(amountless.is_confirmed());
        }
    }

    /// A payee's node is read with a macaroon that may only read invoices, so it cannot say
    /// who it is. Its configured key names it, and a payout it settled is confirmed on its side.
    #[tokio::test]
    async fn a_payee_node_that_only_reads_invoices_confirms_payouts() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use sha2::{Digest, Sha256};

        let preimage = [42u8; 32];
        let hash = hex::encode(Sha256::digest(preimage));
        let invoice = serde_json::json!({
            "state": "SETTLED", "r_preimage": STANDARD.encode(preimage), "amt_paid_sat": "900"
        });
        let router = Router::new()
            .route("/v1/getinfo", get(|| async { StatusCode::FORBIDDEN }))
            .route(
                "/v1/invoice/{hash}",
                get(move || async move { Json(invoice) }),
            );
        let mut fixture = fixture(router, false, false).await;
        let macaroon = fixture._data.path().join("invoices-read.macaroon");
        std::fs::write(&macaroon, [0u8]).unwrap();
        let payee = Lnd::new(&LndConfig {
            rest_url: fixture.url.clone(),
            macaroon_file: macaroon,
            tls_cert_file: None,
            fee_limit_sats: 100,
            payment_timeout_secs: 1,
        })
        .unwrap();
        let inner = Arc::get_mut(&mut fixture.tracker.inner).unwrap();
        inner.payee_pubkey = Some("payee".into());
        inner.payee_node = Some(Node::known_as(payee, Some("payee".into())));

        let mut payout = PayoutSeen {
            owed_sats: 900,
            payment_hash: Some(hash),
            payee_pubkey: Some("payee".into()),
            ..PayoutSeen::default()
        };
        payout.payee = fixture.tracker.payee_check_of(&payout).await;
        assert_eq!(payout.payee, PayeeCheck::Matches);
        fixture.tracker.look_up_payout(&mut payout).await;
        assert_eq!(payout.payee, PayeeCheck::SettledOnPayee);
        assert_eq!(payout.amount_sats, Some(900));
        assert_eq!(payout.payee_alias.as_deref(), Some("payee"));
        assert!(payout.is_confirmed());
    }

    /// With a payee configured, a payout whose invoice pays another node is caught.
    #[tokio::test]
    async fn a_payout_to_a_node_other_than_the_payee_is_caught() {
        let mut fixture = fixture(Router::new(), false, false).await;
        Arc::get_mut(&mut fixture.tracker.inner)
            .unwrap()
            .payee_pubkey = Some("freya".into());
        let payout = |payee: &str| PayoutSeen {
            owed_sats: 1000,
            payee_pubkey: Some(payee.into()),
            ..PayoutSeen::default()
        };
        assert_eq!(
            fixture.tracker.payee_check_of(&payout("freya")).await,
            PayeeCheck::Matches
        );
        assert_eq!(
            fixture.tracker.payee_check_of(&payout("mallory")).await,
            PayeeCheck::OtherNode
        );
    }

    fn step(name: &str, details: serde_json::Value) -> TestStep {
        TestStep {
            id: Uuid::now_v7().to_string(),
            run_id: "r".into(),
            step_name: name.into(),
            status: "passed".into(),
            started_at: String::new(),
            completed_at: None,
            duration_ms: Some(1),
            details_json: Some(details.to_string()),
            error_message: None,
        }
    }

    /// Only entry steps carry entries; a refund step's details must not read as one.
    #[test]
    fn entries_are_read_from_the_entry_steps() {
        let steps = [
            step(
                "create_competition",
                serde_json::json!({ "competition_id": Uuid::now_v7() }),
            ),
            step(
                "user_alice_enter",
                serde_json::json!({ "user": "alice", "nostr_pubkey": "00", "paid": true }),
            ),
            step(
                "refund_alice",
                serde_json::json!({ "paid_sats": 1000, "ark_txid": null }),
            ),
        ];
        let entries = entries_of(&steps);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].user, "alice");
    }

    #[test]
    fn a_long_competition_gets_grace_after_its_terms_and_unverified_is_followed() {
        let now = time::macros::datetime!(2026-10-01 00:00:00 UTC);
        let competition: CompetitionResponse = serde_json::from_value(serde_json::json!({
            "id": Uuid::now_v7(), "created_at": "2026-10-01T00:00:00Z",
            "event_submission": {"end_observation_date": "2026-10-03T00:00:00Z",
                                 "signing_date": "2026-10-03T01:00:00Z"},
            "event_announcement": {"expiry": (now + time::Duration::hours(52)).unix_timestamp()}
        }))
        .unwrap();
        let run = TestRun {
            id: "r".into(),
            scenario: "full_lifecycle".into(),
            status: "passed".into(),
            started_at: "2026-10-01T00:00:00Z".into(),
            completed_at: None,
            error_message: None,
            config_json: None,
            competition_id: None,
            money: None,
        };
        assert_eq!(
            settlement_deadline(&run, Some(&competition), &[], None, &TrailConfig::default()),
            Some(now + time::Duration::hours(60))
        );
        assert!(!Money::Unverified {
            reason: "node unavailable".into()
        }
        .is_final());
    }

    /// Competitions that never ran and hold escrows are found, with the entry fees not
    /// returned; ones that ran, were refunded, or may still run are not.
    #[test]
    fn competitions_that_never_ran_with_unrefunded_escrows_are_found() {
        use time::macros::datetime;
        let now = datetime!(2026-09-29 21:00:00 UTC);
        let competition = |state: &str, milestones: serde_json::Value, refunds| {
            serde_json::from_value::<OperatorCompetition>(serde_json::json!({
                "id": Uuid::now_v7(),
                "state": state,
                "event_submission": {
                    "entry_fee": 1000,
                    "start_observation_date": "2026-09-28T21:00:00Z",
                },
                "total_paid_entries": 5,
                "milestones": milestones,
                "refunds": refunds,
            }))
            .unwrap()
        };
        let cancelled = competition(
            "cancelled",
            serde_json::json!([{ "name": "cancelled", "at": "2026-09-28T21:26:00Z" }]),
            serde_json::json!({ "escrowed": 5, "refunded": 1, "opens_at": "2026-09-29T21:26:00Z" }),
        );
        let unfilled = competition(
            "created",
            serde_json::json!([]),
            serde_json::json!({ "escrowed": 2, "refunded": 0 }),
        );
        let refunded = competition(
            "cancelled",
            serde_json::json!([{ "name": "cancelled", "at": "2026-09-28T20:00:00Z" }]),
            serde_json::json!({ "escrowed": 3, "refunded": 3 }),
        );
        let ran = competition(
            "failed",
            serde_json::json!([
                { "name": "funding_confirmed", "at": "2026-09-28T20:00:00Z" },
                { "name": "failed", "at": "2026-09-28T22:00:00Z" },
            ]),
            serde_json::json!({ "escrowed": 3, "refunded": 0 }),
        );
        let live = competition(
            "escrow_funds_confirmed",
            serde_json::json!([]),
            serde_json::json!({ "escrowed": 3, "refunded": 0 }),
        );
        let nothing_paid = competition("cancelled", serde_json::json!([]), serde_json::Value::Null);

        let found = unrefunded(
            &[
                refunded,
                cancelled.clone(),
                ran,
                live,
                nothing_paid,
                unfilled.clone(),
            ],
            now,
        );
        let ids: Vec<Uuid> = found.iter().map(|found| found.competition_id).collect();
        assert_eq!(ids, [unfilled.id, cancelled.id], "oldest stop first");
        assert_eq!(found[0].stopped, datetime!(2026-09-28 21:00:00 UTC));
        assert_eq!(found[0].opens_at, None);
        assert_eq!(found[1].unrefunded, 4);
        assert_eq!(found[1].sats, Some(4000));
        assert_eq!(found[1].opens_at, Some(datetime!(2026-09-29 21:26:00 UTC)));

        // Before its window opens, a competition waiting for entries may still run.
        assert!(unrefunded(&[unfilled], datetime!(2026-09-28 20:00:00 UTC)).is_empty());
    }

    #[test]
    fn a_run_is_refreshed_often_only_for_two_minutes_after_its_competition_moves() {
        let fast = Duration::from_secs(20);
        let slow = Duration::from_secs(300);
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        assert!(is_due(None, "paid", fast, slow, start));

        let moved = Seen {
            fingerprint: "paid".into(),
            refreshed: start,
            changed: Some(start),
        };
        assert!(!is_due(Some(&moved), "paid", fast, slow, at(19)));
        assert!(is_due(Some(&moved), "paid", fast, slow, at(20)));

        let settled = Seen {
            refreshed: at(120),
            ..moved.clone()
        };
        assert!(
            !is_due(Some(&settled), "paid", fast, slow, at(140)),
            "two minutes on, it slows down"
        );
        assert!(!is_due(Some(&settled), "paid", fast, slow, at(419)));
        assert!(is_due(Some(&settled), "paid", fast, slow, at(420)));
        assert!(
            is_due(Some(&settled), "kicked off", fast, slow, at(121)),
            "a move is refreshed at once"
        );

        let first_seen = Seen {
            changed: None,
            ..moved
        };
        assert!(
            !is_due(Some(&first_seen), "paid", fast, slow, at(20)),
            "a run first seen, as when synth starts, is refreshed slowly"
        );
    }

    #[tokio::test]
    async fn a_move_starts_the_fast_cadence_and_a_first_look_does_not() {
        let fixture = fixture(Router::new(), false, false).await;
        let start = Instant::now();
        let tracker = &fixture.tracker;
        let seen = |run: &str| {
            tracker
                .inner
                .seen
                .lock()
                .unwrap()
                .get(run)
                .cloned()
                .unwrap()
        };
        tracker.saw("run", "paid".into(), start);
        assert_eq!(seen("run").changed, None);
        tracker.saw("run", "paid".into(), start + Duration::from_secs(300));
        assert_eq!(seen("run").changed, None);
        let kickoff = start + Duration::from_secs(600);
        tracker.saw("run", "kicked off".into(), kickoff);
        assert_eq!(seen("run").changed, Some(kickoff));
        tracker.saw(
            "run",
            "kicked off".into(),
            kickoff + Duration::from_secs(20),
        );
        assert_eq!(seen("run").changed, Some(kickoff));
    }

    /// An Arkade indexer that knows every outpoint it is asked about, spent when its txid starts
    /// with `a1`, and keeps the outpoints of each request.
    fn indexer(asked: Arc<Mutex<Vec<Vec<String>>>>) -> Router {
        Router::new().route(
            "/v1/indexer/vtxos",
            get(
                move |axum::extract::RawQuery(query): axum::extract::RawQuery| {
                    let asked = asked.clone();
                    async move {
                        let outpoints: Vec<String> = query
                            .unwrap_or_default()
                            .split('&')
                            .filter_map(|pair| pair.strip_prefix("outpoints="))
                            .map(|outpoint| outpoint.replace("%3A", ":"))
                            .collect();
                        asked.lock().unwrap().push(outpoints.clone());
                        let vtxos: Vec<serde_json::Value> = outpoints
                            .iter()
                            .map(|outpoint| {
                                let (txid, vout) = outpoint.split_once(':').unwrap();
                                serde_json::json!({
                                    "outpoint": { "txid": txid, "vout": vout.parse::<u32>().unwrap() },
                                    "amount": "1100",
                                    "expiresAt": "1790000000",
                                    "isSpent": txid.starts_with("a1"),
                                    "isSwept": false,
                                })
                            })
                            .collect();
                        let total = vtxos.len();
                        Json(serde_json::json!({
                            "vtxos": vtxos,
                            "page": { "current": 0, "next": total, "total": total },
                        }))
                    }
                },
            ),
        )
    }

    #[tokio::test]
    async fn the_indexer_is_asked_in_pages_of_at_most_a_hundred_outpoints() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut fixture = fixture(indexer(asked.clone()), false, false).await;
        Arc::get_mut(&mut fixture.tracker.inner)
            .unwrap()
            .config
            .arkd_url = Some(fixture.url.clone());
        let outpoints: Vec<String> = (0..150).map(|n| format!("{n:064x}:1")).collect();

        let vtxos = fixture.tracker.vtxos(outpoints.clone()).await;
        let asked = asked.lock().unwrap().clone();
        assert_eq!(
            asked.iter().map(Vec::len).collect::<Vec<_>>(),
            [100, 50],
            "never one request per outpoint"
        );
        assert_eq!(vtxos.len(), 150);
        assert!(outpoints
            .iter()
            .all(|outpoint| vtxos[outpoint].as_ref().unwrap().amount_sat == 1100));
    }

    #[tokio::test]
    async fn exhausted_shared_quota_prevents_rest_requests() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let app = indexer(asked.clone()).route(
            "/v1/indexer/permit",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({ "retry_after_ms": 240_000 })),
                )
            }),
        );
        let fixture = fixture(app, false, false).await;
        coordinator_ark::indexer_budget::configure(&fixture.url, &fixture.url, "test-token")
            .await
            .unwrap();
        let http = reqwest::Client::new();
        let outpoints = vec![format!("{}:0", "ab".repeat(32))];
        assert!(indexed_vtxos(&http, &fixture.url, &outpoints)
            .await
            .is_err());
        assert!(
            asked.lock().unwrap().is_empty(),
            "a denied permit must never reach the indexer"
        );
    }

    #[tokio::test]
    async fn concurrent_rest_lookups_cannot_burst_after_an_indexer_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let received = Arc::new(AtomicUsize::new(0));
        let counted = received.clone();
        let router = Router::new().route(
            "/v1/indexer/vtxos",
            get(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                async { axum::http::StatusCode::BAD_GATEWAY }
            }),
        );
        let fixture = fixture(router, false, false).await;
        let http = reqwest::Client::new();
        let outpoints = vec![format!("{}:0", "ab".repeat(32))];
        assert!(indexed_vtxos(&http, &fixture.url, &outpoints)
            .await
            .is_err());
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..100 {
            let http = http.clone();
            let url = fixture.url.clone();
            let outpoints = outpoints.clone();
            tasks.spawn(async move {
                tokio::time::timeout(
                    Duration::from_secs(1),
                    indexed_vtxos(&http, &url, &outpoints),
                )
                .await
                .is_err()
            });
        }
        while let Some(result) = tasks.join_next().await {
            assert!(result.unwrap(), "backoff must expire requests locally");
        }
        assert_eq!(received.load(Ordering::SeqCst), 1);
    }

    /// A refusal of one lookup, or a page that fails to decode, is still an answer: the next
    /// lookup waits the usual spacing, not a backoff.
    #[tokio::test]
    async fn rest_refusals_and_undecodable_pages_do_not_back_off() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let received = Arc::new(AtomicUsize::new(0));
        let counted = received.clone();
        let router = Router::new().route(
            "/v1/indexer/vtxos",
            get(move || {
                let n = counted.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        (axum::http::StatusCode::NOT_FOUND, "no such outpoint")
                    } else {
                        (axum::http::StatusCode::OK, "not json")
                    }
                }
            }),
        );
        let fixture = fixture(router, false, false).await;
        let http = reqwest::Client::new();
        let outpoints = vec![format!("{}:0", "ab".repeat(32))];
        for expected in 1..=3 {
            let started = std::time::Instant::now();
            assert!(indexed_vtxos(&http, &fixture.url, &outpoints)
                .await
                .is_err());
            assert_eq!(received.load(Ordering::SeqCst), expected);
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "an answer must not start a backoff"
            );
        }
    }

    /// Two runs whose competitions were cancelled hold their players' escrows. One request asks
    /// about both escrow outputs, and an output seen spent is not asked about again.
    #[tokio::test]
    async fn one_indexer_request_serves_every_due_run_and_a_spent_output_is_not_asked_again() {
        let an_hour_ago = (OffsetDateTime::now_utc() - time::Duration::hours(1))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let router =
            Router::new()
                .route(
                    "/api/v1/competitions/{id}",
                    get(move |axum::extract::Path(id): axum::extract::Path<Uuid>| {
                        let an_hour_ago = an_hour_ago.clone();
                        async move {
                            Json(serde_json::json!({
                                "id": id,
                                "created_at": "2026-09-24T01:00:00Z",
                                "event_submission": {},
                                "cancelled_at": an_hour_ago,
                            }))
                        }
                    }),
                )
                .route(
                    "/v1/swaps",
                    get(
                        |axum::extract::Query(query): axum::extract::Query<
                            HashMap<String, String>,
                        >| async move {
                            let Some(hash) = query.get("payment_hash") else {
                                return Json(serde_json::json!([])).into_response();
                            };
                            let txid = if hash.starts_with("aa") { "a1" } else { "b1" };
                            Json(serde_json::json!({
                                "id": Uuid::now_v7(), "escrow_address": "tark1escrow",
                                "amount_sat": 1100, "payment_hash": hash, "state": "settled",
                                "escrow_vtxo": format!("{}:0", txid.repeat(32)),
                            }))
                            .into_response()
                        },
                    ),
                )
                .merge(indexer(asked.clone()));
        let mut fixture = fixture(router, false, true).await;
        fixture.follow_for(3600);
        Arc::get_mut(&mut fixture.tracker.inner)
            .unwrap()
            .config
            .arkd_url = Some(fixture.url.clone());
        let entry = |user: &str, hash: &str| {
            serde_json::json!({
                "user": user, "nostr_pubkey": "00", "paid": true, "amount_sats": 1100,
                "payment_hash": hash.repeat(32)
            })
        };
        let alice = fixture.run(Uuid::now_v7(), &[entry("alice", "aa")]).await;
        fixture.run(Uuid::now_v7(), &[entry("bob", "bb")]).await;
        let spent = format!("{}:0", "a1".repeat(32));
        let unspent = format!("{}:0", "b1".repeat(32));

        fixture.tracker.tick().await.unwrap();
        assert_eq!(*asked.lock().unwrap(), [vec![spent, unspent.clone()]]);
        let trail = fixture.db().get_trail(&alice.id).await.unwrap().unwrap();
        assert!(trail.swaps[0].vtxo.as_ref().unwrap().spent);

        // Both runs are due again, as after a restart.
        fixture.tracker.inner.seen.lock().unwrap().clear();
        fixture.tracker.tick().await.unwrap();
        assert_eq!(asked.lock().unwrap()[1], [unspent]);
        let trail = fixture.db().get_trail(&alice.id).await.unwrap().unwrap();
        assert!(
            trail.swaps[0].vtxo.as_ref().unwrap().spent,
            "what was seen is kept"
        );
    }

    fn signed_test_invoice(amount_msat: u64, key_byte: u8) -> (String, String) {
        use dlctix::bitcoin::hashes::{sha256, Hash};
        use dlctix::bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
        use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[key_byte; 32]).unwrap();
        let pubkey = PublicKey::from_secret_key(&secp, &key).to_string();
        let created = OffsetDateTime::now_utc().unix_timestamp() as u64;
        let pr = InvoiceBuilder::new(Currency::Signet)
            .description("synthetic expiry refund".into())
            .payment_hash(sha256::Hash::from_byte_array([key_byte; 32]))
            .payment_secret(PaymentSecret([key_byte; 32]))
            .duration_since_epoch(Duration::from_secs(created))
            .min_final_cltv_expiry_delta(144)
            .expiry_time(Duration::from_secs(600))
            .amount_milli_satoshis(amount_msat)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
            .to_string();
        (pr, pubkey)
    }

    #[tokio::test]
    async fn expired_competition_submits_signed_invoice_fallback_and_respects_cooldown() {
        use axum::extract::Query;
        use coordinator_escrow::payout_protocol::SignedInvoiceAuthorization;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Deserialize)]
        struct SubmittedFallback {
            invoice: String,
            authorization: SignedInvoiceAuthorization,
        }

        let competition_id = Uuid::now_v7();
        let entry_id = Uuid::now_v7();
        let ticket_id = Uuid::now_v7();
        let session_id = coordinator_escrow::SessionId::new_v7();
        let player = SynthUser::new_random("alice").unwrap();
        let ephemeral = player.derive_ephemeral_key(&entry_id).unwrap();
        let expected_pubkey_bytes = hex::decode(&ephemeral.public_key).unwrap();
        let contract_digest = "ab".repeat(32);

        let lnurl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lnurl_base = format!("http://{}", lnurl_listener.local_addr().unwrap());
        let lnurl_cb = format!("{lnurl_base}/callback");
        let (expected_pr, payee_pubkey) = signed_test_invoice(5_000_000, 23);
        let cb_pr = expected_pr.clone();
        let lnurl_app = Router::new()
            .route(
                "/.well-known/lnurlp/alice",
                get(move || {
                    let lnurl_cb = lnurl_cb.clone();
                    async move {
                        Json(serde_json::json!({
                            "tag": "payRequest",
                            "callback": lnurl_cb,
                            "minSendable": 1_000,
                            "maxSendable": 100_000_000,
                        }))
                    }
                }),
            )
            .route(
                "/callback",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let cb_pr = cb_pr.clone();
                    async move {
                        assert_eq!(q.get("amount").map(String::as_str), Some("5000000"));
                        Json(serde_json::json!({ "pr": cb_pr }))
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(lnurl_listener, lnurl_app).await.unwrap() });

        let submitted = Arc::new(AtomicUsize::new(0));
        let submitted_post = submitted.clone();
        let session_id_get = session_id.clone();
        let session_id_post = session_id.clone();
        let contract_digest_get = contract_digest.clone();
        let contract_digest_post = contract_digest.clone();
        let expected_pr_post = expected_pr.clone();
        let router = Router::new().route(
            &format!(
                "/api/v1/competitions/{competition_id}/entries/{entry_id}/payout-authorization"
            ),
            get(move || {
                let session_id_get = session_id_get.clone();
                let contract_digest_get = contract_digest_get.clone();
                async move {
                    Json(serde_json::json!({
                        "keygen_session_id": session_id_get.to_string(),
                        "user_id": ticket_id,
                        "competition_id": competition_id,
                        "entry_id": entry_id,
                        "contract_digest": contract_digest_get,
                        "amount_msat": 5_000_000u64,
                        "automatic_lightning_address": "alice@lnurl.example.com",
                        "allow_invoice_fallback": true,
                        "status": "Awaiting payout",
                    }))
                }
            })
            .post(move |Json(body): Json<SubmittedFallback>| {
                let submitted_post = submitted_post.clone();
                let expected_pubkey_bytes = expected_pubkey_bytes.clone();
                let session_id_post = session_id_post.clone();
                let contract_digest_post = contract_digest_post.clone();
                let expected_pr_post = expected_pr_post.clone();
                async move {
                    assert_eq!(body.invoice, expected_pr_post);
                    let now = OffsetDateTime::now_utc().unix_timestamp() as u64;
                    let expected = InvoiceAuthorizationContext {
                        keygen_session_id: session_id_post,
                        user_id: coordinator_escrow::UserId::from(ticket_id),
                        claim_id: body.authorization.context.claim_id,
                        competition_id,
                        entry_id,
                        contract_digest: contract_digest_post,
                        invoice_digest: coordinator_escrow::payout::invoice_digest(&body.invoice),
                        amount_msat: 5_000_000,
                        expires_at: body.authorization.context.expires_at,
                    };
                    body.authorization
                        .verify(&expected_pubkey_bytes, &expected, now)
                        .expect("valid signed invoice authorization");
                    submitted_post.fetch_add(1, Ordering::SeqCst);
                    Json(expected.claim_id)
                }
            }),
        );
        let mut f = fixture(router, false, false).await;
        {
            let inner = Arc::get_mut(&mut f.tracker.inner).unwrap();
            inner.lnurl_base_override = Some(lnurl_base);
            inner.payee_pubkey = Some(payee_pubkey);
        }

        // First call submits a valid, coordinator-verifiable fallback invoice claim.
        f.tracker
            .maybe_claim_expired_refund(
                competition_id,
                entry_id,
                &player,
                &ephemeral.public_key,
                Some("alice@lnurl.example.com"),
            )
            .await;
        assert_eq!(submitted.load(Ordering::SeqCst), 1);

        // Immediate second call is suppressed by the per-entry cooldown.
        f.tracker
            .maybe_claim_expired_refund(
                competition_id,
                entry_id,
                &player,
                &ephemeral.public_key,
                Some("alice@lnurl.example.com"),
            )
            .await;
        assert_eq!(submitted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn expired_claim_skips_when_already_queued_or_key_or_payee_mismatches() {
        use axum::extract::Query;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let competition_id = Uuid::now_v7();
        let queued_entry = Uuid::now_v7();
        let bad_key_entry = Uuid::now_v7();
        let bad_payee_entry = Uuid::now_v7();
        let player = SynthUser::new_random("bob").unwrap();
        let bad_payee_ephemeral = player.derive_ephemeral_key(&bad_payee_entry).unwrap();

        let lnurl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lnurl_base = format!("http://{}", lnurl_listener.local_addr().unwrap());
        let lnurl_cb = format!("{lnurl_base}/callback");
        let (wrong_payee_pr, _) = signed_test_invoice(5_000_000, 41);
        let (_, expected_payee) = signed_test_invoice(5_000_000, 42);
        let lnurl_app = Router::new()
            .route(
                "/.well-known/lnurlp/bob",
                get(move || {
                    let lnurl_cb = lnurl_cb.clone();
                    async move {
                        Json(serde_json::json!({
                            "tag": "payRequest",
                            "callback": lnurl_cb,
                            "minSendable": 1_000,
                            "maxSendable": 100_000_000,
                        }))
                    }
                }),
            )
            .route(
                "/callback",
                get(move |Query(_): Query<HashMap<String, String>>| {
                    let wrong_payee_pr = wrong_payee_pr.clone();
                    async move { Json(serde_json::json!({ "pr": wrong_payee_pr })) }
                }),
            );
        tokio::spawn(async move { axum::serve(lnurl_listener, lnurl_app).await.unwrap() });

        let submitted = Arc::new(AtomicUsize::new(0));
        let submitted_post = submitted.clone();
        let make_info = move |entry_id: Uuid, status: &'static str| {
            Json(serde_json::json!({
                "keygen_session_id": coordinator_escrow::SessionId::new_v7().to_string(),
                "user_id": Uuid::now_v7(),
                "competition_id": competition_id,
                "entry_id": entry_id,
                "contract_digest": "cd".repeat(32),
                "amount_msat": 5_000_000u64,
                "automatic_lightning_address": "bob@lnurl.example.com",
                "allow_invoice_fallback": true,
                "status": status,
            }))
        };
        let router = Router::new()
            .route(
                &format!("/api/v1/competitions/{competition_id}/entries/{queued_entry}/payout-authorization"),
                get(move || async move { make_info(queued_entry, "Queued automatically") })
                    .post({
                        let s = submitted_post.clone();
                        move || {
                            let s = s.clone();
                            async move {
                                s.fetch_add(1, Ordering::SeqCst);
                                Json(Uuid::now_v7())
                            }
                        }
                    }),
            )
            .route(
                &format!("/api/v1/competitions/{competition_id}/entries/{bad_key_entry}/payout-authorization"),
                get(move || async move { make_info(bad_key_entry, "Awaiting payout") })
                    .post({
                        let s = submitted_post.clone();
                        move || {
                            let s = s.clone();
                            async move {
                                s.fetch_add(1, Ordering::SeqCst);
                                Json(Uuid::now_v7())
                            }
                        }
                    }),
            )
            .route(
                &format!("/api/v1/competitions/{competition_id}/entries/{bad_payee_entry}/payout-authorization"),
                get(move || async move { make_info(bad_payee_entry, "Awaiting payout") })
                    .post(move || {
                        let s = submitted_post.clone();
                        async move {
                            s.fetch_add(1, Ordering::SeqCst);
                            Json(Uuid::now_v7())
                        }
                    }),
            );
        let mut f = fixture(router, false, false).await;
        {
            let inner = Arc::get_mut(&mut f.tracker.inner).unwrap();
            inner.lnurl_base_override = Some(lnurl_base);
            inner.payee_pubkey = Some(expected_payee);
        }

        // 1. Already queued payout job is skipped.
        let queued_key = player.derive_ephemeral_key(&queued_entry).unwrap();
        f.tracker
            .maybe_claim_expired_refund(
                competition_id,
                queued_entry,
                &player,
                &queued_key.public_key,
                Some("bob@lnurl.example.com"),
            )
            .await;

        // 2. Mismatched ephemeral pubkey refuses to sign.
        f.tracker
            .maybe_claim_expired_refund(
                competition_id,
                bad_key_entry,
                &player,
                "02deadbeef",
                Some("bob@lnurl.example.com"),
            )
            .await;

        // 3. Invoice targeting an unexpected payee pubkey refuses to sign.
        f.tracker
            .maybe_claim_expired_refund(
                competition_id,
                bad_payee_entry,
                &player,
                &bad_payee_ephemeral.public_key,
                Some("bob@lnurl.example.com"),
            )
            .await;

        assert_eq!(submitted.load(Ordering::SeqCst), 0);
    }
}
