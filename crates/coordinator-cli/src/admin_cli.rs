//! `coordinator admin`: drive competitions, write off escrow refunds that can never finish,
//! release held payouts, settle owed winners and republish recovery records, from a terminal or
//! a script, through the operator listener and its bearer token. A client only; everything it
//! does, the operator listener's HTTP API does.

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use std::{
    fmt::Write as _,
    io::{BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use uuid::Uuid;
use zeroize::Zeroizing;

use coordinator::{
    api::routes::{
        OperatorCompetition, RepublishRecoveryRequest, SettleOwedWinnerRequest, WriteOffRequest,
    },
    domain::{
        recovery::{RecoveryStatus, RepublishReport},
        CoordinatorFee, CreateEvent, CreateQueuedCompetition, OwedWinner, PayoutHold,
        WriteOffReport,
    },
    infra::oracle::ScoringRules,
};

#[derive(Debug, Args)]
pub struct AdminArgs {
    /// The coordinator's operator listener.
    #[arg(
        long,
        global = true,
        env = "COORDINATOR_ADMIN_URL",
        default_value = "http://127.0.0.1:9991"
    )]
    pub url: String,

    /// File holding the operator token, sent as a bearer token. The token is never taken on
    /// the command line, where the process list would show it. Leave unset only for a
    /// listener that allows unauthenticated development access.
    #[arg(long, global = true, env = "COORDINATOR_ADMIN_TOKEN_FILE")]
    pub token_file: Option<PathBuf>,

    /// Print JSON instead of a table.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: AdminCommand,
}

