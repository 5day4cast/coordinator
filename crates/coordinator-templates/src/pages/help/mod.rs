//! How it works: the rules, scoring and statuses the competition pages leave out, so those
//! pages can show just the numbers. The walkthrough is drawn with the entry form's own pieces
//! and styles, so it looks like the form it explains.

use maud::{html, Markup};

use time::{Duration, OffsetDateTime};

use crate::{
    components::{tip_end, RECOVERY_MIRROR_URL},
    format,
    fragments::{
        entry_form::{loop_toggle, pick_row, FORECAST_ICON, SATELLITE_ICON},
        leaderboard::PickMark,
        picks::{example_picks, mark_text, PickView},
    },
    pages::competitions::CompetitionView,
};
use coordinator_core::{
    competition::PayoutTermsQuote,
    leaderboard::{
        progress::{points, LINE_POINTS},
        Metric, Phase, PickProgress, PickState, Rule,
    },
    oracle::{ScoringRules, ValueOptions},
};

/// A numbered marker tying a spot in the walkthrough to its note.
fn callout(number: u8) -> Markup {
    html! { span class="callout" aria-hidden="true" { (number) } }
}

/// `open_advanced` renders "How the tech works" unfolded: links into it say so in
/// their address, since a fragment alone cannot open a `details`.
pub fn help_page(open_advanced: bool) -> Markup {
    help_page_with_terms(open_advanced, None)
}

