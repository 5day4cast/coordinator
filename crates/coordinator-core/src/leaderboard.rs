//! Pure leaderboard phase, pick state, and scoring math shared across server and templates.

use crate::oracle::{ScoringRules, ValueOptions};

/// Where a competition stands, as players see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Taking entries; the observation window has not opened.
    Upcoming,
    /// The window opened before every entry was in and paid for. The competition will be
    /// cancelled and the held ticket payments refunded; nothing is scored.
    Unfilled,
    /// The observation window is open.
    Live,
    /// The window has closed; the oracle has not attested the result yet.
    AwaitingResult,
    /// The oracle has attested the result. Nothing changes any more.
    Scored,
    /// The oracle never attested, and the contract refunded every entry at its expiry.
    Expired,
    Cancelled,
    Failed,
}

pub mod progress {
    //! How a pick stands while its competition's observation window runs, and how entries rank.
    //!
    //! Final scoring belongs to the oracle (noaa-oracle `scoring.rs` and `sources/noaa.rs`). This
    //! module repeats its definitions so the leaderboard can say what a pick would score if the
    //! window ended now, and how far it can still move.

    use std::cmp::Ordering;

    use crate::oracle::{ScoringRules, ValueOptions};

    /// Points under fixed rules.
    pub const OVER_OR_UNDER_POINTS: u64 = 10;
    pub const PAR_POINTS: u64 = 20;
    /// Points for any right pick under lines rules.
    pub const LINE_POINTS: u64 = 10;
    /// Showdown scoring (integer tenths: 100 = 10.0 pts, 150 = 15.0 pts, 2× Captain = 200–300).
    pub const SHOWDOWN_BASE_TENTHS: u64 = 100;
    pub const SHOWDOWN_MAX_BONUS_TENTHS: u64 = 50;
    pub const SHOWDOWN_CAPTAIN_MULTIPLIER: u64 = 2;
    pub const SHOWDOWN_OU_SCALE: f64 = 12.5;
    pub const SHOWDOWN_MIN_HALF_WIDTH: f64 = 0.25;