#[derive(Debug, Subcommand)]
pub enum AdminCommand {
    /// List, show, create and cancel competitions.
    Competitions {
        #[command(subcommand)]
        action: CompetitionCommand,
    },
    /// Write off escrow refunds that can never finish, such as a paid ticket's whose player
    /// never sent a registration. Cleanup stops trying them and the pages stop counting them as
    /// owed; the escrow itself is not touched.
    WriteOffRefund(WriteOffArgs),
    /// Lightning payouts held after a restore, because LND made a payment the database does
    /// not know for an amount the entry could be owed.
    PayoutHolds {
        #[command(subcommand)]
        action: PayoutHoldCommand,
    },
    /// Winners owed because their Lightning payout window closed unpaid. The coordinator sweeps
    /// a winner's split output to its own key only once approved here, and the winner stays owed
    /// until their payment is recorded here.
    OwedWinners {
        #[command(subcommand)]
        action: OwedWinnerCommand,
    },
    /// Players' recovery records on the Nostr relays: what each relay lacks, and republishing
    /// them to a relay added to `[recovery].relays`, which gets no backfill otherwise.
    Recovery {
        #[command(subcommand)]
        action: RecoveryCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum RecoveryCommand {
    /// Each relay with the live records it has not taken, what waits to be published, and the
    /// records by kind.
    Status,
    /// Offer every live record again to the relays given, each one of `[recovery].relays`, or
    /// to every relay. They go out a few every few seconds; `status` shows what is left.
    /// Records whose money settled and that were deleted are not sent again.
    Republish {
        /// A relay to republish to; give it again for more. None means every relay.
        #[arg(long = "relay")]
        relays: Vec<String>,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum OwedWinnerCommand {
    /// List the winners still owed; with --all, those paid or who claimed on chain too.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Approve sweeping a winner's split output to the coordinator's key once its reclaim delay
    /// has passed. The winner stays owed: pay them, then record it with `settle`.
    ApproveSweep {
        entry_id: Uuid,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Record that a winner was paid, saying how (such as the payment hash). This also approves
    /// the sweep of their output.
    Settle {
        entry_id: Uuid,
        #[arg(long)]
        note: String,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum PayoutHoldCommand {
    /// List the held payouts; with --all, released ones too.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Release an entry's held payout, once LND's payment is known not to be this entry's: the
    /// coordinator then pays it as usual.
    Release {
        entry_id: Uuid,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("target").required(true).args(["ticket", "competition"])))]
pub struct WriteOffArgs {
    /// The ticket whose refund to write off. Refused unless the refund is stuck, or --force.
    #[arg(long)]
    pub ticket: Option<Uuid>,
    /// Write off every stuck refund of this competition; the others are listed and left.
    #[arg(long)]
    pub competition: Option<Uuid>,
    /// Why; kept with each write-off and shown with it.
    #[arg(long)]
    pub reason: String,
    /// Also write off refunds that are not stuck, such as one in progress.
    #[arg(long)]
    pub force: bool,
    /// Do not ask for confirmation.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub enum CompetitionCommand {
    /// List competitions, newest first.
    List {
        /// Only competitions in this state; repeat for several. `active` means any state but
        /// completed, failed and cancelled.
        #[arg(long = "state", value_name = "STATE", value_parser = parse_state_filter)]
        states: Vec<String>,
    },
    /// Show one competition: its terms, how far it has settled, the errors kept on it, and its
    /// escrow refunds.
    Show { id: Uuid },
    /// Create a competition, with the admin page's fields and defaults.
    Create(CreateArgs),
    /// Cancel a competition nobody has paid into, by deleting it, as the admin page's delete
    /// button does. The coordinator refuses once any entry is paid.
    #[command(visible_alias = "delete")]
    Cancel {
        id: Uuid,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct CreateArgs {
    /// Station codes, comma-separated (e.g. KDEN,KJFK).
    #[arg(long, value_delimiter = ',', required = true)]
    pub stations: Vec<String>,
    /// When observation starts: RFC 3339, or relative to now such as +6h, +30m or +1d.
    #[arg(long, default_value = "+6h", value_parser = parse_when)]
    pub start: OffsetDateTime,
    /// When observation ends.
    #[arg(long, default_value = "+24h", value_parser = parse_when)]
    pub end: OffsetDateTime,
    /// When signing must be done by.
    #[arg(long, default_value = "+33h", value_parser = parse_when)]
    pub signing: OffsetDateTime,
    /// Values each entry picks.
    #[arg(long, default_value_t = 1)]
    pub values_per_entry: usize,
    /// Most entries allowed.
    #[arg(long, default_value_t = 3)]
    pub max_entries: usize,
    /// Entry fee in sats.
    #[arg(long, default_value_t = 5000)]
    pub entry_fee: usize,
    /// The coordinator's fee on each entry, in percent with up to two decimals (2.5).
    #[arg(long, default_value = "5", value_parser = parse_coordinator_fee)]
    pub coordinator_fee_percentage: CoordinatorFee,
    /// How many places win.
    #[arg(long, default_value_t = 1)]
    pub places_win: usize,
    /// How many entries one player may make.
    #[arg(long, default_value_t = coordinator::domain::ONE_ENTRY_PER_PLAYER)]
    pub max_entries_per_player: u32,
    /// Blocks between the outcome and delta transactions; the coordinator's default if unset.
    #[arg(long)]
    pub locktime_delta: Option<u16>,
    /// Keep the event off the oracle's public events list.
    #[arg(long)]
    pub unlisted: bool,
    /// How picks score: `showdown` (DFS Showdown on calibrated lines, 10.0–15.0 pts with 2×
    /// Captain), `streak` (Weekly Survivor Pool, one pick a round), `lines` (calibrated Par band,
    /// 10 pts a right pick), or `fixed` (exact Par 20, Over or Under 10).
    #[arg(long, default_value = "showdown", value_parser = parse_scoring_rules)]
    pub scoring_rules: ScoringRules,
    /// Number of rounds when `--scoring-rules streak` (2–52, default 12).
    #[arg(long, default_value_t = 12)]
    pub streak_rounds: u32,
    /// Cadence between rounds in days when `--scoring-rules streak` (1–14, default 7).
    #[arg(long, default_value_t = 7)]
    pub streak_interval_days: u64,
    /// Elimination strikes when `--scoring-rules streak` (1 = 1-Strike Survivor, 2 = 2-Strike
    /// Mulligan, 0 = Streak Reset).
    #[arg(long, default_value_t = 1)]
    pub streak_strikes: u32,
    /// Make a single competition with a fixed seat count (--max-entries) instead. By default
    /// a competition queues entries without a seat count and splits them into pools when
    /// observation starts; each pool scores lines, so --max-entries and --scoring-rules apply to
    /// single competitions only. A queued competition's pools of ten or more pay --places-win
    /// places (two only in pools of at most 20); smaller pools pay one.
    #[arg(long)]
    pub single: bool,
    /// A queued competition's smallest pool.
    #[arg(long, default_value_t = coordinator::domain::DEFAULT_MIN_PLAYERS)]
    pub min_players: usize,
    /// A queued competition's largest pool.
    #[arg(long, default_value_t = coordinator_escrow::pools::MAX_POOL_PLAYERS)]
    pub max_pool_size: usize,
    /// A queued competition's entry cap; the coordinator's default if unset.
    #[arg(long)]
    pub entry_cap: Option<u32>,
    /// The competition's id; a new one if unset.
    #[arg(long)]
    pub id: Option<Uuid>,
    /// Print what would be sent, and send nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// The states a competition can be in, as the coordinator names them.
pub const STATES: &[&str] = &[
    "created",
    "entries_collected",
    "escrow_funds_confirmed",
    "event_created",
    "entries_submitted",
    "contract_created",
    "awaiting_signatures",
    "signing_complete",
    "funding_broadcasted",
    "funding_confirmed",
    "funding_settled",
    "awaiting_attestation",
    "attested",
    "expiry_broadcasted",
    "outcome_broadcasted",
    "delta_broadcasted",
    "completed",
    "failed",
    "cancelled",
    "pools_formed",
    "pools_finished",
];

const FINISHED: &[&str] = &["completed", "failed", "cancelled", "pools_finished"];

fn parse_state_filter(value: &str) -> Result<String, String> {
    let value = value.trim().to_ascii_lowercase().replace('-', "_");
    if value == "active" || STATES.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err(format!("expected active or one of: {}", STATES.join(", ")))
    }
}

/// Whether `state` passes the `--state` filters; no filters pass everything.
pub fn state_matches(filters: &[String], state: &str) -> bool {
    filters.is_empty()
        || filters
            .iter()
            .any(|filter| filter == state || (filter == "active" && !FINISHED.contains(&state)))
}

/// An RFC 3339 time, or one relative to now: `+90s`, `+30m`, `+6h`, `+2d`.
pub fn parse_when(value: &str) -> Result<OffsetDateTime, String> {
    parse_when_at(value, OffsetDateTime::now_utc())
}

fn parse_when_at(value: &str, now: OffsetDateTime) -> Result<OffsetDateTime, String> {
    if let Some(relative) = value.strip_prefix('+') {
        let split = relative
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(relative.len());
        let (amount, unit) = relative.split_at(split);
        let amount: i64 = amount
            .parse()
            .map_err(|_| format!("{value}: expected a number after +"))?;
        let seconds = match unit {
            "s" => 1,
            "m" => 60,
            "h" => 3600,
            "d" => 86_400,
            _ => return Err(format!("{value}: the unit must be s, m, h or d")),
        };
        return Ok(now + time::Duration::seconds(amount * seconds));
    }
    OffsetDateTime::parse(value, &Rfc3339)
        .map(|at| at.to_offset(time::UtcOffset::UTC))
        .map_err(|e| format!("{value}: expected RFC 3339 or +<n>[smhd]: {e}"))
}

impl CreateArgs {
    /// The request the operator listener's create endpoint takes.
    pub fn to_event(&self) -> Result<CreateEvent> {
        let locations: Vec<String> = self
            .stations
            .iter()
            .map(|station| station.trim().to_ascii_uppercase())
            .filter(|station| !station.is_empty())
            .collect();
        if locations.is_empty() {
            bail!("give at least one station");
        }
        let total_competition_pool = self
            .entry_fee
            .checked_mul(self.max_entries)
            .ok_or_else(|| anyhow!("the pool (entry fee x max entries) is too large"))?;
        let (end_observation_date, signing_date, number_of_values_per_entry, streak) =
            if self.scoring_rules.is_streak() {
                let round_interval_secs = self.streak_interval_days.saturating_mul(86_400);
                let season_secs = i64::from(self.streak_rounds)
                    .saturating_mul(i64::try_from(round_interval_secs).unwrap_or(i64::MAX));
                let end = self.start + time::Duration::seconds(season_secs);
                let signing = end + time::Duration::hours(3);
                (
                    end,
                    signing,
                    1usize,
                    Some(coordinator::infra::oracle::StreakConfig {
                        total_rounds: self.streak_rounds,
                        round_interval_secs,
                        observation_window_secs: 86_400,
                        strikes_allowed: self.streak_strikes,
                        pick_mode: coordinator::infra::oracle::StreakPickMode::AvoidTail,
                    }),
                )
            } else {
                (self.end, self.signing, self.values_per_entry, None)
            };
        Ok(CreateEvent {
            id: self.id.unwrap_or_else(Uuid::now_v7),
            signing_date,
            start_observation_date: self.start,
            end_observation_date,
            locations,
            number_of_values_per_entry,
            number_of_places_win: self.places_win,
            total_allowed_entries: self.max_entries,
            entry_fee: self.entry_fee,
            coordinator_fee: self.coordinator_fee_percentage,
            total_competition_pool,
            relative_locktime_block_delta: self.locktime_delta,
            unlisted: self.unlisted,
            scoring_rules: Some(self.scoring_rules),
            scoring_fields: None,
            max_entries_per_player: self.max_entries_per_player,
            contract_options: None,
            streak,
        })
    }
}

impl CreateArgs {
    /// The request the operator listener's queued create endpoint takes.
    pub fn to_queued(&self) -> Result<CreateQueuedCompetition> {
        let event = self.to_event()?;
        Ok(CreateQueuedCompetition {
            id: event.id,
            signing_date: event.signing_date,
            start_observation_date: event.start_observation_date,
            end_observation_date: event.end_observation_date,
            locations: event.locations,
            number_of_values_per_entry: event.number_of_values_per_entry,
            entry_fee: event.entry_fee,
            coordinator_fee: event.coordinator_fee,
            relative_locktime_block_delta: event.relative_locktime_block_delta,
            min_players: self.min_players,
            max_pool_size: self.max_pool_size,
            max_entries: self.entry_cap,
            max_entries_per_player: self.max_entries_per_player,
            number_of_places_win: self.places_win,
            scoring_rules: Some(self.scoring_rules),
            scoring_fields: event.scoring_fields,
            streak: event.streak,
        })
    }
}

fn parse_scoring_rules(text: &str) -> Result<ScoringRules, String> {
    ScoringRules::parse(text)
        .ok_or_else(|| format!("{text:?} is not `showdown`, `streak`, `lines`, or `fixed`"))
}

fn parse_coordinator_fee(text: &str) -> Result<CoordinatorFee, String> {
    CoordinatorFee::parse_percent(text).map_err(|error| error.to_string())
}

/// A client of the operator listener.
pub struct AdminClient {
    http: reqwest::Client,
    url: String,
    token: Option<Zeroizing<String>>,
}

impl AdminClient {
    pub fn new(url: &str, token: Option<Zeroizing<String>>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            url: url.trim_end_matches('/').to_string(),
            token,
        })
    }

    /// A client carrying the token read from `path`, surrounding whitespace ignored.
    pub fn with_token_file(url: &str, path: Option<&Path>) -> Result<Self> {
        let token = match path {
            Some(path) => {
                let contents = Zeroizing::new(
                    std::fs::read_to_string(path)
                        .with_context(|| format!("read the token file {}", path.display()))?,
                );
                let token = contents.trim();
                if token.is_empty() {
                    bail!("the token file {} is empty", path.display());
                }
                Some(Zeroizing::new(token.to_owned()))
            }
            None => None,
        };
        Self::new(url, token)
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self.http.request(method, format!("{}{path}", self.url));
        match &self.token {
            Some(token) => request.bearer_auth(token.as_str()),
            None => request,
        }
    }

    pub async fn competitions(&self) -> Result<Vec<OperatorCompetition>> {
        let response = self
            .request(reqwest::Method::GET, "/api/v1/admin/competitions")
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    pub async fn competition(&self, id: Uuid) -> Result<OperatorCompetition> {
        let response = self
            .request(
                reqwest::Method::GET,
                &format!("/api/v1/admin/competitions/{id}"),
            )
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    /// Create a competition, returning its id.
    pub async fn create(&self, event: &CreateEvent) -> Result<Uuid> {
        self.post_create("/api/v1/competitions", event).await
    }

    /// Create a queued competition, returning its id.
    pub async fn create_queued(&self, request: &CreateQueuedCompetition) -> Result<Uuid> {
        self.post_create("/api/v1/competitions/queued", request)
            .await
    }

    async fn post_create<T: serde::Serialize>(&self, path: &str, body: &T) -> Result<Uuid> {
        #[derive(serde::Deserialize)]
        struct Created {
            id: Uuid,
        }
        let response = self
            .request(reqwest::Method::POST, path)
            .json(body)
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json::<Created>().await?.id)
    }

    /// Write off escrow refunds, returning what was written off and what was refused.
    pub async fn write_off_refunds(&self, request: &WriteOffRequest) -> Result<WriteOffReport> {
        let response = self
            .request(reqwest::Method::POST, "/api/v1/admin/refunds/write-off")
            .json(request)
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    /// The held Lightning payouts; with `all`, released ones too.
    pub async fn payout_holds(&self, all: bool) -> Result<Vec<PayoutHold>> {
        let response = self
            .request(
                reqwest::Method::GET,
                &format!("/api/v1/admin/payout-holds?all={all}"),
            )
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    /// Release the holds on an entry's Lightning payout.
    pub async fn release_payout_hold(&self, entry_id: Uuid) -> Result<()> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/api/v1/admin/payout-holds/{entry_id}/release"),
            )
            .send()
            .await
            .context("reach the operator listener")?;
        checked(response).await?;
        Ok(())
    }

    /// The owed winners; with `all`, those resolved too.
    pub async fn owed_winners(&self, all: bool) -> Result<Vec<OwedWinner>> {
        let response = self
            .request(
                reqwest::Method::GET,
                &format!("/api/v1/admin/owed-winners?all={all}"),
            )
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    /// Approve sweeping an owed winner's output.
    pub async fn approve_owed_winner_sweep(&self, entry_id: Uuid) -> Result<OwedWinner> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/api/v1/admin/owed-winners/{entry_id}/approve-sweep"),
            )
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    /// Record that an owed winner was paid.
    pub async fn settle_owed_winner(&self, entry_id: Uuid, note: &str) -> Result<OwedWinner> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/api/v1/admin/owed-winners/{entry_id}/settle"),
            )
            .json(&SettleOwedWinnerRequest {
                note: note.to_owned(),
            })
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    /// Where the recovery records stand.
    pub async fn recovery_status(&self) -> Result<RecoveryStatus> {
        let response = self
            .request(reqwest::Method::GET, "/api/v1/admin/recovery")
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    /// Offer every live recovery record again to `relays`, or to every relay.
    pub async fn republish_recovery(&self, relays: &[String]) -> Result<RepublishReport> {
        let response = self
            .request(reqwest::Method::POST, "/api/v1/admin/recovery/republish")
            .json(&RepublishRecoveryRequest {
                relays: relays.to_vec(),
            })
            .send()
            .await
            .context("reach the operator listener")?;
        Ok(checked(response).await?.json().await?)
    }

    pub async fn delete(&self, id: Uuid) -> Result<()> {
        let response = self
            .request(
                reqwest::Method::DELETE,
                &format!("/api/v1/admin/competitions/{id}"),
            )
            .send()
            .await
            .context("reach the operator listener")?;
        checked(response).await?;
        Ok(())
    }
}

/// The response, or an error saying what the coordinator said was wrong.
async fn checked(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        bail!("the operator listener rejected the token (401); check --token-file");
    }
    let body = response.text().await.unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|json| json.get("error").and_then(|e| e.as_str()).map(String::from))
        .unwrap_or(body);
    bail!("the coordinator answered {status}: {message}")
}

/// Ask on the terminal before doing `what`, unless `yes`. Without a terminal, refuse: a script
/// must say --yes.
pub fn confirm(what: &str, yes: bool) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        bail!("{what}: not confirmed; pass --yes to run without a terminal");
    }
    eprint!("{what}? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        bail!("not confirmed; nothing was done")
    }
}

/// Run `coordinator admin …`.
pub async fn run(args: AdminArgs) -> Result<()> {
    let client = AdminClient::with_token_file(&args.url, args.token_file.as_deref())?;
    let json = args.json;
    match args.command {
        AdminCommand::Competitions { action } => match action {
            CompetitionCommand::List { states } => {
                let competitions: Vec<_> = client
                    .competitions()
                    .await?
                    .into_iter()
                    .filter(|c| state_matches(&states, &c.state))
                    .collect();
                if json {
                    println!("{}", serde_json::to_string_pretty(&competitions)?);
                } else {
                    print!("{}", list_table(&competitions));
                }
            }
            CompetitionCommand::Show { id } => {
                let competition = client.competition(id).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&competition)?);
                } else {
                    print!("{}", show_text(&competition));
                }
            }
            CompetitionCommand::Create(create) => {
                let id = if !create.single {
                    let request = create.to_queued()?;
                    if create.dry_run {
                        println!("{}", serde_json::to_string_pretty(&request)?);
                        return Ok(());
                    }
                    client.create_queued(&request).await?
                } else {
                    let event = create.to_event()?;
                    if create.dry_run {
                        println!("{}", serde_json::to_string_pretty(&event)?);
                        return Ok(());
                    }
                    client.create(&event).await?
                };
                let competition = client.competition(id).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&competition)?);
                } else {
                    println!("Created competition {id}\n");
                    print!("{}", show_text(&competition));
                }
            }
            CompetitionCommand::Cancel { id, yes } => {
                let competition = client.competition(id).await?;
                if competition.total_paid_entries > 0 {
                    bail!(
                        "competition {id} has {} paid entries, so it cannot be deleted; the \
                         coordinator cancels and refunds it itself if it fails or never fills",
                        competition.total_paid_entries
                    );
                }
                confirm(
                    &format!(
                        "Delete competition {id} ({}, {} entries, none paid)",
                        competition.state, competition.total_entries
                    ),
                    yes,
                )?;
                client.delete(id).await?;
                if json {
                    println!("{}", serde_json::json!({ "deleted": id }));
                } else {
                    println!("Deleted competition {id}");
                }
            }
        },
        AdminCommand::WriteOffRefund(write_off) => {
            let what = match (write_off.ticket, write_off.competition) {
                (Some(ticket), _) => format!("Write off the escrow refund of ticket {ticket}"),
                (None, Some(competition)) => {
                    format!("Write off the stuck escrow refunds of competition {competition}")
                }
                (None, None) => bail!("give --ticket or --competition"),
            };
            let what = if write_off.force {
                format!("{what}, even if not stuck")
            } else {
                what
            };
            confirm(&what, write_off.yes)?;
            let report = client
                .write_off_refunds(&WriteOffRequest {
                    ticket_id: write_off.ticket,
                    competition_id: write_off.competition,
                    reason: write_off.reason,
                    force: write_off.force,
                })
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", write_off_text(&report));
            }
            if report.written_off.is_empty() && !report.refused.is_empty() {
                bail!("no refund was written off");
            }
        }
        AdminCommand::PayoutHolds { action } => match action {
            PayoutHoldCommand::List { all } => {
                let holds = client.payout_holds(all).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&holds)?);
                } else {
                    print!("{}", payout_holds_text(&holds));
                }
            }
            PayoutHoldCommand::Release { entry_id, yes } => {
                confirm(
                    &format!(
                        "Release the held Lightning payout of entry {entry_id}, so the \
                         coordinator pays it"
                    ),
                    yes,
                )?;
                client.release_payout_hold(entry_id).await?;
                if json {
                    println!("{}", serde_json::json!({ "released": entry_id }));
                } else {
                    println!("Released the held payout of entry {entry_id}");
                }
            }
        },
        AdminCommand::OwedWinners { action } => match action {
            OwedWinnerCommand::List { all } => {
                let owed = client.owed_winners(all).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&owed)?);
                } else {
                    print!("{}", owed_winners_text(&owed));
                }
            }
            OwedWinnerCommand::ApproveSweep { entry_id, yes } => {
                confirm(
                    &format!(
                        "Sweep the split output of owed winner entry {entry_id} to the \
                         coordinator's key once its delay has passed; the winner stays owed"
                    ),
                    yes,
                )?;
                let owed = client.approve_owed_winner_sweep(entry_id).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&owed)?);
                } else {
                    print!("{}", owed_winners_text(&[owed]));
                }
            }
            OwedWinnerCommand::Settle {
                entry_id,
                note,
                yes,
            } => {
                confirm(
                    &format!(
                        "Record that owed winner entry {entry_id} was paid ({note}), which also \
                         approves sweeping their output"
                    ),
                    yes,
                )?;
                let owed = client.settle_owed_winner(entry_id, &note).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&owed)?);
                } else {
                    print!("{}", owed_winners_text(&[owed]));
                }
            }
        },
        AdminCommand::Recovery { action } => match action {
            RecoveryCommand::Status => {
                let status = client.recovery_status().await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    print!("{}", recovery_status_text(&status));
                }
            }
            RecoveryCommand::Republish { relays, yes } => {
                let to = if relays.is_empty() {
                    String::from("every relay")
                } else {
                    relays.join(", ")
                };
                confirm(
                    &format!("Offer every live recovery record to {to} again"),
                    yes,
                )?;
                let report = client.republish_recovery(&relays).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print!("{}", republish_text(&report));
                }
            }
        },
    }
    Ok(())
}

