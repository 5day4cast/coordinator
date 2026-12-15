//! Read-only Game & Player Statistics for the operator Stats Andon board (`/admin/stats`).
//!
//! Combines `entries.entry_submission` + `competitions.event_submission` + settled `payouts`
//! with locally persisted `competition_oracle_snapshots` (readings, Par lines, and entry
//! `base_score`s) to answer:
//! - How often are players picking Over / Par (in range) / Under vs what actually lands?
//! - Do players lean toward a particular metric type or pick side?
//! - Are repeat players showing measurable skill separation above random/field?
//! - Are too many payout-deciding ties happening (broken only by UUIDv7 entry order)?

use std::collections::{BTreeMap, HashMap};

use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    oracle_snapshots::OracleSnapshot, Competition, CompetitionKind, CompetitionStore, Coordinator,
};
use crate::{
    domain::{
        leaderboard::progress::{self, Metric, Rule},
        Error,
    },
    infra::oracle::{AddEventEntry, ScoringRules, ValueOptions},
};

/// Minimum scored competitions before a player enters the repeat-player skill ranking.
pub const MIN_REPEAT_GAMES: usize = 3;
const MAX_PLAYER_ROWS: usize = 50;
const MAX_TIE_EXAMPLES: usize = 12;

/// Time window filter for game & player statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatsWindow {
    Week,
    #[default]
    Month,
    Quarter,
    All,
}

impl StatsWindow {
    pub const ALL: [Self; 4] = [Self::Week, Self::Month, Self::Quarter, Self::All];

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.as_str() == text)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Week => "7d",
            Self::Month => "30d",
            Self::Quarter => "90d",
            Self::All => "all",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Week => "Last 7d",
            Self::Month => "Last 30d",
            Self::Quarter => "Last 90d",
            Self::All => "All time",
        }
    }

    pub fn cutoff(self, now: OffsetDateTime) -> Option<OffsetDateTime> {
        match self {
            Self::Week => Some(now - Duration::days(7)),
            Self::Month => Some(now - Duration::days(30)),
            Self::Quarter => Some(now - Duration::days(90)),
            Self::All => None,
        }
    }
}

/// Optional filter by scoring rule (`Showdown`, `Lines`, or `Fixed`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RulesFilter {
    #[default]
    All,
    Showdown,
    Lines,
    Fixed,
}

impl RulesFilter {
    pub const ALL: [Self; 4] = [Self::All, Self::Showdown, Self::Lines, Self::Fixed];

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == text)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Showdown => "showdown",
            Self::Lines => "lines",
            Self::Fixed => "fixed",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All rules",
            Self::Showdown => "Showdown",
            Self::Lines => "Lines",
            Self::Fixed => "Fixed",
        }
    }

    pub fn matches(self, rules: ScoringRules) -> bool {
        match self {
            Self::All => true,
            Self::Showdown => matches!(rules, ScoringRules::Showdown),
            Self::Lines => matches!(rules, ScoringRules::Lines),
            Self::Fixed => matches!(rules, ScoringRules::Fixed),
        }
    }
}

/// Counts and accuracy for Over / Par (in range) / Under picks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SideCounts {
    pub over: u64,
    pub par: u64,
    pub under: u64,
    /// Picks whose competition had a finalized oracle reading so hit/miss could be evaluated.
    pub over_evaluated: u64,
    pub par_evaluated: u64,
    pub under_evaluated: u64,
    pub over_hits: u64,
    pub par_hits: u64,
    pub under_hits: u64,
    /// Actual weather outcome counts across evaluated station/metric pairs.
    pub actual_over: u64,
    pub actual_par: u64,
    pub actual_under: u64,
}

impl SideCounts {
    pub fn total(&self) -> u64 {
        self.over + self.par + self.under
    }

    pub fn evaluated_total(&self) -> u64 {
        self.over_evaluated + self.par_evaluated + self.under_evaluated
    }

    pub fn hits_total(&self) -> u64 {
        self.over_hits + self.par_hits + self.under_hits
    }

    pub fn actual_total(&self) -> u64 {
        self.actual_over + self.actual_par + self.actual_under
    }

    pub fn pct(part: u64, whole: u64) -> f64 {
        if whole == 0 {
            0.0
        } else {
            (part as f64 / whole as f64) * 100.0
        }
    }

    pub fn over_pct(&self) -> f64 {
        Self::pct(self.over, self.total())
    }

    pub fn par_pct(&self) -> f64 {
        Self::pct(self.par, self.total())
    }

    pub fn under_pct(&self) -> f64 {
        Self::pct(self.under, self.total())
    }

    pub fn max_side_pct(&self) -> f64 {
        self.over_pct().max(self.par_pct()).max(self.under_pct())
    }