    /// What one pick is scored against.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub enum Rule {
        /// The metric's fixed Par rule ([`Metric::par_rule`]).
        Fixed,
        /// Par when `lower <= observed - forecast <= upper`.
        Line { lower: f64, upper: f64 },
    }

    /// A metric an entry can pick, as the oracle names and scores it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub enum Metric {
        TempHigh,
        TempLow,
        WindSpeed,
        PrecipAmt,
        RainAmt,
        MixAmt,
        SnowAmt,
        PrecipPhase,
    }

    impl Metric {
        /// The three default temperature/wind metrics scored when `scoring_fields` is omitted.
        pub const DEFAULT: [Metric; 3] = [Metric::TempHigh, Metric::TempLow, Metric::WindSpeed];
        /// All eight supported weather metrics in canonical display order.
        pub const ALL: [Metric; 8] = [
            Metric::TempHigh,
            Metric::TempLow,
            Metric::WindSpeed,
            Metric::PrecipAmt,
            Metric::RainAmt,
            Metric::MixAmt,
            Metric::SnowAmt,
            Metric::PrecipPhase,
        ];

        /// The oracle's metric id.
        pub fn id(self) -> &'static str {
            match self {
                Metric::TempHigh => "temp_high",
                Metric::TempLow => "temp_low",
                Metric::WindSpeed => "wind_speed",
                Metric::PrecipAmt => "precip_amt",
                Metric::RainAmt => "rain_amt",
                Metric::MixAmt => "mix_amt",
                Metric::SnowAmt => "snow_amt",
                Metric::PrecipPhase => "precip_phase",
            }
        }

        pub fn from_id(id: &str) -> Option<Self> {
            Self::ALL.into_iter().find(|metric| metric.id() == id)
        }

        /// Whether this metric is one of the opt-in precipitation, snowfall, or phase metrics.
        pub fn is_precip_or_snow(self) -> bool {
            matches!(
                self,
                Metric::PrecipAmt
                    | Metric::RainAmt
                    | Metric::MixAmt
                    | Metric::SnowAmt
                    | Metric::PrecipPhase
            )
        }

        /// Whether this metric uses categorical `Dry`/`Rain`/`Mix`/`Snow` predictions.
        pub fn is_categorical(self) -> bool {
            matches!(self, Metric::PrecipPhase)
        }

        /// Which way the observed value can still move as the window runs.
        pub fn trend(self) -> Trend {
            match self {
                Metric::TempHigh
                | Metric::WindSpeed
                | Metric::PrecipAmt
                | Metric::RainAmt
                | Metric::MixAmt
                | Metric::SnowAmt => Trend::Rises,
                Metric::TempLow => Trend::Falls,
                Metric::PrecipPhase => Trend::PhaseLattice,
            }
        }

        pub fn par_rule(self) -> ParRule {
            match self {
                Metric::TempHigh | Metric::TempLow => ParRule::Rounded,
                Metric::WindSpeed => ParRule::Exact,
                Metric::PrecipAmt | Metric::RainAmt | Metric::MixAmt => ParRule::Within(0.1),
                Metric::SnowAmt => ParRule::Within(0.5),
                Metric::PrecipPhase => ParRule::Categorical,
            }
        }
    }

    /// How the observation over a window can change as more of the window is observed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Trend {
        /// A running maximum or total: it never falls.
        Rises,
        /// A running minimum: it never rises.
        Falls,
        /// Monotonic precipitation-phase lattice: `Dry → Rain | Snow → Mix` (`Mix` is absorbing).
        PhaseLattice,
    }

    /// How values compare, as the oracle's `ParRule`.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub enum ParRule {
        /// Par when the values are equal.
        Exact,
        /// Both values are rounded to whole units before every comparison.
        Rounded,
        /// Par when `|observed - forecast| <= tolerance`.
        Within(f64),
        /// Exact categorical phase match (`0=Dry, 1=Rain, 2=Mix, 3=Snow`).
        Categorical,
    }

    /// Which side of par the observation is on: `Greater` for Over, `Equal` for Par, `Less` for
    /// Under. `None` when there is no rule yet, the metric is categorical, or either value is
    /// missing.
    pub fn side(
        rule: Option<Rule>,
        metric: Metric,
        forecast: Option<f64>,
        observed: Option<f64>,
    ) -> Option<Ordering> {
        let (forecast, observed) = (forecast?, observed?);
        if !forecast.is_finite() || !observed.is_finite() {
            return None;
        }
        match rule? {
            Rule::Fixed => match metric.par_rule() {
                ParRule::Exact => observed.partial_cmp(&forecast),
                ParRule::Rounded => observed.round().partial_cmp(&forecast.round()),
                ParRule::Within(tolerance) => {
                    if (observed - forecast).abs() <= tolerance {
                        Some(Ordering::Equal)
                    } else {
                        observed.partial_cmp(&forecast)
                    }
                }
                ParRule::Categorical => None,
            },
            Rule::Line { lower, upper } => {
                if metric.is_categorical() {
                    return None;
                }
                let miss = observed - forecast;
                Some(if miss < lower {
                    Ordering::Less
                } else if miss > upper {
                    Ordering::Greater
                } else {
                    Ordering::Equal
                })
            }
        }
    }

    /// Points for a pick, exactly as the oracle scores it.
    pub fn points(
        pick: &ValueOptions,
        metric: Metric,
        rule: Option<Rule>,
        forecast: Option<f64>,
        observed: Option<f64>,
    ) -> u64 {
        if metric.par_rule() == ParRule::Categorical {
            let (Some(Rule::Fixed), Some(forecast), Some(observed)) = (rule, forecast, observed)
            else {
                return 0;
            };
            let (Some(expected_phase), Some(actual_phase), Some(pick_phase)) = (
                ValueOptions::from_phase_code(forecast),
                ValueOptions::from_phase_code(observed),
                pick.as_phase_code().and_then(ValueOptions::from_phase_code),
            ) else {
                return 0;
            };
            if pick_phase != actual_phase {
                return 0;
            }
            return if actual_phase == expected_phase {
                OVER_OR_UNDER_POINTS
            } else {
                PAR_POINTS
            };
        }
        let side = side(rule, metric, forecast, observed);
        match (rule, pick, side) {
            (Some(Rule::Line { .. }), ValueOptions::Par, Some(Ordering::Equal))
            | (Some(Rule::Line { .. }), ValueOptions::Over, Some(Ordering::Greater))
            | (Some(Rule::Line { .. }), ValueOptions::Under, Some(Ordering::Less)) => LINE_POINTS,
            (Some(Rule::Fixed), ValueOptions::Par, Some(Ordering::Equal)) => PAR_POINTS,
            (Some(Rule::Fixed), ValueOptions::Over, Some(Ordering::Greater))
            | (Some(Rule::Fixed), ValueOptions::Under, Some(Ordering::Less)) => {
                OVER_OR_UNDER_POINTS
            }
            _ => 0,
        }
    }

    /// Points (in integer tenths) under `showdown` rules: 10.0 base + up to 5.0 bonus, doubled for
    /// the entry's Captain pick. Matches `noaa-oracle` `scoring::showdown_points` bit for bit.
    pub fn showdown_points(
        pick: &ValueOptions,
        rule: Option<Rule>,
        forecast: Option<f64>,
        observed: Option<f64>,
        captain: bool,
    ) -> u64 {
        let (Some(Rule::Line { lower, upper }), Some(forecast), Some(observed)) =
            (rule, forecast, observed)
        else {
            return 0;
        };
        if !forecast.is_finite() || !observed.is_finite() || pick.is_categorical() {
            return 0;
        }
        let miss = observed - forecast;
        let actual = if miss < lower {
            ValueOptions::Under
        } else if miss > upper {
            ValueOptions::Over
        } else {
            ValueOptions::Par
        };
        if actual != *pick {
            return 0;
        }
        let half = ((upper - lower) / 2.0).max(SHOWDOWN_MIN_HALF_WIDTH);
        let bonus_tenths = match actual {
            ValueOptions::Par => {
                let mid = (lower + upper) / 2.0;
                let closeness = (1.0 - (miss - mid).abs() / half).clamp(0.0, 1.0);
                (SHOWDOWN_MAX_BONUS_TENTHS as f64 * closeness).round() as u64
            }
            ValueOptions::Over => (((miss - upper) / half) * SHOWDOWN_OU_SCALE)
                .clamp(0.0, SHOWDOWN_MAX_BONUS_TENTHS as f64)
                .round() as u64,
            ValueOptions::Under => (((lower - miss) / half) * SHOWDOWN_OU_SCALE)
                .clamp(0.0, SHOWDOWN_MAX_BONUS_TENTHS as f64)
                .round() as u64,
            ValueOptions::Dry | ValueOptions::Rain | ValueOptions::Mix | ValueOptions::Snow => 0,
        };
        let tenths = SHOWDOWN_BASE_TENTHS + bonus_tenths.min(SHOWDOWN_MAX_BONUS_TENTHS);
        if captain {
            tenths * SHOWDOWN_CAPTAIN_MULTIPLIER
        } else {
            tenths
        }
    }

    /// Points for a categorical `precip_phase` pick under `lines` rules: `LINE_POINTS` (10)
    /// for an exact phase match when both forecast and observed phases are valid.
    pub fn categorical_line_points(
        pick: &ValueOptions,
        forecast: Option<f64>,
        observed: Option<f64>,
    ) -> u64 {
        let (Some(forecast), Some(observed)) = (forecast, observed) else {
            return 0;
        };
        if !forecast.is_finite() || !observed.is_finite() {
            return 0;
        }
        let (Some(_base_phase), Some(obs_phase), Some(pick_phase)) = (
            ValueOptions::from_phase_code(forecast),
            ValueOptions::from_phase_code(observed),
            pick.as_phase_code().and_then(ValueOptions::from_phase_code),
        ) else {
            return 0;
        };
        if pick_phase == obs_phase {
            LINE_POINTS
        } else {
            0
        }
    }

    /// Points (in integer tenths) for a categorical `precip_phase` pick under `showdown` rules:
    /// `100` tenths (10.0 pts) when matching NOAA's forecast phase, `150` tenths (15.0 pts) on a
    /// phase upset (`observed != forecast`), doubled when `captain` is true.
    pub fn categorical_showdown_points(
        pick: &ValueOptions,
        forecast: Option<f64>,
        observed: Option<f64>,
        captain: bool,
    ) -> u64 {
        let (Some(forecast), Some(observed)) = (forecast, observed) else {
            return 0;
        };
        if !forecast.is_finite() || !observed.is_finite() {
            return 0;
        }
        let (Some(base_phase), Some(obs_phase), Some(pick_phase)) = (
            ValueOptions::from_phase_code(forecast),
            ValueOptions::from_phase_code(observed),
            pick.as_phase_code().and_then(ValueOptions::from_phase_code),
        ) else {
            return 0;
        };
        if pick_phase != obs_phase {
            return 0;
        }
        let tenths = if obs_phase == base_phase {
            SHOWDOWN_BASE_TENTHS
        } else {
            SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS
        };
        if captain {
            tenths * SHOWDOWN_CAPTAIN_MULTIPLIER
        } else {
            tenths
        }
    }

    /// Points for a pick under `rules`, exactly as the oracle scores it.
    pub fn scored_points(
        rules: ScoringRules,
        pick: &ValueOptions,
        metric: Metric,
        rule: Option<Rule>,
        forecast: Option<f64>,
        observed: Option<f64>,
        captain: bool,
    ) -> u64 {
        match rules {
            ScoringRules::Showdown | ScoringRules::ShowdownAdjusted => {
                if metric.is_categorical() {
                    categorical_showdown_points(pick, forecast, observed, captain)
                } else {
                    showdown_points(pick, rule, forecast, observed, captain)
                }
            }
            ScoringRules::Lines => {
                if metric.is_categorical() {
                    categorical_line_points(pick, forecast, observed)
                } else {
                    points(pick, metric, rule, forecast, observed)
                }
            }
            ScoringRules::Fixed | ScoringRules::Streak => {
                points(pick, metric, rule, forecast, observed)
            }
        }
    }

    /// The most a pick can score under `rules`: what it scores at its ceiling.
    pub fn best_points_for(
        rules: ScoringRules,
        pick: &ValueOptions,
        rule: Option<Rule>,
        captain: bool,
    ) -> u64 {
        match rules {
            ScoringRules::Showdown | ScoringRules::ShowdownAdjusted => {
                let max = SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS;
                if captain {
                    max * SHOWDOWN_CAPTAIN_MULTIPLIER
                } else {
                    max
                }
            }
            ScoringRules::Fixed | ScoringRules::Lines | ScoringRules::Streak => {
                best_points(pick, rule)
            }
        }
    }

    /// The most a pick can score: what it scores when right. A lines event's band may not be
    /// known yet; any right pick on one scores the same.
    pub fn best_points(pick: &ValueOptions, rule: Option<Rule>) -> u64 {
        match (rule, pick) {
            (
                Some(Rule::Fixed),
                ValueOptions::Par
                | ValueOptions::Dry
                | ValueOptions::Rain
                | ValueOptions::Mix
                | ValueOptions::Snow,
            ) => PAR_POINTS,
            (Some(Rule::Fixed), _) => OVER_OR_UNDER_POINTS,
            _ => LINE_POINTS,
        }
    }

    /// Exact ceiling points for `pick` when the forecast baseline is known: for categorical
    /// `precip_phase`, `Fixed` earns `10`/`20 pts`, `Lines` earns `10 pts`, and `Showdown` earns
    /// `100`/`150` tenths (doubled for Captain).
    pub(super) fn best_points_for_forecast(
        rules: ScoringRules,
        pick: &ValueOptions,
        metric: Metric,
        rule: Option<Rule>,
        forecast: Option<f64>,
        captain: bool,
    ) -> u64 {
        if metric.is_categorical() {
            match rules {
                ScoringRules::Fixed if matches!(rule, Some(Rule::Fixed)) => {
                    if let (Some(expected), Some(picked)) = (
                        forecast.and_then(ValueOptions::from_phase_code),
                        pick.as_phase_code().and_then(ValueOptions::from_phase_code),
                    ) {
                        return if picked == expected {
                            OVER_OR_UNDER_POINTS
                        } else {
                            PAR_POINTS
                        };
                    }
                }
                ScoringRules::Lines => return LINE_POINTS,
                ScoringRules::Showdown | ScoringRules::ShowdownAdjusted => {
                    if let (Some(expected), Some(picked)) = (
                        forecast.and_then(ValueOptions::from_phase_code),
                        pick.as_phase_code().and_then(ValueOptions::from_phase_code),
                    ) {
                        let base = if picked == expected {
                            SHOWDOWN_BASE_TENTHS
                        } else {
                            SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS
                        };
                        return if captain {
                            base * SHOWDOWN_CAPTAIN_MULTIPLIER
                        } else {
                            base
                        };
                    }
                }
                _ => {}
            }
        }
        best_points_for(rules, pick, rule, captain)
    }

    /// Where a pick stands.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum PickState {
        /// Nothing to compare yet: no forecast, or nothing observed in the window so far.
        Pending,
        /// The signed result excludes this pick from the entry’s available points.
        Void,
        /// Right, and the rest of the window cannot change that.
        LockedIn,
        /// Right if the window ended now, but it can still change.
        OnTrack,
        /// Wrong if the window ended now, but it can still come right.
        OffTrack,
        /// Wrong, and the rest of the window cannot change that.
        Out,
        /// The window has closed, and the oracle has not attested the result yet. The points say
        /// what the observations so far score; the oracle's own reading can still differ.
        AwaitingResult,
        /// The oracle has attested the result: the points are the oracle's.
        Final,
    }

    /// How `pick` stands against the observation so far, while the window is open. The miss moves
    /// the same way as the observation, so a band's sides behave like the fixed comparison.
    pub fn pick_state(
        pick: &ValueOptions,
        metric: Metric,
        rule: Option<Rule>,
        forecast: Option<f64>,
        observed: Option<f64>,
    ) -> PickState {
        use Ordering::{Equal, Greater, Less};
        use PickState::{LockedIn, OffTrack, OnTrack, Out, Pending};
        if metric.trend() == Trend::PhaseLattice {
            let (Some(Rule::Fixed), Some(_forecast), Some(obs_val)) = (
                rule,
                forecast.and_then(ValueOptions::from_phase_code),
                observed.and_then(ValueOptions::from_phase_code),
            ) else {
                return Pending;
            };
            if !pick.is_categorical() {
                return Out;
            }
            return match (obs_val, pick) {
                // Dry can stay Dry or transition to Rain, Snow, or Mix later in the window.
                (ValueOptions::Dry, ValueOptions::Dry) => OnTrack,
                (
                    ValueOptions::Dry,
                    ValueOptions::Rain | ValueOptions::Snow | ValueOptions::Mix,
                ) => OffTrack,
                // Once Rain has occurred, Dry and pure Snow are impossible; Mix is still reachable.
                (ValueOptions::Rain, ValueOptions::Rain) => OnTrack,
                (ValueOptions::Rain, ValueOptions::Mix) => OffTrack,
                (ValueOptions::Rain, ValueOptions::Dry | ValueOptions::Snow) => Out,
                // Once Snow has occurred, Dry and pure Rain are impossible; Mix is still reachable.
                (ValueOptions::Snow, ValueOptions::Snow) => OnTrack,
                (ValueOptions::Snow, ValueOptions::Mix) => OffTrack,
                (ValueOptions::Snow, ValueOptions::Dry | ValueOptions::Rain) => Out,
                // Mix is absorbing: once observed, Mix is locked in and all others are out.
                (ValueOptions::Mix, ValueOptions::Mix) => LockedIn,
                (ValueOptions::Mix, _) => Out,
                _ => Out,
            };
        }
        let Some(now) = side(rule, metric, forecast, observed) else {
            return Pending;
        };
        match (metric.trend(), pick) {
            // The final value is at least the value so far.
            (Trend::Rises, ValueOptions::Over) => match now {
                Greater => LockedIn,
                Equal | Less => OffTrack,
            },
            (Trend::Rises, ValueOptions::Under) => match now {
                Less => OnTrack,
                Equal | Greater => Out,
            },
            (Trend::Rises, ValueOptions::Par) => match now {
                Equal => OnTrack,
                Less => OffTrack,
                Greater => Out,
            },
            // The final value is at most the value so far.
            (Trend::Falls, ValueOptions::Under) => match now {
                Less => LockedIn,
                Equal | Greater => OffTrack,
            },
            (Trend::Falls, ValueOptions::Over) => match now {
                Greater => OnTrack,
                Equal | Less => Out,
            },
            (Trend::Falls, ValueOptions::Par) => match now {
                Equal => OnTrack,
                Greater => OffTrack,
                Less => Out,
            },
            _ => Out,
        }
    }

    /// A place in a ranking.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Standing {
        /// 1 for the best score. Equal scores share a rank, and the next rank skips: 1, 2, 2, 4.
        pub rank: usize,
        /// Points.
        pub score: u64,
    }

    /// Standings for `scores`, in the same order. Equal scores share a rank.
    pub fn standings(scores: &[u64]) -> Vec<Standing> {
        scores
            .iter()
            .map(|&score| Standing {
                rank: 1 + scores.iter().filter(|&&other| other > score).count(),
                score,
            })
            .collect()
    }

    /// The order the oracle pays in: highest score first, equal scores by entry id (the entry the
    /// oracle holds, a UUIDv7, so the earlier entry wins a tie). Returns indices into `entries`.
    pub fn payout_order(entries: &[(u64, uuid::Uuid)]) -> Vec<usize> {
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by_key(|&index| (std::cmp::Reverse(entries[index].0), entries[index].1));
        order
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use uuid::Uuid;
        use ValueOptions::{Over, Par, Under};

        #[test]
        fn best_points_are_what_a_right_pick_scores() {
            let line = Some(Rule::Line {
                lower: -1.0,
                upper: 1.0,
            });
            for (rule, pick, observed) in [
                (line, ValueOptions::Under, 60.0),
                (line, ValueOptions::Par, 70.0),
                (line, ValueOptions::Over, 80.0),
                (Some(Rule::Fixed), ValueOptions::Under, 60.0),
                (Some(Rule::Fixed), ValueOptions::Par, 70.0),
                (Some(Rule::Fixed), ValueOptions::Over, 80.0),
            ] {
                assert_eq!(
                    best_points(&pick, rule),
                    points(&pick, Metric::TempHigh, rule, Some(70.0), Some(observed)),
                    "{rule:?} {pick:?}"
                );
            }
        }

        #[test]
        fn points_match_the_oracle() {
            assert_eq!(
                points(
                    &Par,
                    Metric::WindSpeed,
                    Some(Rule::Fixed),
                    Some(10.0),
                    Some(10.0)
                ),
                PAR_POINTS
            );
            assert_eq!(
                points(
                    &Par,
                    Metric::WindSpeed,
                    Some(Rule::Fixed),
                    Some(10.0),
                    Some(11.0)
                ),
                0
            );
            assert_eq!(
                points(
                    &Over,
                    Metric::WindSpeed,
                    Some(Rule::Fixed),
                    Some(10.0),
                    Some(11.0)
                ),
                OVER_OR_UNDER_POINTS
            );
            assert_eq!(
                points(
                    &Over,
                    Metric::WindSpeed,
                    Some(Rule::Fixed),
                    Some(10.0),
                    Some(9.0)
                ),
                0
            );
            assert_eq!(
                points(
                    &Under,
                    Metric::WindSpeed,
                    Some(Rule::Fixed),
                    Some(10.0),
                    Some(9.0)
                ),
                OVER_OR_UNDER_POINTS
            );
            assert_eq!(
                points(
                    &Par,
                    Metric::TempHigh,
                    Some(Rule::Fixed),
                    Some(70.0),
                    Some(70.4)
                ),
                PAR_POINTS
            );
            assert_eq!(
                points(
                    &Over,
                    Metric::TempHigh,
                    Some(Rule::Fixed),
                    Some(70.0),
                    Some(70.4)
                ),
                0
            );
            assert_eq!(
                points(
                    &Over,
                    Metric::TempHigh,
                    Some(Rule::Fixed),
                    Some(70.0),
                    Some(70.5)
                ),
                OVER_OR_UNDER_POINTS
            );
            assert_eq!(
                points(
                    &Under,
                    Metric::TempLow,
                    Some(Rule::Fixed),
                    Some(41.0),
                    Some(40.4)
                ),
                OVER_OR_UNDER_POINTS
            );
            for missing in [
                (None, Some(1.0)),
                (Some(1.0), None),
                (Some(f64::NAN), Some(1.0)),
                (Some(1.0), Some(f64::INFINITY)),
            ] {
                for pick in [Over, Par, Under] {
                    assert_eq!(
                        points(
                            &pick,
                            Metric::TempHigh,
                            Some(Rule::Fixed),
                            missing.0,
                            missing.1
                        ),
                        0
                    );
                    assert_eq!(
                        pick_state(
                            &pick,
                            Metric::TempHigh,
                            Some(Rule::Fixed),
                            missing.0,
                            missing.1
                        ),
                        PickState::Pending
                    );
                }
            }
        }

        #[test]
        fn line_points_match_the_oracle() {
            let line = Some(Rule::Line {
                lower: -1.5,
                upper: 0.5,
            });
            let score = |observed: f64| {
                [Over, Par, Under]
                    .map(|pick| points(&pick, Metric::TempHigh, line, Some(70.0), Some(observed)))
            };
            assert_eq!(score(68.4), [0, 0, LINE_POINTS]);
            assert_eq!(score(68.5), [0, LINE_POINTS, 0]);
            assert_eq!(score(70.5), [0, LINE_POINTS, 0]);
            assert_eq!(score(70.6), [LINE_POINTS, 0, 0]);
            assert_eq!(
                points(&Par, Metric::TempHigh, None, Some(70.0), Some(70.0)),
                0,
                "no band yet, no points"
            );
            assert_eq!(
                pick_state(&Par, Metric::TempHigh, None, Some(70.0), Some(70.0)),
                PickState::Pending
            );
        }

        #[test]
        fn a_line_pick_state_follows_the_miss() {
            use PickState::{LockedIn, OffTrack, OnTrack, Out};
            let line = Some(Rule::Line {
                lower: -2.5,
                upper: 1.5,
            });
            let forecast = Some(70.0);
            let rising = [
                (67.0, [OffTrack, OffTrack, OnTrack]),
                (69.0, [OffTrack, OnTrack, Out]),
                (71.6, [LockedIn, Out, Out]),
            ];
            let falling = [
                (67.0, [Out, Out, LockedIn]),
                (71.0, [Out, OnTrack, OffTrack]),
                (71.6, [OnTrack, OffTrack, OffTrack]),
            ];
            for (metric, cases) in [(Metric::TempHigh, rising), (Metric::TempLow, falling)] {
                for (observed, expected) in cases {
                    for (pick, expected) in [Over, Par, Under].iter().zip(expected) {
                        assert_eq!(
                            pick_state(pick, metric, line, forecast, Some(observed)),
                            expected,
                            "{metric:?} {pick:?} with {observed} observed against 70"
                        );
                    }
                }
            }
        }

        #[test]
        fn a_pick_state_follows_what_the_rest_of_the_window_can_still_do() {
            use PickState::{LockedIn, OffTrack, OnTrack, Out};
            let forecast = Some(70.0);
            let rising: [(f64, [PickState; 3]); 3] = [
                (69.0, [OffTrack, OffTrack, OnTrack]),
                (70.0, [OffTrack, OnTrack, Out]),
                (71.0, [LockedIn, Out, Out]),
            ];
            let falling: [(f64, [PickState; 3]); 3] = [
                (69.0, [Out, Out, LockedIn]),
                (70.0, [Out, OnTrack, OffTrack]),
                (71.0, [OnTrack, OffTrack, OffTrack]),
            ];
            for (metric, cases) in [
                (Metric::TempHigh, rising),
                (Metric::WindSpeed, rising),
                (Metric::TempLow, falling),
            ] {
                for (observed, expected) in cases {
                    for (pick, expected) in [Over, Par, Under].iter().zip(expected) {
                        assert_eq!(
                            pick_state(pick, metric, Some(Rule::Fixed), forecast, Some(observed)),
                            expected,
                            "{metric:?} {pick:?} with {observed} observed against 70"
                        );
                    }
                }
            }
        }

        #[test]
        fn temperature_states_change_at_the_rounding_boundary() {
            use PickState::{LockedIn, OffTrack, OnTrack, Out};
            let state = |pick, metric, observed| {
                pick_state(pick, metric, Some(Rule::Fixed), Some(70.0), Some(observed))
            };
            assert_eq!(state(&Par, Metric::TempHigh, 70.49), OnTrack);
            assert_eq!(state(&Over, Metric::TempHigh, 70.49), OffTrack);
            assert_eq!(state(&Under, Metric::TempHigh, 70.49), Out);
            assert_eq!(state(&Over, Metric::TempHigh, 70.5), LockedIn);
            assert_eq!(state(&Par, Metric::TempHigh, 70.5), Out);
            assert_eq!(state(&Under, Metric::TempHigh, 69.5), Out);
            assert_eq!(state(&Under, Metric::TempHigh, 69.49), OnTrack);
            assert_eq!(state(&Under, Metric::TempLow, 69.5), OffTrack);
            assert_eq!(state(&Under, Metric::TempLow, 69.49), LockedIn);
            assert_eq!(state(&Over, Metric::TempLow, 70.5), OnTrack);
            assert_eq!(state(&Over, Metric::TempLow, 70.49), Out);
            assert_eq!(
                pick_state(
                    &Par,
                    Metric::WindSpeed,
                    Some(Rule::Fixed),
                    Some(10.0),
                    Some(10.0)
                ),
                OnTrack
            );
            assert_eq!(
                pick_state(
                    &Over,
                    Metric::WindSpeed,
                    Some(Rule::Fixed),
                    Some(10.0),
                    Some(10.4)
                ),
                LockedIn
            );
        }

        #[test]
        fn states_agree_with_points() {
            // `Metric::ALL` contains every supported metric.
            for metric in Metric::DEFAULT {
                for observed in [68.0, 69.6, 70.0, 70.3, 70.5, 72.0] {
                    for pick in [Over, Par, Under] {
                        let scored =
                            points(&pick, metric, Some(Rule::Fixed), Some(70.0), Some(observed))
                                > 0;
                        let state = pick_state(
                            &pick,
                            metric,
                            Some(Rule::Fixed),
                            Some(70.0),
                            Some(observed),
                        );
                        let right_now = matches!(state, PickState::LockedIn | PickState::OnTrack);
                        assert_eq!(scored, right_now, "{metric:?} {pick:?} at {observed}");
                    }
                }
            }
        }

        #[test]
        fn equal_scores_share_a_rank() {
            let ranks: Vec<usize> = standings(&[30, 50, 30, 10, 50])
                .iter()
                .map(|standing| standing.rank)
                .collect();
            assert_eq!(ranks, vec![3, 1, 3, 5, 1]);
            assert!(standings(&[]).is_empty());
        }

        #[test]
        fn the_payout_order_breaks_ties_by_the_earlier_entry_id() {
            let early = Uuid::from_u128(1);
            let late = Uuid::from_u128(2);
            let third = Uuid::from_u128(3);
            assert_eq!(
                payout_order(&[(20, late), (20, early), (40, third)]),
                vec![2, 1, 0]
            );
        }

        #[test]
        fn showdown_points_match_oracle_formula_and_double_captain() {
            let band = Some(Rule::Line {
                lower: -1.0,
                upper: 1.0,
            });
            assert_eq!(
                showdown_points(&Par, band, Some(70.0), Some(70.0), false),
                150
            );
            assert_eq!(
                showdown_points(&Par, band, Some(70.0), Some(70.0), true),
                300
            );
            assert_eq!(
                showdown_points(&Par, band, Some(70.0), Some(71.0), false),
                100
            );
            assert_eq!(
                showdown_points(&Over, band, Some(70.0), Some(73.0), false),
                125
            );
            assert_eq!(
                showdown_points(&Over, band, Some(70.0), Some(73.0), true),
                250
            );
            assert_eq!(
                showdown_points(&Over, band, Some(70.0), Some(90.0), false),
                150
            );
            assert_eq!(
                showdown_points(&Under, band, Some(70.0), Some(68.0), false),
                113
            );
            assert_eq!(
                showdown_points(&Over, band, Some(70.0), Some(70.0), true),
                0
            );
            assert_eq!(
                best_points_for(ScoringRules::Showdown, &Over, band, false),
                150
            );
            assert_eq!(
                best_points_for(ScoringRules::Showdown, &Over, band, true),
                300
            );
        }
    }
}