/// Where the recovery records stand, a few lines.
pub fn recovery_status_text(status: &RecoveryStatus) -> String {
    let mut out = String::new();
    if !status.enabled {
        out.push_str("Recovery records are off ([recovery].enabled)\n");
        return out;
    }
    let _ = writeln!(
        out,
        "Recovery key {} on {}; {} events waiting to publish",
        status.coordinator_pubkey, status.network, status.outbox_depth
    );
    if status.relays.is_empty() {
        out.push_str("No relay is configured: records are kept for the recovery file only\n");
    }
    for relay in &status.relays {
        let _ = writeln!(
            out,
            "Relay {}: lacks {} live records",
            relay.url, relay.missing
        );
    }
    for kind in &status.records {
        let _ = writeln!(
            out,
            "{} records: {} live ({} settled, awaiting deletion), {} deleted",
            kind.kind, kind.live, kind.settled, kind.retired
        );
    }
    out
}

/// What a republish queued, one line.
pub fn republish_text(report: &RepublishReport) -> String {
    format!(
        "Queued {} recovery records for {}; the last goes out in about {} s\n",
        report.queued,
        report.relays.join(", "),
        report.seconds
    )
}

/// The owed winners, one line each.
pub fn owed_winners_text(owed: &[OwedWinner]) -> String {
    let mut out = String::new();
    if owed.is_empty() {
        out.push_str("No winner is owed\n");
    }
    for winner in owed {
        let payment = match (&winner.settled_at, &winner.claimed_on_chain_at) {
            (Some(at), _) => format!(
                "paid, recorded {at}: {}",
                winner.settled_note.as_deref().unwrap_or("-")
            ),
            (None, Some(_)) => "claimed on chain".to_string(),
            (None, None) => "still owed".to_string(),
        };
        let _ = writeln!(
            out,
            "Entry {} (competition {}): {} sats, owed since {}; {}; {}",
            winner.entry_id,
            winner.competition_id,
            winner.amount_sats,
            winner.owed_since,
            winner.output_status(),
            payment
        );
    }
    out
}