    pub fn dominant_side(&self) -> Option<(&'static str, f64)> {
        if self.total() == 0 {
            return None;
        }
        let sides = [
            ("Over", self.over_pct()),
            ("Par (in range)", self.par_pct()),
            ("Under", self.under_pct()),
        ];
        sides
            .into_iter()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    }

    pub fn hit_rate_pct(&self) -> Option<f64> {
        let eval = self.evaluated_total();
        (eval > 0).then(|| Self::pct(self.hits_total(), eval))
    }
}

/// Pick counts broken down by metric (`TempHigh`, `TempLow`, `WindSpeed`).
#[derive(Clone, Debug, PartialEq)]
pub struct MetricBreakdown {
    pub metric: Metric,
    pub label: &'static str,
    pub counts: SideCounts,
    pub share_of_all_picks_pct: f64,
}

/// Tie frequency broken down by game format `(rules, picks_per_entry, pool_size_bucket)`.
#[derive(Clone, Debug, PartialEq)]
pub struct TieFormatBucket {
    pub rules_label: &'static str,
    pub picks_per_entry: usize,
    pub pool_bucket: &'static str,
    pub competitions: u64,
    pub any_tie: u64,
    pub payout_deciding_ties: u64,
    pub first_place_ties: u64,
    pub all_zero_refunds: u64,
}

impl TieFormatBucket {
    pub fn payout_tie_rate_pct(&self) -> f64 {
        SideCounts::pct(self.payout_deciding_ties, self.competitions)
    }
}

/// One recent competition where a tie decided a payout place via UUIDv7 entry order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TieExample {
    pub competition_id: Uuid,
    pub locations: String,
    pub created_at: OffsetDateTime,
    pub rules_label: &'static str,
    pub pool_size: usize,
    pub places_win: usize,
    pub cutoff_score: u64,
    pub tied_at_cutoff: usize,
    pub tied_out_count: usize,
}

/// Aggregate tie pressure across scored competitions in the window.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TieAnalysis {
    pub scored_competitions: u64,
    pub unsynced_settled_competitions: u64,
    pub any_tie_competitions: u64,
    pub payout_deciding_tie_competitions: u64,
    pub first_place_tie_competitions: u64,
    pub all_zero_refund_competitions: u64,
    pub tied_out_entries: u64,
    pub by_format: Vec<TieFormatBucket>,
    pub recent_payout_ties: Vec<TieExample>,
}

impl TieAnalysis {
    pub fn payout_tie_rate_pct(&self) -> Option<f64> {
        (self.scored_competitions > 0).then(|| {
            SideCounts::pct(
                self.payout_deciding_tie_competitions,
                self.scored_competitions,
            )
        })
    }

    pub fn any_tie_rate_pct(&self) -> Option<f64> {
        (self.scored_competitions > 0)
            .then(|| SideCounts::pct(self.any_tie_competitions, self.scored_competitions))
    }
}

/// Per-player skill & pick-style profile across repeat competitions.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerSkillRow {
    pub pubkey: String,
    pub display_name: String,
    pub entries_total: usize,
    pub scored_entries: usize,
    pub wins: usize,
    pub expected_wins: f64,
    pub avg_pool_percentile: f64,
    pub evaluated_picks: u64,
    pub correct_picks: u64,
    pub pick_accuracy_pct: Option<f64>,
    pub over_pct: f64,
    pub par_pct: f64,
    pub under_pct: f64,
    pub paid_sats: u64,
    pub won_sats: u64,
}

impl PlayerSkillRow {
    pub fn wins_above_expected(&self) -> f64 {
        self.wins as f64 - self.expected_wins
    }

    pub fn net_sats(&self) -> i64 {
        self.won_sats as i64 - self.paid_sats as i64
    }
}

/// Summary verdict on whether skill is separating repeat players from luck.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SkillVerdict {
    #[default]
    SmallSample,
    SkillEmerging,
    BalancedOrFlat,
}

impl SkillVerdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::SmallSample => "Small sample",
            Self::SkillEmerging => "Skill separating",
            Self::BalancedOrFlat => "Flat / noisy",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SkillAnalysis {
    pub unique_players: usize,
    pub repeat_players: usize,
    pub field_accuracy_pct: Option<f64>,
    pub top_quartile_accuracy_pct: Option<f64>,
    pub bottom_quartile_accuracy_pct: Option<f64>,
    pub top_quartile_percentile: Option<f64>,
    pub bottom_quartile_percentile: Option<f64>,
    pub verdict: SkillVerdict,
    pub leaderboard: Vec<PlayerSkillRow>,
}