pub fn help_page_with_terms(
    open_advanced: bool,
    competition_terms: Option<(&CompetitionView, Option<&PayoutTermsQuote>)>,
) -> Markup {
    html! {
        div class="help-page" {
            a class="back-link" href="/competitions" hx-get="/competitions"
              hx-target="#main-content" hx-push-url="true" { "← Lobby" }
            h1 class="title page-title" { "How to play" }
            p class="content" {
                "5day4cast is daily fantasy weather. As in daily fantasy sports, you make picks for a roster of "
                "US cities, then compete on how well your picks match the observed weather."
            }
            ol class="howto-steps" {
                li {
                    strong { "Pick" }
                    span { "Choose Under, In range or Over on NOAA's forecast for every city and category." }
                }
                li {
                    strong { "Lock in" }
                    span { "Pay the entry fee over Lightning before the observation window starts." }
                }
                li {
                    strong { "Watch and win" }
                    span { "Follow the readings live. The top of each pool is paid automatically." }
                }
            }

            nav class="help-contents" aria-label="On this page" {
                a href="#walkthrough" { "Entering" }
                a href="#scoring" { "Under, In range or Over" }
                a href="#readings" { "Readings" }
                a href="#timing" { "Deadlines and results" }
                a href="#statuses" { "Following your picks" }
                a href="#pools" { "Entries and pools" }
                a href="#payouts" { "Paying and payouts" }
                a href="/help?open=advanced#advanced" { "How the tech works" }
            }

            (walkthrough())

            section id="scoring" class="content" {
                h2 { "Under, In range or Over" }
                p {
                    "Each contest lists its cities and weather categories. For each category (high temperature, "
                    "low temperature or sustained wind speed), choose Under, In range or Over."
                }
                ul {
                    li {
                        "Complete every category for every city. The entry page shows the required number of picks "
                        "and checks it before you pay."
                    }
                    li {
                        strong { "The middle choice is a range" } " around the forecast, set from how recent forecasts "
                        "have missed: that airport's own once it has enough history, and all airports' "
                        "together until then. The three choices are about equally likely."
                    }
                    li {
                        strong { "Showdown scoring (default):" } " A right pick scores " strong { "10.0 to 15.0 points" }
                        " in 0.1-point steps — 10.0 base points plus up to 5.0 bonus points for how far Over or Under "
                        "clears the line, or how close In range lands to the center of the band. Star one pick as your "
                        strong { "2× Captain" } " (worth 20.0–30.0 points if right)."
                    }
                    li {
                        strong { "Weekly Survivor Pool:" }
                        " Pick Round 1 and pay once for the whole season. Each week, open My entries and then View season to pick the next round before it locks. "
                        "Pick one forecast in one city and a side. Each side shows the number it needs. Warmer (Windier for wind) wins at that number or more. "
                        "Cooler (Calmer for wind) wins at that number or less. The two numbers sit a little apart, so a reading between them wins for both. "
                        "A wrong pick or a missed week puts you out, unless the season gives you more strikes. A missing reading is a push. "
                        "The last player standing wins, and a season ends early once one is left. If more than one is left at the end, the most right picks wins, then the winning margin. "
                        "A Weekly Streak season plays the same way, except a wrong pick only resets your streak and the longest streak wins."
                    }
                    li {
                        strong { "Classic Lines scoring:" } " Older or Lines-mode contests award a flat " (LINE_POINTS)
                        " points per right pick with no Captain."
                    }
                    li {
                        "The middle range includes both ends, and the reading is compared before rounding: "
                        "with 80.4–83.0°F, 83.0°F is within the range and 83.1°F is above it."
                    }
                    li { "An incorrect pick scores 0. There are no negative points." }
                }
            }

            section id="readings" class="content" {
                h2 { "Readings" }
                ul {
                    li { strong { "High" } ": the highest temperature observed during the window." }
                    li { strong { "Low" } ": the lowest temperature observed during the window." }
                    li { strong { "Peak wind" } ": the highest sustained wind speed observed during the window, in knots." }
                }
                p {
                    "All observations come from NOAA's reports for the airport station named beside each city. "
                    "A full-day competition scores all three categories; a daytime window has highs and wind, "
                    "and a night window has lows and wind."
                }
                p {
                    "The bold forecast values are NOAA's forecasts. They are not adjusted by the historical model. "
                    "The model sets the three pick ranges from past forecast errors. Forecasts help you choose; "
                    "observed weather decides the score."
                }
            }

            section id="timing" class="content" {
                h2 { "Deadlines and results" }
                ul {
                    li {
                        strong { "Submit your picks and finish paying before entries close." }
                        " Observations start at that time, and every entry's picks become public. "
                        "Start times show in your browser's time zone. Duration is the length of the observation window."
                    }
                    li {
                        "While the window is " strong { "live" } ", the leaderboard scores the readings so far "
                        "and can still change."
                    }
                    li {
                        "Once the window ends, the competition is " strong { "awaiting results" } ". "
                        "Stations report hourly, so the final result can arrive later than the observation window's end. "
                        "The oracle signs once the signing time has passed and all required observations are verified. "
                        "If coverage never becomes complete, the contract expires and entrants can recover their funds."
                    }
                    li {
                        "When the oracle signs, the competition is " strong { "final" } ": the leaderboard "
                        "stops changing and payout processing begins."
                    }
                    li {
                        "Tied scores share a rank. If a tie spans the last paid place, the entry submitted "
                        "first is paid."
                    }
                }
            }

            section id="statuses" {
                h2 { "Following your picks" }
                div class="content" {
                    p {
                        "While the window is live, each pick shows the reading so far and the points it would "
                        "score if the window ended now. Highs and winds can only rise and lows can only fall, "
                        "so some picks settle before the window ends. Here is an entry 9 hours into a 24 hour window:"
                    }
                }
                (following_example())
                div class="content" {
                    dl class="help-statuses" {
                        @for (mark, meaning) in [
                            (PickMark::Right, "Right, and nothing left in the window can change it. Chicago's low \
                                has already dropped to 54.1°, under 55.4°F, and lows only fall."),
                            (PickMark::LeaningRight, "Right if the window ended now, but it can still change. \
                                Chicago's high is 74.2° so far, inside 73.4–76.0°F, but it can still rise past 76.0°F."),
                            (PickMark::LeaningWrong, "Wrong if the window ended now, but it can still come right. \
                                New York's high is 70.8° so far and can still rise over 72.0°F."),
                            (PickMark::Wrong, "Wrong, and nothing left in the window can change it. Chicago's \
                                wind has already reached 9.1 kt, so it can't finish under 7.5 kt."),
                        ] {
                            div { dt { span class={ "pick-tag " (mark.class()) } { (mark_text(mark, Phase::Live)) } } dd { (meaning) } }
                        }
                    }
                    p {
                        "Once the window closes, the oracle's own reading decides. When it signs the result, "
                        "each pick is a hit or a miss."
                    }
                }
            }

            section id="pools" class="content" {
                h2 { "Entries and pools" }
                ul {
                    li {
                        strong { "One entry per player." } " Each account enters a competition once, "
                        "unless its page says it allows more."
                    }
                    li {
                        "A competition accepts entries up to its listed limit and splits them into pools of up to 25 "
                        "when entries close. Each pool runs as its own competition, with its own pot and leaderboard."
                    }
                    li {
                        "A pool needs a minimum number of players. The entry page shows the current minimum, "
                        "which can rise when Bitcoin network fees increase."
                    }
                    li {
                        "A competition's page shows how its prizes split. In one that pays two places, a pool of 10 or more "
                        "players pays 70% of its pot to 1st and 30% to 2nd; a smaller pool's winner takes it all."
                    }
                    li { "If a competition or pool doesn't get enough entries, it doesn't run. Funded entries follow the refund process below." }
                }
            }

            section id="payouts" class="content" {
                h2 { "Entry fees and prizes" }
                ul {
                    li {
                        "The entry fee is the total you pay over Lightning. The payment button and invoice show that total."
                    }
                    li {
                        "Prizes are sent automatically to the Lightning Address you confirm when entering. "
                        "If you use invoice payouts, submit a Lightning invoice on the Payouts page. "
                        "The entry page tells you where prizes and refunds will go before you pay."
                    }
                    li {
                        "If a competition doesn't run, its funded entry payments are refunded to the Lightning "
                        "Address confirmed when entering. Refund processing starts after the escrow's refund "
                        "time; cancellation does not return the payment immediately. "
                        "Refunds return the escrow amount minus the refund swap fee."
                    }
                    li {
                        strong { "Self-custody recovery: " }
                        "If the site is ever unavailable or a contract doesn't settle cooperatively, you can "
                        "recover your funds directly from the "
                        a href="/recover" { "Recover funds" }
                        " page (also mirrored independently at "
                        a href=(RECOVERY_MIRROR_URL)
                          target="_blank" rel="noopener noreferrer" {
                            "5day4cast.github.io/coordinator"
                        }
                        ")."
                    }
                }
            }

            section id="advanced" class="content" {
                details open[open_advanced] {
                    summary { h2 class="is-inline" { "How the tech works" } }
                    h3 id="where-your-sats-go" { "Entry fees and the prize pool" }
                    p {
                        "Your entry fee includes the costs of running and settling the competition. "
                        "The Prizes amount shows what a winner receives. For a queued competition, "
                        "that prize grows as more players join its pool."
                    }
                    h3 { "The network underneath" }
                    ul {
                        li {
                            "You pay and are paid over the Lightning Network, so payments settle in seconds "
                            "without waiting for a block."
                        }
                        li {
                            "Behind it, entry fees are held in escrow on Arkade, a Bitcoin layer that batches "
                            "many payments into one on-chain transaction, and each competition's pot is funded "
                            "in one batch."
                        }
                    }
                    h3 { "The contract" }
                    ul {
                        li {
                            "Every entry in a competition is locked into one Bitcoin contract (a DLC). The "
                            a href="https://www.4casttruth.win/" target="_blank" rel="noopener" { "4cast Truth oracle" }
                            " signs the final readings, and that signature is what unlocks the winners' payouts."
                        }
                        li {
                            "A Keymeld enclave co-signs the contract for you, so you don't need to stay online "
                            "during the competition. Your wallet checks the enclave before it trusts it."
                        }
                        li {
                            "If the result is never settled cooperatively, entrants can reclaim their funds "
                            "on-chain after a timelock using the "
                            a href="/recover" { "Recover funds page" }
                            " or the "
                            a href=(RECOVERY_MIRROR_URL)
                              target="_blank" rel="noopener noreferrer" {
                                "independent GitHub Pages mirror"
                            }
                            ". Follow the entry page's “How your entry is held and paid” "
                            "link to see that competition's timelock and fee cap."
                        }
                    }
                    @if let Some((competition, terms)) = competition_terms {
                        h3 { "This competition's payment terms" }
                        p { a href=(competition.url()) { "Back to this competition" } }
                        @if terms.is_none() {
                            p { "Payment terms are unavailable. Try again shortly." }
                        }
                        (payment_terms(competition, terms))
                    }
                    p id="keymeldTrust" class="is-hidden" {}
                }
            }
        }
    }
}

