use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    Extension, Json,
};
use axum_extra::extract::Form;
use log::{error, info};
use maud::Markup;
use serde::Deserialize;
use time::{OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::{
    api::{admin_auth::AdminCsrf, routes::name_competition},
    domain::COMPETITION_NAME_LENGTH,
    infra::{
        admin_weather::{Filters, Window},
        bitcoin::SendOptions,
    },
    startup::AppState,
    templates::{
        admin::{
            dashboard::{competition_error, competition_success},
            wallet::{
                fee_estimates_rows, send_error, send_success, wallet_balance_section,
                wallet_outputs_rows, wallet_page, WalletBalance, WalletOutput,
            },
        },
        layouts::admin::{admin_base, AdminNav, AdminPageConfig},
    },
};

/// Helper to render a fragment or wrap it in the admin base layout for direct navigation.
pub(super) fn render_admin_fragment(
    headers: &HeaderMap,
    state: &AppState,
    csrf: &AdminCsrf,
    title: &str,
    active: AdminNav,
    content: Markup,
) -> Html<String> {
    let is_htmx = headers.get("HX-Request").is_some();

    if is_htmx {
        Html(content.into_string())
    } else {
        let config = AdminPageConfig {
            title,
            active: Some(active),
            api_base: &state.private_url,
            oracle_base: &state.oracle_url,
            explorer_url: &state.explorer_url,
            network: &state.network,
            csrf_token: csrf.0.as_deref(),
        };
        Html(admin_base(&config, content).into_string())
    }
}

/// Weather discovery is rendered on the server. The filters are ordinary GET parameters.
pub async fn admin_page_handler(
    State(state): State<Arc<AppState>>,
    Extension(csrf): Extension<AdminCsrf>,
    Query(filters): Query<Filters>,
    headers: HeaderMap,
) -> Html<String> {
    admin_discovery(&state, &csrf, &headers, &filters).await
}

pub async fn admin_competition_fragment(
    State(state): State<Arc<AppState>>,
    Extension(csrf): Extension<AdminCsrf>,
    Query(filters): Query<Filters>,
    headers: HeaderMap,
) -> Html<String> {
    admin_discovery(&state, &csrf, &headers, &filters).await
}

async fn admin_discovery(
    state: &Arc<AppState>,
    csrf: &AdminCsrf,
    headers: &HeaderMap,
    filters: &Filters,
) -> Html<String> {
    let content = match filters.window(OffsetDateTime::now_utc()) {
        Ok(window) => {
            let data = state.admin_weather.read(window.clone()).await;
            let snapshot = data.snapshot();
            crate::templates::admin::discovery::discovery(
                filters,
                &window,
                &snapshot,
                &state.network,
                state.coordinator.max_winning_places(),
            )
        }
        Err(error) => {
            maud::html! { main.admin-workspace { h1 { "Check the discovery filters" } p { (error) } a href="/admin/competition" { "Start again" } } }
        }
    };
    render_admin_fragment(
        headers,
        state,
        csrf,
        "Weather discovery",
        AdminNav::Discover,
        content,
    )
}

/// The discovery map, loaded after the discovery page. It reads the same cached
/// discovery as the page and is sent gzipped; a browser holding the current map
/// revalidates its ETag instead of downloading it again.
pub async fn admin_competition_map(
    State(state): State<Arc<AppState>>,
    Extension(csrf): Extension<AdminCsrf>,
    Query(filters): Query<Filters>,
    headers: HeaderMap,
) -> Response {
    let window = match filters.window(OffsetDateTime::now_utc()) {
        Ok(window) => window,
        Err(error) => {
            let content = maud::html! { p.notice { (error) } };
            return render_admin_fragment(
                &headers,
                &state,
                &csrf,
                "Station map",
                AdminNav::Discover,
                content,
            )
            .into_response();
        }
    };
    let data = state.admin_weather.read(window.clone()).await;
    let Some(latest) = data.latest else {
        let content = maud::html! { p.notice role="status" { "The map appears when the discovery results are ready." } };
        return render_admin_fragment(
            &headers,
            &state,
            &csrf,
            "Station map",
            AdminNav::Discover,
            content,
        )
        .into_response();
    };
    let usable = latest.age().as_secs() <= 900;
    let standalone = headers.get("HX-Request").is_none();
    let tag = map_tag(&filters, latest.fetched_at, usable, standalone);
    let revalidate = [
        (header::ETAG, tag.clone()),
        (header::CACHE_CONTROL, "private, no-cache".to_owned()),
        (header::VARY, "HX-Request".to_owned()),
    ];
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|candidate| candidate.trim() == tag))
    {
        return (StatusCode::NOT_MODIFIED, revalidate).into_response();
    }
    let content = match filters.select(&latest.value) {
        Ok(candidates) => crate::templates::admin::weather_map::weather_map(
            &candidates,
            &filters,
            &window,
            usable,
            standalone,
        ),
        Err(error) => maud::html! { p.notice role="alert" { (error) } },
    };
    let content = if standalone {
        maud::html! { main.admin-workspace { (content) } }
    } else {
        content
    };
    (
        revalidate,
        render_admin_fragment(
            &headers,
            &state,
            &csrf,
            "Station map",
            AdminNav::Discover,
            content,
        ),
    )
        .into_response()
}