/// Complete operator report for `/admin/stats`.
#[derive(Clone, Debug)]
pub struct StatsReport {
    pub window: StatsWindow,
    pub rules: RulesFilter,
    pub generated_at: OffsetDateTime,
    pub total_entries: u64,
    pub total_picks: u64,
    pub overall_picks: SideCounts,
    pub showdown_picks: SideCounts,
    pub lines_picks: SideCounts,
    pub fixed_picks: SideCounts,
    pub by_metric: Vec<MetricBreakdown>,
    pub ties: TieAnalysis,
    pub skill: SkillAnalysis,
}

/// Raw paid entry row loaded from SQLite for stats computation.
#[derive(Clone, Debug)]
pub struct StatsEntryRow {
    pub entry_id: Uuid,
    pub event_id: Uuid,
    pub pubkey: String,
    pub submission: AddEventEntry,
    pub paid_sats: u64,
    pub won_sats: u64,
}

fn pool_size_bucket(pool_size: usize) -> &'static str {
    match pool_size {
        0..=3 => "2–3 players",
        4..=6 => "4–6 players",
        7..=12 => "7–12 players",
        _ => "13+ players",
    }
}

fn actual_side(
    rule: Option<Rule>,
    metric: Metric,
    baseline: Option<f64>,
    observed: Option<f64>,
) -> Option<ValueOptions> {
    let opts = [ValueOptions::Over, ValueOptions::Par, ValueOptions::Under];
    opts.into_iter()
        .find(|opt| progress::points(opt, metric, rule, baseline, observed) > 0)
}

fn rules_label(rules: ScoringRules) -> &'static str {
    match rules {
        ScoringRules::Showdown => "Showdown",
        ScoringRules::Streak => "Streak",
        ScoringRules::Lines => "Lines",
        ScoringRules::Fixed => "Fixed",
    }
}

fn rule_for(
    rules: ScoringRules,
    snap: &OracleSnapshot,
    station: &str,
    metric: Metric,
) -> Option<Rule> {
    match rules {
        ScoringRules::Fixed => Some(Rule::Fixed),
        ScoringRules::Lines | ScoringRules::Showdown | ScoringRules::Streak => snap
            .lines
            .iter()
            .find(|l| l.target == station && l.metric == metric.id())
            .map(|l| Rule::Line {
                lower: l.lower,
                upper: l.upper,
            }),
    }
}

fn record_side_pick(counts: &mut SideCounts, pick: &ValueOptions, actual: Option<&ValueOptions>) {
    match pick {
        ValueOptions::Over => counts.over += 1,
        ValueOptions::Par => counts.par += 1,
        ValueOptions::Under => counts.under += 1,
    }
    if let Some(actual) = actual {
        let hit = pick == actual;
        match pick {
            ValueOptions::Over => {
                counts.over_evaluated += 1;
                if hit {
                    counts.over_hits += 1;
                }
            }
            ValueOptions::Par => {
                counts.par_evaluated += 1;
                if hit {
                    counts.par_hits += 1;
                }
            }
            ValueOptions::Under => {
                counts.under_evaluated += 1;
                if hit {
                    counts.under_hits += 1;
                }
            }
        }
    }
}

fn record_actual_outcome(counts: &mut SideCounts, actual: &ValueOptions) {
    match actual {
        ValueOptions::Over => counts.actual_over += 1,
        ValueOptions::Par => counts.actual_par += 1,
        ValueOptions::Under => counts.actual_under += 1,
    }
}