pub use progress::{side, Metric, PickState, Rule, Standing};

#[derive(Debug, Clone)]
pub struct PickProgress {
    pub station_id: String,
    pub metric: Metric,
    pub pick: ValueOptions,
    /// True when this pick is the entry's 2× Captain under Showdown rules.
    pub captain: bool,
    /// Scoring rules used to interpret `points` (Showdown uses integer tenths).
    pub rules: ScoringRules,
    /// What the pick is scored against; `None` until the oracle gives a lines event's band.
    pub rule: Option<Rule>,
    /// What the oracle compares with; fixed once the window opens.
    pub forecast: Option<f64>,
    /// Observed over the window so far: the running high, low or peak wind.
    pub observed: Option<f64>,
    pub state: PickState,
    /// Points if the window ended now; the oracle's once the result is final.
    pub points: u64,
    pub hit: bool,
    /// Hours of the window the observations cover so far, and the window's length.
    pub hours_covered: f64,
    pub hours_total: f64,
}

impl PickProgress {
    /// The most the pick can finish with. Settled picks count what they scored; the rest what a
    /// right pick can score at its ceiling. Under Showdown a `LockedIn` pick can still gain
    /// margin bonus up to the +5.0 cap, so its ceiling stays `best_points_for`.
    pub fn max_points(&self) -> u64 {
        match self.state {
            PickState::Final => self.points,
            PickState::LockedIn
                if !matches!(
                    self.rules,
                    ScoringRules::Showdown | ScoringRules::ShowdownAdjusted
                ) =>
            {
                self.points
            }
            PickState::Out | PickState::Void => 0,
            _ => progress::best_points_for_forecast(
                self.rules,
                &self.pick,
                self.metric,
                self.rule,
                self.forecast,
                self.captain,
            ),
        }
    }
}