/// Names one rendering of the map: the filters, the discovery it was drawn from,
/// whether stations can be selected, and whether it is the page or the fragment.
fn map_tag(
    filters: &Filters,
    fetched_at: OffsetDateTime,
    usable: bool,
    standalone: bool,
) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!("{filters:?}").hash(&mut hasher);
    fetched_at.unix_timestamp_nanos().hash(&mut hasher);
    usable.hash(&mut hasher);
    standalone.hash(&mut hasher);
    format!("\"map-{:016x}\"", hasher.finish())
}

/// Admin wallet page (full page for direct navigation, fragment for HTMX)
pub async fn admin_wallet_fragment(
    State(state): State<Arc<AppState>>,
    Extension(csrf): Extension<AdminCsrf>,
    headers: HeaderMap,
) -> Html<String> {
    let overview = state.coordinator.admin_wallet_overview().await;
    let content = wallet_page(&state.network, &overview);
    render_admin_fragment(
        &headers,
        &state,
        &csrf,
        "Node & wallets",
        AdminNav::Wallet,
        content,
    )
}

/// Wallet balance fragment (for HTMX refresh)
pub async fn admin_wallet_balance_fragment(State(state): State<Arc<AppState>>) -> Html<String> {
    let balance = fetch_balance(&state)
        .await
        .inspect_err(|e| error!("Failed to fetch wallet balance: {e}"))
        .unwrap_or(WalletBalance {
            confirmed: 0,
            unconfirmed: 0,
        });
    Html(wallet_balance_section(&balance).into_string())
}

/// Wallet address fragment (returns just the new address text)
pub async fn admin_wallet_address_fragment(State(state): State<Arc<AppState>>) -> String {
    fetch_address(&state)
        .await
        .inspect_err(|e| error!("Failed to fetch wallet address: {e}"))
        .unwrap_or_default()
}

/// Fee estimates table rows fragment
pub async fn admin_fee_estimates_fragment(State(state): State<Arc<AppState>>) -> Html<String> {
    let estimates = state
        .bitcoin
        .get_estimated_fee_rates()
        .await
        .inspect_err(|e| error!("Failed to fetch fee estimates: {e}"))
        .unwrap_or_default();
    Html(fee_estimates_rows(&estimates).into_string())
}

/// Wallet outputs table rows fragment
pub async fn admin_wallet_outputs_fragment(State(state): State<Arc<AppState>>) -> Html<String> {
    let outputs = fetch_outputs(&state)
        .await
        .inspect_err(|e| error!("Failed to fetch wallet outputs: {e}"))
        .unwrap_or_default();
    Html(wallet_outputs_rows(&outputs).into_string())
}