/// The held payouts, one line each.
pub fn payout_holds_text(holds: &[PayoutHold]) -> String {
    let mut out = String::new();
    if holds.is_empty() {
        out.push_str("No Lightning payout is held\n");
    }
    for hold in holds {
        let _ = writeln!(
            out,
            "Entry {}: {} sats, payment {}, held {}{}: {}",
            hold.entry_id,
            hold.amount_sats,
            hold.payment_hash,
            hold.held_at,
            hold.released_at
                .as_deref()
                .map(|at| format!(", released {at}"))
                .unwrap_or_default(),
            hold.reason
        );
    }
    out
}

/// What a write-off did, one line per ticket.
pub fn write_off_text(report: &WriteOffReport) -> String {
    let mut out = String::new();
    if report.written_off.is_empty() && report.refused.is_empty() {
        out.push_str("No escrow refunds are waiting\n");
    }
    for written in &report.written_off {
        let _ = writeln!(
            out,
            "Wrote off the refund of ticket {} (competition {}): escrow {} holds {} sats; {}",
            written.ticket_id,
            written.competition_id,
            written.vtxo_outpoint.as_deref().unwrap_or("-"),
            written.vtxo_sats.unwrap_or_default(),
            written.reason
        );
    }
    for refused in &report.refused {
        let _ = writeln!(
            out,
            "Left the refund of ticket {}: {}",
            refused.ticket_id, refused.why
        );
    }
    out
}