/// Pure stats builder for deterministic unit tests and preview fixtures.
pub fn build_stats_report(
    window: StatsWindow,
    rules_filter: RulesFilter,
    now: OffsetDateTime,
    competitions: &[Competition],
    entries: &[StatsEntryRow],
    snapshots: &HashMap<Uuid, OracleSnapshot>,
    player_names: &HashMap<String, String>,
) -> StatsReport {
    let cutoff = window.cutoff(now);

    let mut comp_by_id: HashMap<Uuid, &Competition> = HashMap::new();
    for c in competitions {
        if c.kind == CompetitionKind::Queued && c.pools_formed_at.is_some() {
            continue;
        }
        if cutoff.is_some_and(|cut| c.created_at < cut) {
            continue;
        }
        if !rules_filter.matches(c.event_submission.scoring_rules()) {
            continue;
        }
        comp_by_id.insert(c.id, c);
    }

    let mut overall = SideCounts::default();
    let mut showdown_counts = SideCounts::default();
    let mut lines_counts = SideCounts::default();
    let mut fixed_counts = SideCounts::default();
    let mut metric_counts: BTreeMap<Metric, SideCounts> = Metric::ALL
        .into_iter()
        .map(|m| (m, SideCounts::default()))
        .collect();

    // Actual weather outcomes across finalized competitions (one count per station+metric per competition).
    for (&cid, comp) in &comp_by_id {
        let Some(snap) = snapshots.get(&cid).filter(|s| s.attested) else {
            continue;
        };
        let rules = comp.event_submission.scoring_rules();
        for reading in &snap.readings {
            let Some(metric) = Metric::ALL.into_iter().find(|m| m.id() == reading.metric) else {
                continue;
            };
            let rule = rule_for(rules, snap, &reading.target, metric);
            if let Some(actual) = actual_side(rule, metric, reading.baseline, reading.observed) {
                record_actual_outcome(&mut overall, &actual);
                match rules {
                    ScoringRules::Showdown => record_actual_outcome(&mut showdown_counts, &actual),
                    ScoringRules::Lines | ScoringRules::Streak => {
                        record_actual_outcome(&mut lines_counts, &actual)
                    }
                    ScoringRules::Fixed => record_actual_outcome(&mut fixed_counts, &actual),
                }
                if let Some(mc) = metric_counts.get_mut(&metric) {
                    record_actual_outcome(mc, &actual);
                }
            }
        }
    }

    // Group matching entries by competition for tie & pool-percentile calculations,
    // and accumulate per-player stats.
    #[derive(Default)]
    struct PlayerAcc {
        entries_total: usize,
        scored_entries: usize,
        wins: usize,
        expected_wins: f64,
        percentile_sum: f64,
        evaluated_picks: u64,
        correct_picks: u64,
        over_picks: u64,
        par_picks: u64,
        under_picks: u64,
        paid_sats: u64,
        won_sats: u64,
    }
    let mut players: HashMap<String, PlayerAcc> = HashMap::new();
    let mut entries_by_comp: HashMap<Uuid, Vec<&StatsEntryRow>> = HashMap::new();
    let mut total_entries = 0u64;

    for entry in entries {
        let Some(comp) = comp_by_id.get(&entry.event_id) else {
            continue;
        };
        total_entries += 1;
        entries_by_comp
            .entry(entry.event_id)
            .or_default()
            .push(entry);

        let rules = comp.event_submission.scoring_rules();
        let snap = snapshots.get(&entry.event_id).filter(|s| s.attested);
        let p = players.entry(entry.pubkey.clone()).or_default();
        p.entries_total += 1;
        p.paid_sats = p.paid_sats.saturating_add(entry.paid_sats);
        p.won_sats = p.won_sats.saturating_add(entry.won_sats);

        for choice in &entry.submission.expected_observations {
            let pairs: [(Metric, Option<&ValueOptions>); 3] = [
                (Metric::TempHigh, choice.temp_high.as_ref()),
                (Metric::TempLow, choice.temp_low.as_ref()),
                (Metric::WindSpeed, choice.wind_speed.as_ref()),
            ];
            for (metric, opt_pick) in pairs {
                let Some(pick) = opt_pick else { continue };
                let actual = snap.and_then(|s| {
                    let r = s
                        .readings
                        .iter()
                        .find(|r| r.target == choice.stations && r.metric == metric.id())?;
                    let rule = rule_for(rules, s, &choice.stations, metric);
                    actual_side(rule, metric, r.baseline, r.observed)
                });
                record_side_pick(&mut overall, pick, actual.as_ref());
                match rules {
                    ScoringRules::Showdown => {
                        record_side_pick(&mut showdown_counts, pick, actual.as_ref())
                    }
                    ScoringRules::Lines | ScoringRules::Streak => {
                        record_side_pick(&mut lines_counts, pick, actual.as_ref())
                    }
                    ScoringRules::Fixed => {
                        record_side_pick(&mut fixed_counts, pick, actual.as_ref())
                    }
                }
                if let Some(mc) = metric_counts.get_mut(&metric) {
                    record_side_pick(mc, pick, actual.as_ref());
                }
                match pick {
                    ValueOptions::Over => p.over_picks += 1,
                    ValueOptions::Par => p.par_picks += 1,
                    ValueOptions::Under => p.under_picks += 1,
                }
                if let Some(actual) = actual {
                    p.evaluated_picks += 1;
                    if *pick == actual {
                        p.correct_picks += 1;
                    }
                }
            }
        }
    }

    // Tie analysis & pool percentiles across finalized competitions.
    let mut ties = TieAnalysis::default();
    let mut format_buckets: BTreeMap<(&'static str, usize, &'static str), TieFormatBucket> =
        BTreeMap::new();

    let mut ordered_comps: Vec<&Competition> = comp_by_id.values().copied().collect();
    ordered_comps.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));

    for comp in ordered_comps {
        if comp.attestation.is_none() {
            continue;
        }
        let Some(snap) = snapshots
            .get(&comp.id)
            .filter(|s| s.attested && !s.scores.is_empty())
        else {
            ties.unsynced_settled_competitions += 1;
            continue;
        };

        let mut scored_list: Vec<(Uuid, u64)> = snap
            .scores
            .iter()
            .map(|(&entry_id, &score)| (entry_id, score))
            .collect();
        if scored_list.len() < 2 {
            continue;
        }
        // Exact oracle payout order: highest base_score first, earliest UUIDv7 breaks ties.
        scored_list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let pool_size = scored_list.len();
        let places = comp
            .event_submission
            .number_of_places_win
            .clamp(1, pool_size);
        let rules = comp.event_submission.scoring_rules();
        let rlabel = rules_label(rules);
        let pbucket = pool_size_bucket(pool_size);
        let picks_n = comp.event_submission.number_of_values_per_entry;

        ties.scored_competitions += 1;
        let bucket = format_buckets
            .entry((rlabel, picks_n, pbucket))
            .or_insert_with(|| TieFormatBucket {
                rules_label: rlabel,
                picks_per_entry: picks_n,
                pool_bucket: pbucket,
                competitions: 0,
                any_tie: 0,
                payout_deciding_ties: 0,
                first_place_ties: 0,
                all_zero_refunds: 0,
            });
        bucket.competitions += 1;

        let all_zero = scored_list.iter().all(|(_, s)| *s == 0);
        let any_tie = scored_list.windows(2).any(|w| w[0].1 == w[1].1);
        let first_tie = scored_list[0].1 == scored_list[1].1 && !all_zero;
        let payout_tie =
            !all_zero && places < pool_size && scored_list[places - 1].1 == scored_list[places].1;

        if all_zero {
            ties.all_zero_refund_competitions += 1;
            bucket.all_zero_refunds += 1;
        }
        if any_tie {
            ties.any_tie_competitions += 1;
            bucket.any_tie += 1;
        }
        if first_tie {
            ties.first_place_tie_competitions += 1;
            bucket.first_place_ties += 1;
        }
        if payout_tie {
            ties.payout_deciding_tie_competitions += 1;
            bucket.payout_deciding_ties += 1;
            let cutoff_score = scored_list[places - 1].1;
            let tied_at_cutoff = scored_list
                .iter()
                .filter(|(_, s)| *s == cutoff_score)
                .count();
            let tied_out = scored_list[places..]
                .iter()
                .filter(|(_, s)| *s == cutoff_score)
                .count();
            ties.tied_out_entries += tied_out as u64;
            if ties.recent_payout_ties.len() < MAX_TIE_EXAMPLES {
                ties.recent_payout_ties.push(TieExample {
                    competition_id: comp.id,
                    locations: comp.event_submission.locations.join(" · "),
                    created_at: comp.created_at,
                    rules_label: rlabel,
                    pool_size,
                    places_win: places,
                    cutoff_score,
                    tied_at_cutoff,
                    tied_out_count: tied_out,
                });
            }
        }

        // Credit pool percentiles and wins vs expected wins to matched players.
        if let Some(comp_entries) = entries_by_comp.get(&comp.id) {
            let entry_to_pubkey: HashMap<Uuid, &str> = comp_entries
                .iter()
                .map(|e| (e.entry_id, e.pubkey.as_str()))
                .collect();
            let expected_win_share = places as f64 / pool_size as f64;
            for (idx, (eid, score)) in scored_list.iter().enumerate() {
                let Some(pubkey) = entry_to_pubkey.get(eid) else {
                    continue;
                };
                if let Some(acc) = players.get_mut(*pubkey) {
                    acc.scored_entries += 1;
                    acc.expected_wins += expected_win_share;
                    if !all_zero && idx < places {
                        acc.wins += 1;
                    }
                    // Mid-rank percentile among tied scores (0..=100) so ties don't distort skill.
                    let strictly_below = scored_list.iter().filter(|(_, s)| *s < *score).count();
                    let equal_other = scored_list
                        .iter()
                        .filter(|(_, s)| *s == *score)
                        .count()
                        .saturating_sub(1);
                    let pct = if pool_size <= 1 {
                        50.0
                    } else {
                        ((strictly_below as f64 + 0.5 * equal_other as f64)
                            / (pool_size - 1) as f64)
                            * 100.0
                    };
                    acc.percentile_sum += pct;
                }
            }
        }
    }

    let mut by_format: Vec<TieFormatBucket> = format_buckets.into_values().collect();
    by_format.sort_by(|a, b| {
        b.payout_tie_rate_pct()
            .partial_cmp(&a.payout_tie_rate_pct())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.competitions.cmp(&a.competitions))
    });
    ties.by_format = by_format;

    // Metric breakdown list
    let total_picks = overall.total();
    let by_metric: Vec<MetricBreakdown> = [
        (Metric::TempHigh, "Temp High"),
        (Metric::TempLow, "Temp Low"),
        (Metric::WindSpeed, "Wind Speed"),
    ]
    .into_iter()
    .map(|(metric, label)| {
        let counts = metric_counts.remove(&metric).unwrap_or_default();
        let share = SideCounts::pct(counts.total(), total_picks);
        MetricBreakdown {
            metric,
            label,
            counts,
            share_of_all_picks_pct: share,
        }
    })
    .collect();

    // Repeat-player skill analysis
    let unique_players = players.len();
    let mut repeat_rows: Vec<PlayerSkillRow> = players
        .into_iter()
        .filter(|(_, acc)| acc.scored_entries >= MIN_REPEAT_GAMES)
        .map(|(pubkey, acc)| {
            let pick_total = acc.over_picks + acc.par_picks + acc.under_picks;
            let display_name = player_names
                .get(&pubkey)
                .cloned()
                .unwrap_or_else(|| pubkey.chars().take(10).collect());
            PlayerSkillRow {
                pubkey,
                display_name,
                entries_total: acc.entries_total,
                scored_entries: acc.scored_entries,
                wins: acc.wins,
                expected_wins: acc.expected_wins,
                avg_pool_percentile: acc.percentile_sum / acc.scored_entries as f64,
                evaluated_picks: acc.evaluated_picks,
                correct_picks: acc.correct_picks,
                pick_accuracy_pct: (acc.evaluated_picks > 0)
                    .then(|| SideCounts::pct(acc.correct_picks, acc.evaluated_picks)),
                over_pct: SideCounts::pct(acc.over_picks, pick_total),
                par_pct: SideCounts::pct(acc.par_picks, pick_total),
                under_pct: SideCounts::pct(acc.under_picks, pick_total),
                paid_sats: acc.paid_sats,
                won_sats: acc.won_sats,
            }
        })
        .collect();

    repeat_rows.sort_by(|a, b| {
        b.avg_pool_percentile
            .partial_cmp(&a.avg_pool_percentile)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.pick_accuracy_pct
                    .unwrap_or(0.0)
                    .partial_cmp(&a.pick_accuracy_pct.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.scored_entries.cmp(&a.scored_entries))
            .then_with(|| a.pubkey.cmp(&b.pubkey))
    });

    let repeat_players = repeat_rows.len();
    let (top_q_acc, bot_q_acc, top_q_pct, bot_q_pct, verdict) = if repeat_players >= 4 {
        let q = (repeat_players / 4).max(1);
        let top = &repeat_rows[..q];
        let bot = &repeat_rows[repeat_players - q..];
        let avg_pct = |slice: &[PlayerSkillRow]| -> f64 {
            slice.iter().map(|r| r.avg_pool_percentile).sum::<f64>() / slice.len() as f64
        };
        let avg_acc = |slice: &[PlayerSkillRow]| -> Option<f64> {
            let eval: u64 = slice.iter().map(|r| r.evaluated_picks).sum();
            let hits: u64 = slice.iter().map(|r| r.correct_picks).sum();
            (eval > 0).then(|| SideCounts::pct(hits, eval))
        };
        let t_acc = avg_acc(top);
        let b_acc = avg_acc(bot);
        let t_pct = avg_pct(top);
        let b_pct = avg_pct(bot);
        let acc_spread = match (t_acc, b_acc) {
            (Some(t), Some(b)) => t - b,
            _ => 0.0,
        };
        let verdict = if acc_spread >= 10.0 || (t_pct - b_pct) >= 20.0 {
            SkillVerdict::SkillEmerging
        } else {
            SkillVerdict::BalancedOrFlat
        };
        (t_acc, b_acc, Some(t_pct), Some(b_pct), verdict)
    } else {
        (None, None, None, None, SkillVerdict::SmallSample)
    };

    repeat_rows.truncate(MAX_PLAYER_ROWS);

    let skill = SkillAnalysis {
        unique_players,
        repeat_players,
        field_accuracy_pct: overall.hit_rate_pct(),
        top_quartile_accuracy_pct: top_q_acc,
        bottom_quartile_accuracy_pct: bot_q_acc,
        top_quartile_percentile: top_q_pct,
        bottom_quartile_percentile: bot_q_pct,
        verdict,
        leaderboard: repeat_rows,
    };

    StatsReport {
        window,
        rules: rules_filter,
        generated_at: now,
        total_entries,
        total_picks,
        overall_picks: overall,
        showdown_picks: showdown_counts,
        lines_picks: lines_counts,
        fixed_picks: fixed_counts,
        by_metric,
        ties,
        skill,
    }
}