/// Form data for creating a competition
#[derive(Debug, Deserialize)]
pub struct CreateCompetitionForm {
    pub history_days: Option<u32>,
    pub id: Uuid,
    /// Shown in place of its cities; one is chosen from the stations' region when empty.
    #[serde(default)]
    pub name: Option<String>,
    pub signing_date: String,
    pub start_observation_date: String,
    pub end_observation_date: String,
    pub total_allowed_entries: usize,
    pub entry_fee: usize,
    /// A percentage with up to two decimals, such as 2.5.
    pub coordinator_fee_percentage: String,
    pub number_of_places_win: usize,
    #[serde(default)]
    pub locations: Vec<String>,
    #[serde(default)]
    pub relative_locktime_block_delta: Option<u16>,
    /// `lines` or `fixed`; lines when absent.
    #[serde(default)]
    pub scoring_rules: Option<String>,
    /// Optional explicit list of scored metrics (e.g. `precip_amt`, `snow_amt`, `precip_phase`).
    #[serde(default)]
    pub scoring_fields: Vec<String>,
    /// Set to create a queued competition: no seat count, pools formed when registration closes.
    #[serde(default)]
    pub queued: Option<String>,
    /// A queued competition's smallest pool.
    #[serde(default)]
    pub min_players: Option<usize>,
    /// A queued competition's largest pool.
    #[serde(default)]
    pub max_pool_size: Option<usize>,
    /// A queued competition's entry cap.
    #[serde(default)]
    pub max_entries: Option<u32>,
    /// How many entries one player may make; one if unset.
    #[serde(default)]
    pub max_entries_per_player: Option<u32>,
    /// Picks per entry; every metric at every station when empty. Text, so a value that does not
    /// parse is said plainly rather than refused by the extractor.
    #[serde(default)]
    pub number_of_values_per_entry: Option<String>,
    /// Streak mode: number of weekly rounds (default 12).
    #[serde(default)]
    pub streak_total_rounds: Option<u32>,
    /// Streak mode: cadence in days per round (default 7).
    #[serde(default)]
    pub streak_round_interval_days: Option<u64>,
    /// Streak mode: 1 = 1-Strike Survivor (default), 2 = 2-Strike Mulligan, 0 = Streak Reset.
    #[serde(default)]
    pub streak_strikes_allowed: Option<u32>,
}

/// The picks each entry makes: `value` as typed, or all `stations × metrics` when it is empty.
fn picks_per_entry(value: Option<&str>, stations: usize, metrics: usize) -> Result<usize, String> {
    let all = stations * metrics;
    let picks = match value.map(str::trim).filter(|value| !value.is_empty()) {
        None => return Ok(all),
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| format!("Picks per entry must be a whole number, not {value:?}"))?,
    };
    if !(1..=all).contains(&picks) {
        return Err(format!(
            "Picks per entry must be between 1 and {all}: {stations} station{} × {metrics} weather categories",
            if stations == 1 { "" } else { "s" }
        ));
    }
    Ok(picks)
}