fn when(at: OffsetDateTime) -> String {
    let format = time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]Z");
    at.format(&format).unwrap_or_else(|_| at.to_string())
}

fn refunds(competition: &OperatorCompetition) -> String {
    match competition.refunds {
        Some(progress) => format!("{}/{}", progress.refunded, progress.escrowed),
        None => "-".to_string(),
    }
}

/// The competitions as a table, one per line.
pub fn list_table(competitions: &[OperatorCompetition]) -> String {
    let mut out = String::new();
    if competitions.is_empty() {
        out.push_str("No competitions\n");
        return out;
    }
    let _ = writeln!(
        out,
        "{:<36}  {:<22}  {:>9}  {:>7}  {:<17}  {:<17}  {:>7}  {:>6}",
        "ID", "STATE", "PAID/MAX", "FEE", "START", "END", "REFUNDS", "ERRORS"
    );
    for c in competitions {
        let _ = writeln!(
            out,
            "{:<36}  {:<22}  {:>9}  {:>7}  {:<17}  {:<17}  {:>7}  {:>6}",
            c.id,
            c.state,
            format!(
                "{}/{}",
                c.total_paid_entries, c.event_submission.total_allowed_entries
            ),
            c.event_submission.entry_fee,
            when(c.event_submission.start_observation_date),
            when(c.event_submission.end_observation_date),
            refunds(c),
            c.errors.len(),
        );
    }
    out
}