#[cfg(test)]
mod precip_phase_tests {
    use super::progress::*;
    use crate::oracle::{ScoringRules, ValueOptions};

    #[test]
    fn precip_phase_option_a_scoring_and_lattice_states() {
        let fixed = Some(Rule::Fixed);
        // Option A: forecast Rain (1.0), observed Rain (1.0) -> 10 pts; upset Snow (3.0) -> 20 pts.
        assert_eq!(
            points(
                &ValueOptions::Rain,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(1.0)
            ),
            OVER_OR_UNDER_POINTS
        );
        assert_eq!(
            points(
                &ValueOptions::Snow,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(3.0)
            ),
            PAR_POINTS
        );
        assert_eq!(
            points(
                &ValueOptions::Rain,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(3.0)
            ),
            0
        );
        assert_eq!(
            best_points_for_forecast(
                ScoringRules::Fixed,
                &ValueOptions::Rain,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                false,
            ),
            OVER_OR_UNDER_POINTS
        );
        assert_eq!(
            best_points_for_forecast(
                ScoringRules::Fixed,
                &ValueOptions::Snow,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                false,
            ),
            PAR_POINTS
        );

        // PhaseLattice transitions: Dry -> Rain -> Mix (absorbing).
        assert_eq!(
            pick_state(
                &ValueOptions::Dry,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(0.0)
            ),
            PickState::OnTrack
        );
        assert_eq!(
            pick_state(
                &ValueOptions::Dry,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(1.0)
            ),
            PickState::Out
        );
        assert_eq!(
            pick_state(
                &ValueOptions::Snow,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(1.0)
            ),
            PickState::Out
        );
        assert_eq!(
            pick_state(
                &ValueOptions::Mix,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(1.0)
            ),
            PickState::OffTrack
        );
        assert_eq!(
            pick_state(
                &ValueOptions::Mix,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(2.0)
            ),
            PickState::LockedIn
        );
        assert_eq!(
            pick_state(
                &ValueOptions::Rain,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(2.0)
            ),
            PickState::Out
        );
    }