impl CompetitionStore {
    /// Load all paid entries with their picks and settled payout totals for `/admin/stats`.
    pub async fn stats_paid_entries(&self) -> Result<Vec<StatsEntryRow>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT e.id AS entry_id, e.event_id, e.pubkey, e.entry_submission,
                    COALESCE(a.vtxo_sats, 0) AS escrow_sats,
                    CASE WHEN t.network_fee_hash = t.hash THEN t.network_fee_sats ELSE 0 END AS network_fee_sats,
                    COALESCE((SELECT SUM(p.payout_amount_sats)
                              FROM payouts p
                              WHERE p.entry_id = e.id AND p.succeed_at IS NOT NULL AND p.failed_at IS NULL), 0) AS won_sats
             FROM entries e
             JOIN tickets t ON t.id = e.ticket_id
             LEFT JOIN ticket_ark_escrows a ON a.ticket_id = t.id AND a.ticket_hash = t.hash
             WHERE t.paid_at IS NOT NULL",
        )
        .fetch_all(self.db_connection.read())
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let entry_id_str: String = row.try_get("entry_id")?;
            let event_id_str: String = row.try_get("event_id")?;
            let Ok(entry_id) = Uuid::parse_str(&entry_id_str) else {
                continue;
            };
            let Ok(event_id) = Uuid::parse_str(&event_id_str) else {
                continue;
            };
            let blob: Vec<u8> = row.try_get("entry_submission")?;
            let Ok(submission) = serde_json::from_slice::<AddEventEntry>(&blob) else {
                continue;
            };
            let escrow_sats = row.try_get::<i64, _>("escrow_sats")?.max(0) as u64;
            let network_fee = row.try_get::<i64, _>("network_fee_sats")?.max(0) as u64;
            let won_sats = row.try_get::<i64, _>("won_sats")?.max(0) as u64;
            out.push(StatsEntryRow {
                entry_id,
                event_id,
                pubkey: row.try_get("pubkey")?,
                submission,
                paid_sats: if escrow_sats > 0 {
                    escrow_sats
                } else {
                    network_fee
                },
                won_sats,
            });
        }
        Ok(out)
    }
}