/// Handle competition creation from HTMX form
pub async fn admin_create_competition_handler(
    State(state): State<Arc<AppState>>,
    Form(form): Form<CreateCompetitionForm>,
) -> Html<String> {
    if state.coordinator.settle_only() {
        return Html(
            competition_error(
                "The coordinator is in settle-only mode: it creates no competition until the \
                 mode is turned off",
            )
            .into_string(),
        );
    }
    // Parse dates
    let signing_date = match OffsetDateTime::parse(
        &form.signing_date,
        &time::format_description::well_known::Rfc3339,
    ) {
        Ok(dt) => dt.to_offset(UtcOffset::UTC),
        Err(e) => {
            return Html(competition_error(&format!("Invalid signing date: {}", e)).into_string())
        }
    };

    let start_observation_date = match OffsetDateTime::parse(
        &form.start_observation_date,
        &time::format_description::well_known::Rfc3339,
    ) {
        Ok(dt) => dt.to_offset(UtcOffset::UTC),
        Err(e) => {
            return Html(competition_error(&format!("Invalid start date: {}", e)).into_string())
        }
    };

    let end_observation_date = match OffsetDateTime::parse(
        &form.end_observation_date,
        &time::format_description::well_known::Rfc3339,
    ) {
        Ok(dt) => dt.to_offset(UtcOffset::UTC),
        Err(e) => {
            return Html(competition_error(&format!("Invalid end date: {}", e)).into_string())
        }
    };

    let name = form
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    if name
        .as_ref()
        .is_some_and(|name| name.chars().count() > COMPETITION_NAME_LENGTH)
    {
        return Html(
            competition_error(&format!(
                "Keep the name to {COMPETITION_NAME_LENGTH} characters"
            ))
            .into_string(),
        );
    }

    // Validate at least 1 location is selected
    if form.locations.is_empty() {
        return Html(competition_error("At least 1 location must be selected").into_string());
    }

    let Some(shape) = crate::domain::WindowShape::of(start_observation_date, end_observation_date)
    else {
        return Html(competition_error(crate::domain::WindowShape::RULE).into_string());
    };
    let explicit_fields: Vec<String> = form
        .scoring_fields
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let requested_metrics: Vec<coordinator_core::leaderboard::Metric> =
        if explicit_fields.is_empty() {
            shape.metrics().to_vec()
        } else {
            let mut parsed = Vec::new();
            for field in &explicit_fields {
                let Some(metric) = coordinator_core::leaderboard::Metric::from_id(field) else {
                    return Html(
                        competition_error(&format!("Unsupported weather metric: {field}"))
                            .into_string(),
                    );
                };
                if !parsed.contains(&metric) {
                    parsed.push(metric);
                }
            }
            parsed
        };
    let has_precip_or_snow = requested_metrics.iter().any(|m| m.is_precip_or_snow());
    let number_of_values_per_entry = match picks_per_entry(
        form.number_of_values_per_entry.as_deref(),
        form.locations.len(),
        requested_metrics.len(),
    ) {
        Ok(picks) => picks,
        Err(error) => return Html(competition_error(&error).into_string()),
    };

    if form.locations.len() > 50 {
        return Html(competition_error("Select no more than 50 stations").into_string());
    }
    {
        if start_observation_date <= OffsetDateTime::now_utc()
            || end_observation_date <= start_observation_date
        {
            return Html(
                competition_error("Choose a future, ordered observation window").into_string(),
            );
        }
        let window = Window {
            history_days: form.history_days.unwrap_or(3),
            start: start_observation_date,
            end: end_observation_date,
        };
        match state.admin_weather.eligible(&window).await {
            Ok(stations) if form.locations.iter().all(|id| stations.iter().any(|s| &s.station.station_id == id)) => {},
            Ok(_) => return Html(competition_error("A selected station is no longer eligible or lacks forecast coverage through this window. Refresh discovery and review the selection.").into_string()),
            Err(_) => return Html(competition_error("The oracle could not verify current station eligibility. Retry after discovery refreshes.").into_string()),
        }
        if has_precip_or_snow {
            let metric_ids: Vec<String> = requested_metrics
                .iter()
                .map(|m| m.id().to_owned())
                .collect();
            match state
                .admin_weather
                .window_compatibility(
                    &form.locations,
                    start_observation_date,
                    end_observation_date,
                    &metric_ids,
                )
                .await
            {
                Ok(report) => {
                    let bad: Vec<String> = form
                        .locations
                        .iter()
                        .filter_map(|station_id| {
                            let reasons = report.incompatibility_reasons(station_id, &metric_ids);
                            (!reasons.is_empty())
                                .then(|| format!("{station_id} ({})", reasons.join("; ")))
                        })
                        .collect();
                    if !bad.is_empty() {
                        return Html(
                            competition_error(&format!(
                                "Selected stations are not compatible with the requested precipitation/snowfall metrics: {}",
                                bad.join(", ")
                            ))
                            .into_string(),
                        );
                    }
                }
                Err(_) => {
                    return Html(
                        competition_error(
                            "The oracle could not verify precipitation/snowfall window compatibility. Retry shortly.",
                        )
                        .into_string(),
                    );
                }
            }
        }
    }

    let max_entries_per_player = form
        .max_entries_per_player
        .unwrap_or(crate::domain::ONE_ENTRY_PER_PLAYER);

    let coordinator_fee =
        match crate::domain::CoordinatorFee::parse_percent(&form.coordinator_fee_percentage) {
            Ok(fee) => fee,
            Err(error) => return Html(competition_error(&error.to_string()).into_string()),
        };

    let scoring_rules = match form
        .scoring_rules
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        None => crate::infra::oracle::ScoringRules::Showdown,
        Some(text) => match crate::infra::oracle::ScoringRules::parse(text) {
            Some(rules) => rules,
            None => {
                return Html(
                    competition_error("Scoring must be showdown, streak, lines, or fixed")
                        .into_string(),
                )
            }
        },
    };

    let (end_observation_date, signing_date, number_of_values_per_entry, streak) =
        if scoring_rules.is_streak() {
            let total_rounds = form.streak_total_rounds.unwrap_or(12);
            let interval_days = form.streak_round_interval_days.unwrap_or(7);
            let round_interval_secs = interval_days.saturating_mul(86_400);
            let strikes_allowed = form.streak_strikes_allowed.unwrap_or(1);
            let season_secs = i64::from(total_rounds)
                .saturating_mul(i64::try_from(round_interval_secs).unwrap_or(i64::MAX));
            let streak_end = start_observation_date + time::Duration::seconds(season_secs);
            let streak_signing = streak_end + time::Duration::hours(3);
            (
                streak_end,
                streak_signing,
                1usize,
                Some(crate::infra::oracle::StreakConfig {
                    total_rounds,
                    round_interval_secs,
                    observation_window_secs: 86_400,
                    strikes_allowed,
                    pick_mode: crate::infra::oracle::StreakPickMode::AvoidTail,
                }),
            )
        } else {
            let required_signing =
                if requested_metrics.contains(&coordinator_core::leaderboard::Metric::SnowAmt) {
                    end_observation_date + time::Duration::hours(6)
                } else if has_precip_or_snow {
                    end_observation_date + time::Duration::hours(2)
                } else {
                    signing_date
                };
            (
                end_observation_date,
                signing_date.max(required_signing),
                number_of_values_per_entry,
                None,
            )
        };

    let scoring_fields = (!explicit_fields.is_empty()).then_some(explicit_fields);

    if form
        .queued
        .as_deref()
        .is_some_and(|queued| !queued.is_empty() && queued != "false")
    {
        // Pools score showdown (or streak/lines); pools of ten or more pay the places asked for, smaller ones one.
        let request = crate::domain::CreateQueuedCompetition {
            id: form.id,
            signing_date,
            start_observation_date,
            end_observation_date,
            locations: form.locations,
            number_of_values_per_entry,
            entry_fee: form.entry_fee,
            coordinator_fee,
            relative_locktime_block_delta: form.relative_locktime_block_delta,
            min_players: form
                .min_players
                .unwrap_or(crate::domain::DEFAULT_MIN_PLAYERS),
            max_pool_size: form
                .max_pool_size
                .unwrap_or(coordinator_escrow::pools::MAX_POOL_PLAYERS),
            max_entries: form.max_entries,
            max_entries_per_player,
            number_of_places_win: form.number_of_places_win,
            scoring_rules: Some(scoring_rules),
            scoring_fields,
            streak,
        };
        return match state.coordinator.create_queued_competition(request).await {
            Ok(competition) => {
                state.leaderboards.warm(&competition);
                name_competition(&state, &competition, name).await;
                Html(competition_success(&competition.id).into_string())
            }
            Err(e) => Html(competition_error(&e.to_string()).into_string()),
        };
    }

    // Calculate total pool
    let Some(total_competition_pool) = form.entry_fee.checked_mul(form.total_allowed_entries)
    else {
        return Html(
            competition_error("Total competition pool exceeds the supported amount").into_string(),
        );
    };

    // Create the competition via the coordinator
    let create_event = crate::domain::CreateEvent {
        id: form.id,
        signing_date,
        start_observation_date,
        end_observation_date,
        locations: form.locations,
        number_of_values_per_entry,
        number_of_places_win: form.number_of_places_win,
        total_allowed_entries: form.total_allowed_entries,
        entry_fee: form.entry_fee,
        coordinator_fee,
        total_competition_pool,
        relative_locktime_block_delta: form.relative_locktime_block_delta,
        unlisted: false,
        scoring_rules: Some(scoring_rules),
        scoring_fields,
        max_entries_per_player,
        contract_options: None,
        streak,
    };

    match state.coordinator.create_competition(create_event).await {
        Ok(competition) => {
            // Its entry form reads forecasts from the cache; fill it before anyone opens it.
            state.leaderboards.warm(&competition);
            name_competition(&state, &competition, name).await;
            Html(competition_success(&competition.id).into_string())
        }
        Err(e) => Html(competition_error(&e.to_string()).into_string()),
    }
}