    #[test]
    fn within_tolerance_scoring_and_rising_states() {
        let fixed = Some(Rule::Fixed);
        // PrecipAmt: Within(0.1), SnowAmt: Within(0.5).
        assert_eq!(
            points(
                &ValueOptions::Par,
                Metric::PrecipAmt,
                fixed,
                Some(0.50),
                Some(0.58)
            ),
            PAR_POINTS
        );
        assert_eq!(
            points(
                &ValueOptions::Over,
                Metric::PrecipAmt,
                fixed,
                Some(0.50),
                Some(0.65)
            ),
            OVER_OR_UNDER_POINTS
        );
        assert_eq!(
            pick_state(
                &ValueOptions::Over,
                Metric::PrecipAmt,
                fixed,
                Some(0.50),
                Some(0.65)
            ),
            PickState::LockedIn
        );
        assert_eq!(
            pick_state(
                &ValueOptions::Under,
                Metric::PrecipAmt,
                fixed,
                Some(0.50),
                Some(0.45)
            ),
            PickState::Out
        );
        assert_eq!(
            points(
                &ValueOptions::Par,
                Metric::SnowAmt,
                fixed,
                Some(3.0),
                Some(3.4)
            ),
            PAR_POINTS
        );
        assert_eq!(
            points(
                &ValueOptions::Over,
                Metric::SnowAmt,
                fixed,
                Some(3.0),
                Some(3.6)
            ),
            OVER_OR_UNDER_POINTS
        );
    }