/// An entry form as it looks, inert, with numbered notes.
fn walkthrough() -> Markup {
    let line = |lower, upper| Some(Rule::Line { lower, upper });
    html! {
        section id="walkthrough" {
            h2 class="title is-4" { "Selection process" }
            p class="content" {
                "Choose one range for each weather category shown. In the example below, a High pick of Under 73.4°F "
                "scores only if the highest observed temperature stays below 73.4°F for the entire window. "
                "A Low pick of In range 55.4–59.0°F scores when the lowest observation falls within that range, "
                "including either boundary. A Peak wind pick of Over 9.5 knots scores if the highest sustained wind exceeds 9.5 knots."
            }
            div class="help-walkthrough" {
                figure class="help-shot entry-form" inert aria-label="An example entry form" {
                    dl class="entry-facts" {
                        div class="fact-lock" {
                            dt { "Locks in" (callout(1)) }
                            dd { span class="pixel lock-clock" { "04:59:59" } }
                        }
                        div { dt { "Duration" (callout(2)) } dd { "24 hours" } }
                        div { dt { "Entry fee" (callout(3)) } dd { "5,587 sats" } }
                        div {
                            dt { "1st wins" (callout(4)) }
                            dd { "30,000 sats" span class="fact-note prize-note" { "Ties go to the earliest entry" } }
                        }
                        div {
                            dt { "Seats" }
                            dd { span class="seat-meter" { meter min="0" max="6" value="4" {} span class="seat-text" { "4 of 6" } } }
                        }
                    }
                    fieldset class="station-picks" {
                        legend class="station-head" {
                            span class="station-city" { "Chicago, IL" }
                            span class="station-source" {
                                "NOAA forecast · " span class="station-code" { "KORD" }
                                (tip_end("Measured at Chicago O'Hare International (KORD)."))
                                (callout(5))
                            }
                        }
                        div class="station-strip" {
                            (loop_toggle("helpLoop", "Satellite", SATELLITE_ICON))
                            (loop_toggle("helpForecast", "Forecast", FORECAST_ICON))
                            (callout(6))
                        }
                        div class="station-rows" {
                            div class="help-pick" {
                                (pick_row("KORD", Metric::TempHigh, Some(77.0), line(-3.6, -1.0)))
                                (callout(7))
                            }
                            // Note 8 is drawn beside this row's arrow (help.css).
                            div class="help-arrow" {
                                (pick_row("KORD", Metric::TempLow, Some(55.0), line(0.4, 4.0)))
                            }
                            (pick_row("KORD", Metric::WindSpeed, Some(7.0), line(0.5, 2.5)))
                        }
                    }
                    div class="entry-panel" {
                        div class="entry-panel-head" {
                            h2 { "Your entry" }
                            span class="pick-count" { "0 of 6" }
                        }
                        div class="pick-meter" aria-hidden="true" { @for _ in 0..6 { i {} } }
                        div class="entry-submit" {
                            button type="button" class="button is-primary is-medium is-fullwidth" aria-disabled="true" {
                                "Lock in 6 picks · 5,587 sats" (callout(9))
                            }
                        }
                    }
                }
                ol class="help-callouts content" {
                    li { "The deadline. Picks lock when the observation window starts." }
                    li {
                        "How long the observation window runs once picks lock. Every reading in it counts, "
                        "so a 24 hour contest scores the whole day's high, low and peak wind."
                    }
                    li { "The total you pay. The invoice and payment button show the same entry fee." }
                    li { "What first place wins once the result is final." }
                    li {
                        "KORD is the code of the airport weather station. NOAA's forecasts are for this station, "
                        "and its readings are what your picks are scored on. The ? beside it names the airport."
                    }
                    li {
                        "Satellite plays the last 4 hours of satellite images around the city. Its tabs switch "
                        "between eight views, and About says what each one shows and which picks it helps with. "
                        "Forecast shows NOAA's hourly forecast for it."
                    }
                    li {
                        "Your pick, bottom to top: Under 73.4°F, In range 73.4–76.0°F (both ends included), or Over 76.0°F. "
                        "Choose one range in every row."
                    }
                    li {
                        "The arrow beside each thermometer marks where NOAA's forecast falls against the three ranges. "
                        "The ranges come from how past forecasts missed, so the forecast can sit outside In range, "
                        "as the 55°F low does here."
                    }
                    li {
                        "Your entry counts your picks. Once every row has one, pay the Lightning invoice and you're in. "
                        "Your picks show on the leaderboard once entries close."
                    }
                }
            }
        }
    }
}