/// Form data for sending bitcoin
#[derive(Debug, Deserialize)]
pub struct SendBitcoinForm {
    pub address_to: String,
    pub amount: Option<u64>,
    pub max_fee: Option<u64>,
}

/// Handle send bitcoin from HTMX form
pub async fn admin_send_bitcoin_handler(
    State(state): State<Arc<AppState>>,
    Form(form): Form<SendBitcoinForm>,
) -> Html<String> {
    let send_options = SendOptions {
        address_to: form.address_to,
        address_from: None,
        amount: form.amount,
        max_fee: form.max_fee,
    };

    match state.bitcoin.send_to_address(send_options, vec![]).await {
        Ok(txid) => Html(send_success(&txid.to_string()).into_string()),
        Err(e) => Html(send_error(&e.to_string()).into_string()),
    }
}

// Helper functions

async fn fetch_balance(state: &AppState) -> Result<WalletBalance, anyhow::Error> {
    let balance = state.bitcoin.get_balance().await?;
    Ok(WalletBalance {
        confirmed: balance.confirmed.to_sat(),
        unconfirmed: balance.unconfirmed.to_sat(),
    })
}

async fn fetch_address(state: &AppState) -> Result<String, anyhow::Error> {
    let address = state.bitcoin.get_next_address().await?;
    Ok(address.to_string())
}