/// How many of a competition's kept errors `show` prints.
const SHOWN_ERRORS: usize = 5;

/// One competition, as labelled lines.
pub fn show_text(c: &OperatorCompetition) -> String {
    let terms = &c.event_submission;
    let mut out = String::new();
    let _ = writeln!(out, "Competition   {}", c.id);
    let _ = writeln!(out, "State         {}", c.state);
    let _ = writeln!(out, "Stations      {}", terms.locations.join(", "));
    let _ = writeln!(
        out,
        "Observation   {} to {}",
        when(terms.start_observation_date),
        when(terms.end_observation_date)
    );
    let _ = writeln!(out, "Signing by    {}", when(terms.signing_date));
    if let Some(queue) = &c.queue {
        let _ = writeln!(
            out,
            "Queue         {} entered of at most {}; pools of {} to {} players",
            queue.entries,
            queue.max_entries,
            queue.pool_rules.min_players(),
            queue.pool_rules.max_players()
        );
        for pool in &queue.pools {
            let _ = writeln!(
                out,
                "Pool {:<8} {} ({} players)",
                pool.pool_index, pool.competition_id, pool.players
            );
        }
    } else {
        let _ = writeln!(
            out,
            "Entries       {} of {} ({} paid, {} paid out)",
            c.total_entries,
            terms.total_allowed_entries,
            c.total_paid_entries,
            c.total_paid_out_entries
        );
    }
    if let Some(parent) = c.parent_id {
        let _ = writeln!(out, "Queued in     {parent}");
    }
    let _ = writeln!(
        out,
        "Entry fee     {} sats; pool {} sats; coordinator fee {}; {} place(s) win",
        terms.entry_fee,
        terms.total_competition_pool,
        terms.coordinator_fee,
        terms.number_of_places_win
    );
    let _ = writeln!(
        out,
        "Listed        {}",
        if terms.unlisted { "no" } else { "yes" }
    );
    let _ = writeln!(out, "Scoring       {}", terms.scoring_rules().as_str());
    let refunds = match c.refunds {
        Some(p) if p.written_off > 0 => format!(
            "{} of {} escrows refunded; {} outstanding; {} written off",
            p.refunded,
            p.escrowed,
            p.escrowed - p.refunded,
            p.written_off
        ),
        Some(p) if p.refunded >= p.escrowed => format!("all {} escrows refunded", p.escrowed),
        Some(p) => format!(
            "{} of {} escrows refunded; {} outstanding",
            p.refunded,
            p.escrowed,
            p.escrowed - p.refunded
        ),
        None => "no funded escrows to refund".to_string(),
    };
    let _ = writeln!(out, "Refunds       {refunds}");
    for written in &c.refund_write_offs {
        let _ = writeln!(
            out,
            "  written off {}  ticket {}  {} sats  {}",
            when(written.written_off_at),
            written.ticket_id,
            written.vtxo_sats.unwrap_or_default(),
            written.reason
        );
    }
    let _ = writeln!(out, "\nSettlement");
    for milestone in &c.milestones {
        let _ = writeln!(out, "  {:<26}  {}", milestone.name, when(milestone.at));
    }
    if c.errors.is_empty() {
        let _ = writeln!(out, "\nErrors        none");
    } else {
        let shown = c.errors.len().min(SHOWN_ERRORS);
        let _ = writeln!(out, "\nErrors (last {shown} of {})", c.errors.len());
        for error in &c.errors[c.errors.len() - shown..] {
            let _ = writeln!(out, "  {error}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Command};
    use clap::Parser;

    fn parse(args: &[&str]) -> AdminArgs {
        let mut argv = vec!["coordinator", "admin"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv).unwrap().command {
            Some(Command::Admin(admin)) => admin,
            other => panic!("expected the admin command, got {other:?}"),
        }
    }

    #[test]
    fn the_server_still_starts_without_a_command() {
        let cli = Cli::try_parse_from(["coordinator", "--config", "Settings.toml"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.config.as_deref(), Some("Settings.toml"));
    }

    #[test]
    fn global_flags_go_anywhere_and_states_are_checked() {
        let args = parse(&[
            "competitions",
            "list",
            "--state",
            "awaiting-attestation",
            "--state",
            "active",
            "--json",
            "--url",
            "http://operator.example:9991",
            "--token-file",
            "/run/secrets/token",
        ]);
        assert!(args.json);
        assert_eq!(args.url, "http://operator.example:9991");
        assert_eq!(
            args.token_file.unwrap(),
            PathBuf::from("/run/secrets/token")
        );
        match args.command {
            AdminCommand::Competitions {
                action: CompetitionCommand::List { states },
            } => assert_eq!(states, ["awaiting_attestation", "active"]),
            other => panic!("{other:?}"),
        }
        let unknown = Cli::try_parse_from([
            "coordinator",
            "admin",
            "competitions",
            "list",
            "--state",
            "sideways",
        ]);
        assert!(unknown.is_err());
    }

    #[test]
    fn the_token_is_never_a_command_line_value() {
        for flag in ["--token", "--admin-token", "--bearer"] {
            let parsed = Cli::try_parse_from([
                "coordinator",
                "admin",
                flag,
                "secret",
                "competitions",
                "list",
            ]);
            assert!(parsed.is_err(), "{flag} was accepted");
        }
    }

    #[test]
    fn cancel_needs_an_id_and_takes_yes() {
        let args = parse(&["competitions", "delete", &Uuid::nil().to_string(), "--yes"]);
        match args.command {
            AdminCommand::Competitions {
                action: CompetitionCommand::Cancel { id, yes },
            } => {
                assert_eq!(id, Uuid::nil());
                assert!(yes);
            }
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["coordinator", "admin", "competitions", "cancel"]).is_err());
    }

    #[test]
    fn write_off_refund_needs_a_ticket_or_a_competition_and_a_reason() {
        let id = Uuid::nil().to_string();
        let args = parse(&[
            "write-off-refund",
            "--ticket",
            &id,
            "--reason",
            "never registered",
        ]);
        match args.command {
            AdminCommand::WriteOffRefund(write_off) => {
                assert_eq!(write_off.ticket, Some(Uuid::nil()));
                assert_eq!(write_off.competition, None);
                assert_eq!(write_off.reason, "never registered");
                assert!(!write_off.force && !write_off.yes);
            }
            other => panic!("{other:?}"),
        }
        let args = parse(&[
            "write-off-refund",
            "--competition",
            &id,
            "--reason",
            "r",
            "--force",
            "--yes",
        ]);
        match args.command {
            AdminCommand::WriteOffRefund(write_off) => {
                assert_eq!(write_off.competition, Some(Uuid::nil()));
                assert!(write_off.force && write_off.yes);
            }
            other => panic!("{other:?}"),
        }
        for bad in [
            vec!["write-off-refund", "--reason", "r"],
            vec!["write-off-refund", "--ticket", &id],
            vec![
                "write-off-refund",
                "--ticket",
                &id,
                "--competition",
                &id,
                "--reason",
                "r",
            ],
        ] {
            let mut argv = vec!["coordinator", "admin"];
            argv.extend(bad.iter().copied());
            assert!(Cli::try_parse_from(&argv).is_err(), "{bad:?}");
        }
    }

    /// The operator sees each written-off refund with its reason, beside the refund count.
    #[test]
    fn show_lists_written_off_refunds_with_their_reasons() {
        let now = OffsetDateTime::parse("2026-09-24T12:00:00Z", &Rfc3339).unwrap();
        let args = parse(&["competitions", "create", "--stations", "KDEN", "--single"]);
        let AdminCommand::Competitions {
            action: CompetitionCommand::Create(create),
        } = args.command
        else {
            panic!("expected create");
        };
        let competition = coordinator::domain::Competition::new(&create.to_event().unwrap());
        let write_off = coordinator::domain::RefundWriteOff {
            ticket_id: Uuid::nil(),
            competition_id: competition.id,
            vtxo_outpoint: Some(format!("{}:0", "ab".repeat(32))),
            vtxo_sats: Some(5_500),
            reason: "the player never sent a registration".into(),
            refund_state: None,
            written_off_at: now,
        };
        let progress = coordinator::domain::RefundProgress {
            escrowed: 2,
            refunded: 2,
            written_off: 1,
            opens_at: None,
            ..Default::default()
        };
        let shown = OperatorCompetition::new(&competition, Some(progress), vec![write_off.clone()]);
        let text = show_text(&shown);
        assert!(
            text.contains("2 of 2 escrows refunded; 0 outstanding; 1 written off"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "written off 2026-09-24 12:00Z  ticket {}  5500 sats  the player never sent a \
                 registration",
                Uuid::nil()
            )),
            "{text}"
        );
        let json = serde_json::to_value(&shown).unwrap();
        assert_eq!(
            json["refund_write_offs"][0]["reason"],
            "the player never sent a registration"
        );

        let report = WriteOffReport {
            written_off: vec![write_off],
            refused: vec![coordinator::domain::RefusedWriteOff {
                ticket_id: competition.id,
                why: "its refund is in progress (paid); --force writes it off anyway".into(),
            }],
        };
        let text = write_off_text(&report);
        assert!(text.contains("Wrote off the refund of ticket"), "{text}");
        assert!(
            text.contains("holds 5500 sats; the player never sent"),
            "{text}"
        );
        assert!(text.contains("Left the refund of ticket"), "{text}");
    }

    #[test]
    fn create_uses_the_admin_forms_defaults() {
        let args = parse(&[
            "competitions",
            "create",
            "--stations",
            "kden, KJFK",
            "--unlisted",
        ]);
        let AdminCommand::Competitions {
            action: CompetitionCommand::Create(create),
        } = args.command
        else {
            panic!("expected create");
        };
        let event = create.to_event().unwrap();
        assert_eq!(event.locations, ["KDEN", "KJFK"]);
        assert_eq!(event.entry_fee, 5000);
        assert_eq!(event.total_allowed_entries, 3);
        assert_eq!(event.total_competition_pool, 15000);
        assert_eq!(event.coordinator_fee.basis_points(), 500);
        assert_eq!(event.number_of_values_per_entry, 1);
        assert_eq!(event.number_of_places_win, 1);
        assert!(event.unlisted);
        assert!(event.start_observation_date < event.end_observation_date);
        assert!(event.end_observation_date < event.signing_date);
        assert!(Cli::try_parse_from(["coordinator", "admin", "competitions", "create"]).is_err());
    }

    /// Competitions run with however many players enter: queued unless asked for seats.
    #[test]
    fn create_makes_a_queued_competition_unless_asked_for_a_single_one() {
        let create = |extra: &[&str]| {
            let mut argv = vec!["competitions", "create", "--stations", "KDEN"];
            argv.extend_from_slice(extra);
            let AdminCommand::Competitions {
                action: CompetitionCommand::Create(create),
            } = parse(&argv).command
            else {
                panic!("expected create");
            };
            create
        };
        let queued = create(&[]);
        assert!(!queued.single);
        let request = queued.to_queued().unwrap();
        assert_eq!(request.max_entries_per_player, 1);
        assert!(create(&["--single"]).single);
        let two = create(&["--max-entries-per-player", "2"]);
        assert_eq!(two.to_queued().unwrap().max_entries_per_player, 2);
        assert_eq!(two.to_event().unwrap().max_entries_per_player, 2);
    }

    #[test]
    fn create_takes_a_decimal_coordinator_fee() {
        let fee = |fee: &str| {
            let args = parse(&[
                "competitions",
                "create",
                "--stations",
                "KDEN",
                "--coordinator-fee-percentage",
                fee,
            ]);
            let AdminCommand::Competitions {
                action: CompetitionCommand::Create(create),
            } = args.command
            else {
                panic!("expected create");
            };
            create.to_event().unwrap().coordinator_fee.basis_points()
        };
        assert_eq!(fee("2.5"), 250);
        assert_eq!(fee("3"), 300);
        for bad in ["2.555", "101", "-1"] {
            assert!(Cli::try_parse_from([
                "coordinator",
                "admin",
                "competitions",
                "create",
                "--stations",
                "KDEN",
                "--coordinator-fee-percentage",
                bad,
            ])
            .is_err());
        }
    }

    #[test]
    fn times_are_rfc3339_or_relative_to_now() {
        let now = OffsetDateTime::parse("2030-01-01T00:00:00Z", &Rfc3339).unwrap();
        assert_eq!(
            parse_when_at("+6h", now).unwrap(),
            now + time::Duration::hours(6)
        );
        assert_eq!(
            parse_when_at("+2d", now).unwrap(),
            now + time::Duration::days(2)
        );
        assert_eq!(
            parse_when_at("2030-01-02T03:04:05+01:00", now).unwrap(),
            OffsetDateTime::parse("2030-01-02T02:04:05Z", &Rfc3339).unwrap()
        );
        assert!(parse_when_at("+6w", now).is_err());
        assert!(parse_when_at("tomorrow", now).is_err());
    }

    #[test]
    fn active_leaves_out_finished_competitions() {
        let active = vec!["active".to_string()];
        assert!(state_matches(&active, "awaiting_attestation"));
        assert!(!state_matches(&active, "completed"));
        assert!(!state_matches(&active, "cancelled"));
        assert!(state_matches(&[], "failed"));
        assert!(state_matches(&["failed".to_string()], "failed"));
    }

    #[test]
    fn owed_winner_commands_parse_and_list_each_winner() {
        let entry = "0190b7a4-0000-7000-8000-000000000000";
        match parse(&[
            "owed-winners",
            "settle",
            entry,
            "--note",
            "paid abc",
            "--yes",
        ])
        .command
        {
            AdminCommand::OwedWinners {
                action:
                    OwedWinnerCommand::Settle {
                        entry_id,
                        note,
                        yes,
                    },
            } => {
                assert_eq!(entry_id.to_string(), entry);
                assert_eq!(note, "paid abc");
                assert!(yes);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["owed-winners", "approve-sweep", entry]).command,
            AdminCommand::OwedWinners {
                action: OwedWinnerCommand::ApproveSweep { yes: false, .. }
            }
        ));
        assert!(matches!(
            parse(&["owed-winners", "list", "--all"]).command,
            AdminCommand::OwedWinners {
                action: OwedWinnerCommand::List { all: true }
            }
        ));

        assert_eq!(owed_winners_text(&[]), "No winner is owed\n");
        let owed = OwedWinner {
            entry_id: entry.parse().unwrap(),
            competition_id: Uuid::now_v7(),
            amount_sats: 9_000,
            owed_since: "2026-10-06T23:00:00Z".into(),
            sweepable_at_height: Some(500),
            sweep_approved_at: None,
            swept_at: None,
            claimed_on_chain_at: None,
            claim_txid: None,
            settled_at: None,
            settled_note: None,
        };
        let text = owed_winners_text(std::slice::from_ref(&owed));
        assert!(text.contains(&format!("Entry {entry}")), "{text}");
        assert!(text.contains("9000 sats"), "{text}");
        assert!(text.contains("still owed"), "{text}");
        assert!(text.contains("from block 500"), "{text}");
    }

    #[test]
    fn recovery_commands_parse_and_report() {
        use coordinator::domain::{recovery::RelayStatus, RecoveryKindCount};
        match parse(&[
            "recovery",
            "republish",
            "--relay",
            "wss://a.example",
            "--relay",
            "wss://b.example",
            "--yes",
        ])
        .command
        {
            AdminCommand::Recovery {
                action: RecoveryCommand::Republish { relays, yes },
            } => {
                assert_eq!(relays, ["wss://a.example", "wss://b.example"]);
                assert!(yes);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["recovery", "republish"]).command,
            AdminCommand::Recovery {
                action: RecoveryCommand::Republish { ref relays, yes: false }
            } if relays.is_empty()
        ));
        assert!(matches!(
            parse(&["recovery", "status"]).command,
            AdminCommand::Recovery {
                action: RecoveryCommand::Status
            }
        ));

        assert_eq!(
            recovery_status_text(&RecoveryStatus::default()),
            "Recovery records are off ([recovery].enabled)\n"
        );
        let text = recovery_status_text(&RecoveryStatus {
            enabled: true,
            coordinator_pubkey: "bd".repeat(32),
            network: "signet".into(),
            relays: vec![RelayStatus {
                url: "wss://a.example".into(),
                missing: 12,
            }],
            outbox_depth: 3,
            records: vec![RecoveryKindCount {
                kind: "entry".into(),
                live: 20,
                settled: 5,
                retired: 9,
            }],
        });
        assert!(
            text.contains("Relay wss://a.example: lacks 12 live records"),
            "{text}"
        );
        assert!(text.contains("3 events waiting"), "{text}");
        assert!(text.contains("entry records: 20 live (5 settled"), "{text}");
        assert_eq!(
            republish_text(&RepublishReport {
                relays: vec!["wss://a.example".into()],
                queued: 40,
                seconds: 10,
            }),
            "Queued 40 recovery records for wss://a.example; the last goes out in about 10 s\n"
        );
    }
}