/// A live entry's picks as the picks dialog shows them, inert: one in each state the section
/// explains, on the walkthrough's ranges.
fn following_example() -> Markup {
    let pick = |station: &str,
                metric: Metric,
                choice: ValueOptions,
                forecast: f64,
                (lower, upper): (f64, f64),
                observed: f64,
                state: PickState| {
        let rule = Some(Rule::Line { lower, upper });
        let points = points(&choice, metric, rule, Some(forecast), Some(observed));
        PickProgress {
            station_id: station.into(),
            metric,
            pick: choice,
            captain: false,
            rules: ScoringRules::Lines,
            rule,
            forecast: Some(forecast),
            observed: Some(observed),
            state,
            points,
            hit: points > 0,
            hours_covered: 9.4,
            hours_total: 24.0,
        }
    };
    let picks = [
        pick(
            "KORD",
            Metric::TempHigh,
            ValueOptions::Par,
            77.0,
            (-3.6, -1.0),
            74.2,
            PickState::OnTrack,
        ),
        pick(
            "KORD",
            Metric::TempLow,
            ValueOptions::Under,
            55.0,
            (0.4, 4.0),
            54.1,
            PickState::LockedIn,
        ),
        pick(
            "KORD",
            Metric::WindSpeed,
            ValueOptions::Under,
            7.0,
            (0.5, 2.5),
            9.1,
            PickState::Out,
        ),
        pick(
            "KJFK",
            Metric::TempHigh,
            ValueOptions::Over,
            73.0,
            (-3.6, -1.0),
            70.8,
            PickState::OffTrack,
        ),
    ];
    let views: Vec<PickView> = picks
        .iter()
        .map(|pick| PickView {
            pick,
            station_name: Some(match pick.station_id.as_str() {
                "KORD" => "Chicago/O'Hare International, IL".into(),
                _ => "New York/JFK International, NY".into(),
            }),
        })
        .collect();
    let now = OffsetDateTime::now_utc();
    html! {
        figure class="help-shot picks-detail" inert aria-label="An example entry's picks while its window is live" {
            (example_picks("9c1e4a7f3b8d2e6a", &views, Phase::Live, Some(now - Duration::minutes(1)), now))
        }
    }
}