async fn fetch_outputs(state: &AppState) -> Result<Vec<WalletOutput>, anyhow::Error> {
    let outputs = state.bitcoin.get_outputs().await?;
    Ok(outputs
        .into_iter()
        .map(|o| WalletOutput {
            outpoint: o.outpoint.to_string(),
            txout: crate::templates::admin::wallet::TxOut {
                value: o.txout.value.to_sat(),
                script_pubkey: Some(o.txout.script_pubkey.to_string()),
            },
            is_spent: false,
        })
        .collect())
}

/// Form data for deleting a competition
#[derive(Debug, Deserialize)]
pub struct DeleteCompetitionForm {
    pub competition_id: String,
}

/// Handle competition deletion from admin panel
pub async fn admin_delete_competition_handler(
    State(state): State<Arc<AppState>>,
    Form(form): Form<DeleteCompetitionForm>,
) -> Html<String> {
    // Parse UUID
    let competition_id = match uuid::Uuid::parse_str(&form.competition_id) {
        Ok(id) => id,
        Err(e) => {
            return Html(
                crate::templates::admin::dashboard::competition_error(&format!(
                    "Invalid competition ID: {}",
                    e
                ))
                .into_string(),
            )
        }
    };

    match state.coordinator.delete_competition(competition_id).await {
        Ok(()) => Html(
            crate::templates::admin::dashboard::competition_success_message(&format!(
                "Competition {} deleted successfully",
                competition_id
            ))
            .into_string(),
        ),
        Err(e) => Html(
            crate::templates::admin::dashboard::competition_error(&e.to_string()).into_string(),
        ),
    }
}

/// Form data naming an owed winner, with how they were paid when recording it.
#[derive(Debug, Deserialize)]
pub struct OwedWinnerForm {
    pub entry_id: String,
    #[serde(default)]
    pub note: String,
}

fn owed_winner_entry(form: &OwedWinnerForm) -> Result<Uuid, Html<String>> {
    Uuid::parse_str(form.entry_id.trim()).map_err(|e| {
        Html(
            crate::templates::admin::owed_winners::owed_winner_error(&format!(
                "Invalid entry ID: {e}"
            ))
            .into_string(),
        )
    })
}