impl Coordinator {
    pub async fn admin_stats_report(
        &self,
        window: StatsWindow,
        rules: RulesFilter,
        player_names: &HashMap<String, String>,
    ) -> Result<StatsReport, Error> {
        let now = OffsetDateTime::now_utc();
        let (competitions, entries, snapshots) = tokio::try_join!(
            self.list_competitions(),
            async {
                self.competition_store
                    .stats_paid_entries()
                    .await
                    .map_err(Error::DbError)
            },
            self.list_oracle_snapshots(),
        )?;
        // Backfill missing paid_sats from competition entry_fee for legacy non-Ark entries.
        let fee_by_comp: HashMap<Uuid, u64> = competitions
            .iter()
            .map(|c| (c.id, c.event_submission.entry_fee as u64))
            .collect();
        let entries: Vec<StatsEntryRow> = entries
            .into_iter()
            .map(|mut e| {
                if e.paid_sats == 0 {
                    e.paid_sats = fee_by_comp.get(&e.event_id).copied().unwrap_or(0);
                }
                e
            })
            .collect();

        Ok(build_stats_report(
            window,
            rules,
            now,
            &competitions,
            &entries,
            &snapshots,
            player_names,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::competitions::{Competition, CoordinatorFee, CreateEvent};
    use crate::infra::oracle::WeatherChoices;
    use crate::infra::oracle_weather::{EventLine, Reading};

    fn make_comp(now: OffsetDateTime, rules: ScoringRules, places: usize) -> Competition {
        let mut c = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now - Duration::hours(1),
            start_observation_date: now - Duration::hours(25),
            end_observation_date: now - Duration::hours(2),
            locations: vec!["KDEN".into()],
            number_of_values_per_entry: 3,
            number_of_places_win: places,
            total_allowed_entries: 4,
            entry_fee: 5_000,
            coordinator_fee: CoordinatorFee::whole_percent(3),
            total_competition_pool: 20_000,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: Some(rules),
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        c.attestation = Some(dlctix::secp::Scalar::one().into());
        c
    }

    fn entry(
        cid: Uuid,
        pubkey: &str,
        high: ValueOptions,
        low: ValueOptions,
        wind: ValueOptions,
        won_sats: u64,
    ) -> StatsEntryRow {
        let id = Uuid::now_v7();
        StatsEntryRow {
            entry_id: id,
            event_id: cid,
            pubkey: pubkey.into(),
            submission: AddEventEntry {
                opening_pick: None,
                id,
                event_id: cid,
                expected_observations: vec![WeatherChoices {
                    stations: "KDEN".into(),
                    temp_high: Some(high),
                    temp_low: Some(low),
                    wind_speed: Some(wind),
                }],
                captain: None,
            },
            paid_sats: 5_000,
            won_sats,
        }
    }

    #[test]
    fn stats_report_measures_pick_distribution_payout_ties_and_skill_spread() {
        let now = OffsetDateTime::now_utc();
        let mut comps = Vec::new();
        let mut entries = Vec::new();
        let mut snaps = HashMap::new();

        // 4 Lines competitions where "sharp" always hits 3/3 (30), "mid1" & "mid2" tie on 20,
        // and "wild" misses 0/3 (0). Places=2 so mid1 & mid2 create a payout-deciding tie every game!
        for _ in 0..4 {
            let c = make_comp(now, ScoringRules::Lines, 2);
            let e_sharp = entry(
                c.id,
                "pk_sharp",
                ValueOptions::Over,
                ValueOptions::Par,
                ValueOptions::Under,
                14_000,
            );
            let e_mid1 = entry(
                c.id,
                "pk_mid1",
                ValueOptions::Over,
                ValueOptions::Par,
                ValueOptions::Over,
                6_000,
            );
            let e_mid2 = entry(
                c.id,
                "pk_mid2",
                ValueOptions::Over,
                ValueOptions::Par,
                ValueOptions::Over,
                0,
            );
            let e_wild = entry(
                c.id,
                "pk_wild",
                ValueOptions::Under,
                ValueOptions::Under,
                ValueOptions::Over,
                0,
            );
            let scores = HashMap::from([
                (e_sharp.entry_id, 30),
                (e_mid1.entry_id, 20),
                (e_mid2.entry_id, 20),
                (e_wild.entry_id, 0),
            ]);
            snaps.insert(
                c.id,
                OracleSnapshot {
                    event_id: c.id,
                    signing_date: c.event_submission.signing_date,
                    readings: vec![
                        Reading {
                            target: "KDEN".into(),
                            metric: "temp_high".into(),
                            baseline: Some(70.0),
                            observed: Some(76.0), // Over
                        },
                        Reading {
                            target: "KDEN".into(),
                            metric: "temp_low".into(),
                            baseline: Some(50.0),
                            observed: Some(50.5), // Par (-1..1)
                        },
                        Reading {
                            target: "KDEN".into(),
                            metric: "wind_speed".into(),
                            baseline: Some(15.0),
                            observed: Some(8.0), // Under
                        },
                    ],
                    lines: vec![
                        EventLine {
                            target: "KDEN".into(),
                            metric: "temp_high".into(),
                            lower: -2.0,
                            upper: 2.0,
                        },
                        EventLine {
                            target: "KDEN".into(),
                            metric: "temp_low".into(),
                            lower: -1.0,
                            upper: 1.0,
                        },
                        EventLine {
                            target: "KDEN".into(),
                            metric: "wind_speed".into(),
                            lower: -2.0,
                            upper: 2.0,
                        },
                    ],
                    scores,
                    entry_count: 4,
                    attested: true,
                    finalized_at: Some(now),
                    first_blocked_at: None,
                    last_blocked_at: None,
                    last_block_code: None,
                    last_block_message: None,
                    last_block_checked_at: None,
                    block_count: 0,
                    incomplete_pairs: vec![],
                    readings_revised_count: 0,
                    revisions: vec![],
                    updated_at: now,
                },
            );
            entries.extend([e_sharp, e_mid1, e_mid2, e_wild]);
            comps.push(c);
        }

        let names = HashMap::from([("pk_sharp".into(), "alice".into())]);
        let report = build_stats_report(
            StatsWindow::Month,
            RulesFilter::All,
            now,
            &comps,
            &entries,
            &snaps,
            &names,
        );

        assert_eq!(report.total_entries, 16);
        assert_eq!(report.total_picks, 48);
        assert_eq!(report.ties.scored_competitions, 4);
        assert_eq!(report.ties.payout_deciding_tie_competitions, 4);
        assert_eq!(report.ties.tied_out_entries, 4);
        assert_eq!(report.ties.payout_tie_rate_pct(), Some(100.0));
        assert_eq!(report.skill.repeat_players, 4);
        assert_eq!(report.skill.verdict, SkillVerdict::SkillEmerging);
        assert_eq!(report.skill.leaderboard[0].display_name, "alice");
        assert_eq!(report.skill.leaderboard[0].pick_accuracy_pct, Some(100.0));
        assert_eq!(report.skill.leaderboard[0].avg_pool_percentile, 100.0);
        assert_eq!(report.skill.leaderboard[3].pick_accuracy_pct, Some(0.0));
    }
}