fn payment_terms(competition: &CompetitionView, terms: Option<&PayoutTermsQuote>) -> Markup {
    let queue = competition.queue.queued();
    html! {
        ul {
            li {
                "Your picks and ticket are locked into a Bitcoin contract with the other entries"
                @if queue.is_some() { " in your pool" }
                ". "
                "A Keymeld enclave signs it for you, so you don't need to stay online."
            }
            @if let Some(terms) = terms {
                li {
                    "If the result is never settled cooperatively, entrants can reclaim funds on-chain after "
                    (terms.relative_locktime_block_delta) " blocks (about "
                    (format::duration(time::Duration::minutes(i64::from(terms.relative_locktime_block_delta) * 10)))
                    ")."
                }
                li { "On-chain fees for the contract are capped at " (terms.max_fee_rate_sat_vb) " sat/vB." }
                li {
                    "Winner shares by rank: "
                    @for (place, (percent, _)) in competition.prizes().iter().enumerate() {
                        @if place > 0 { ", " }
                        (percent) "%"
                    }
                    ". A tie at the last paid place is broken the way the oracle ranks entries."
                }
                @if !terms.enabled {
                    li {
                        "This older competition has no payout escrow: collecting winnings by invoice "
                        "reveals the entry's keys before payment, and payment is not guaranteed."
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_into_the_folded_section_open_it() {
        let folded = help_page(false).into_string();
        assert!(folded.contains("<details>"), "{folded}");
        assert!(folded.contains(r##"href="/help?open=advanced#advanced""##));
        assert!(folded.contains(r#"<h3 id="where-your-sats-go">"#));

        let unfolded = help_page(true).into_string();
        assert!(unfolded.contains("<details open>"), "{unfolded}");
    }

    #[test]
    fn the_walkthrough_uses_the_real_pick_buttons_and_does_nothing() {
        let html = help_page(false).into_string();
        assert!(html.contains(r#"class="help-shot entry-form" inert"#));
        assert!(
            html.contains(r#"aria-label="Under 73.4°F""#)
                && html.contains(r#"aria-label="73.4–76.0°F""#)
                && html.contains(r#"aria-label="Over 76.0°F""#)
        );
        // Nothing the live form's script looks for, and the example picks never refresh.
        assert!(!html.contains("entryForm") && !html.contains("submitEntry"));
        assert!(!html.contains(crate::fragments::picks::LIVE_REFRESH));
    }

    #[test]
    fn the_help_uses_current_examples_and_explains_forecast_provenance() {
        let html = help_page(false).into_string();
        assert!(!html.contains("<video") && !html.contains("Pick as many"));
        assert!(html.contains("bold forecast values are NOAA"));
        assert!(html.contains("There are no negative points"));
    }

    /// How much history a Par range is fitted on is the oracle's setting, and an airport with
    /// too little of its own uses every airport's: the help names no number of days.
    #[test]
    fn par_is_explained_without_a_number_of_days() {
        let html = help_page(false).into_string().replace("&#39;", "'");
        assert!(html.contains("that airport's own once it has enough history"));
        assert!(html.contains("all airports' together until then"));
        assert!(!html.contains("60 days"), "{html}");
    }

    #[test]
    fn every_section_the_forms_link_to_is_here() {
        let html = help_page(false).into_string();
        for id in [
            "walkthrough",
            "scoring",
            "readings",
            "timing",
            "statuses",
            "pools",
            "payouts",
            "advanced",
        ] {
            assert!(html.contains(&format!(r#"id="{id}""#)), "{id}");
        }
        assert!(html.contains("highest sustained wind speed"));
        assert!(html.contains("An incorrect pick scores 0"));
        assert!(html.contains(r#"<a href="/recover">Recover funds page</a>"#));
        assert!(html.contains(RECOVERY_MIRROR_URL));
    }
}