/// Approve sweeping an owed winner's output, from the competition's operator page.
pub async fn admin_approve_owed_winner_sweep_handler(
    State(state): State<Arc<AppState>>,
    Form(form): Form<OwedWinnerForm>,
) -> Html<String> {
    use crate::templates::admin::owed_winners::{owed_winner_error, owed_winner_result};
    let entry_id = match owed_winner_entry(&form) {
        Ok(entry_id) => entry_id,
        Err(error) => return error,
    };
    Html(
        match state.coordinator.approve_owed_winner_sweep(entry_id).await {
            Ok(owed) => owed_winner_result("Sweep approved.", &owed),
            Err(e) => owed_winner_error(&e.to_string()),
        }
        .into_string(),
    )
}

/// Record that an owed winner was paid, from the competition's operator page.
pub async fn admin_settle_owed_winner_handler(
    State(state): State<Arc<AppState>>,
    Form(form): Form<OwedWinnerForm>,
) -> Html<String> {
    use crate::templates::admin::owed_winners::{owed_winner_error, owed_winner_result};
    let entry_id = match owed_winner_entry(&form) {
        Ok(entry_id) => entry_id,
        Err(error) => return error,
    };
    Html(
        match state
            .coordinator
            .settle_owed_winner(entry_id, &form.note)
            .await
        {
            Ok(owed) => owed_winner_result("Payment recorded; the sweep is approved.", &owed),
            Err(e) => owed_winner_error(&e.to_string()),
        }
        .into_string(),
    )
}

/// Form data naming the relay to republish the recovery records to; none means every relay.
#[derive(Debug, Default, Deserialize)]
pub struct RepublishRecoveryForm {
    #[serde(default)]
    pub relay: String,
}

/// Offer every live recovery record again, from the Services page.
pub async fn admin_republish_recovery_handler(
    State(state): State<Arc<AppState>>,
    Form(form): Form<RepublishRecoveryForm>,
) -> Html<String> {
    use crate::templates::admin::recovery::{republish_error, republish_result};
    let relays: Vec<String> = Some(form.relay.trim().to_owned())
        .filter(|relay| !relay.is_empty())
        .into_iter()
        .collect();
    Html(
        match crate::domain::recovery::republish(
            state.recovery.as_deref(),
            &state.coordinator.competition_store,
            &relays,
            OffsetDateTime::now_utc().unix_timestamp(),
        )
        .await
        {
            Ok(report) => republish_result(&report),
            Err(e) => republish_error(&e.to_string()),
        }
        .into_string(),
    )
}

/// Test-only: Settle a ticket's HODL invoice without real Lightning payment.
/// Used by the synthetic testing tool. Marks the ticket as both paid and settled.
/// The admin router never registers this route on mainnet.
pub async fn admin_settle_test_invoice_handler(
    State(state): State<Arc<AppState>>,
    Path(ticket_id): Path<Uuid>,
) -> impl IntoResponse {
    match state
        .coordinator
        .competition_store
        .test_settle_ticket(ticket_id)
        .await
    {
        Ok(true) => {
            info!("Test-settled ticket {}", ticket_id);
            (StatusCode::OK, Json(serde_json::json!({ "settled": true })))
        }
        Ok(false) => {
            error!("Ticket {} not found or not in settleable state", ticket_id);
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "Ticket not found or not reserved" })),
            )
        }
        Err(e) => {
            error!("Failed to test-settle ticket {}: {}", ticket_id, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::picks_per_entry;

    #[test]
    fn picks_per_entry_defaults_to_every_pick_and_refuses_what_the_window_cannot_hold() {
        assert_eq!(picks_per_entry(None, 4, 3), Ok(12));
        assert_eq!(picks_per_entry(Some(" "), 4, 2), Ok(8));
        assert_eq!(picks_per_entry(Some("3"), 4, 3), Ok(3));
        assert_eq!(picks_per_entry(Some("12"), 4, 3), Ok(12));
        for (value, error) in [
            ("0", "between 1 and 12: 4 stations × 3 weather categories"),
            ("13", "between 1 and 12"),
            ("three", "whole number"),
            ("-1", "whole number"),
        ] {
            let refused = picks_per_entry(Some(value), 4, 3).unwrap_err();
            assert!(refused.contains(error), "{value}: {refused}");
        }
        assert!(picks_per_entry(Some("3"), 1, 2)
            .unwrap_err()
            .contains("between 1 and 2: 1 station × 2"));
    }
}