    #[test]
    fn precip_phase_scores_under_lines_and_showdown_with_captain() {
        use super::progress::{
            best_points_for_forecast, scored_points, Rule, LINE_POINTS, SHOWDOWN_BASE_TENTHS,
            SHOWDOWN_CAPTAIN_MULTIPLIER, SHOWDOWN_MAX_BONUS_TENTHS,
        };
        let fixed = Some(Rule::Fixed);
        // Forecast Rain (1.0), observed Rain (1.0).
        assert_eq!(
            scored_points(
                ScoringRules::Lines,
                &ValueOptions::Rain,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(1.0),
                false
            ),
            LINE_POINTS
        );
        assert_eq!(
            scored_points(
                ScoringRules::Showdown,
                &ValueOptions::Rain,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(1.0),
                false
            ),
            SHOWDOWN_BASE_TENTHS
        );
        assert_eq!(
            scored_points(
                ScoringRules::Showdown,
                &ValueOptions::Rain,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(1.0),
                true
            ),
            SHOWDOWN_BASE_TENTHS * SHOWDOWN_CAPTAIN_MULTIPLIER
        );
        // Phase upset: Forecast Rain (1.0), observed Snow (3.0) -> 150 tenths (300 captain).
        assert_eq!(
            scored_points(
                ScoringRules::Showdown,
                &ValueOptions::Snow,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(3.0),
                false
            ),
            SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS
        );
        assert_eq!(
            scored_points(
                ScoringRules::Showdown,
                &ValueOptions::Snow,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                Some(3.0),
                true
            ),
            (SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS) * SHOWDOWN_CAPTAIN_MULTIPLIER
        );
        assert_eq!(
            best_points_for_forecast(
                ScoringRules::Showdown,
                &ValueOptions::Rain,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                true
            ),
            SHOWDOWN_BASE_TENTHS * SHOWDOWN_CAPTAIN_MULTIPLIER
        );
        assert_eq!(
            best_points_for_forecast(
                ScoringRules::Showdown,
                &ValueOptions::Snow,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                false
            ),
            SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS
        );
        assert_eq!(
            best_points_for_forecast(
                ScoringRules::Lines,
                &ValueOptions::Snow,
                Metric::PrecipPhase,
                fixed,
                Some(1.0),
                false
            ),
            LINE_POINTS
        );
    }
}
