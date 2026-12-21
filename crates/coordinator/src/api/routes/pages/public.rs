//! Public pages. Each handler returns just its content to htmx requests and
//! the whole page, layout included, to direct visits, reloads and Back.
//!
//! Weather comes from the leaderboard cache (`domain::leaderboard`), never
//! from the oracle directly. Pages and fragments wait for a fetch in flight
//! only briefly (`FIRST_READ_WAIT`), so each answers within the site's 400 ms
//! budget; without the weather yet, they say it is still loading and ask again
//! (`fragments::loading`).

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{FromRequestParts, Path, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use log::{debug, error, warn};
use maud::{html, Markup};
use nostr::{PublicKey, ToBech32};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use super::oracle_view::{
    eligible_cities, heat_points, station_forecasts, station_name, station_pins, stations_by_id,
    stations_named, tagged_cities, StationsById,
};
use crate::{
    api::extractors::NostrAuth,
    domain::{
        leaderboard::{
            progress::{pick_state, Trend},
            Leaderboard, Metric, Phase, PickProgress, PickState, FIRST_READ_WAIT,
        },
        watch_videos::WatchLoops,
        Competition, Error, LedgerTotals, RefundProgress, Returned, SearchBy, UnenteredTickets,
        UnpaidTicket,
    },
    infra::{
        admin_weather::Filters,
        ndfd,
        oracle::{
            AddEventEntry, EventRoundsResponse, ScoringRules, StreakPickOutcome, StreakPrediction,
            StreakReading, ValueOptions,
        },
        refresh_cache::Cached,
    },
    startup::AppState,
    templates::{
        components::RecoveryHelp,
        format::{city_name, ordinal, pick_word, short_npub, Explorers, MetricText},
        fragments::{
            entries_paused_banner,
            entry_form::{
                entries_closed, entry_form, forecast_choices, forecasts_url, history, history_id,
                history_url, paid_notice, payout_line, ticket_status, unpaid_notice, Forecasts,
                NetworkFee, PaidNotice, PayoutDestination, PickKind, StreakRound, TicketProgress,
            },
            hourly_forecast::{hourly_forecast, hourly_id, hourly_url, Area},
            leaderboard::{
                bound, in_the_money, leaderboard, leaderboard_scores, pick_text, queue_pools, ran,
                rows_url, side_bounds, LeaderboardRow, LeaderboardView, Ownership, PickMark,
                PickSquare, StationReadings,
            },
            loading::{placeholder, placeholder_from, Pending, MAX_ASKS},
            picks::{
                detail_url, mark, mark_word, own_picks_detail, picks_detail, withheld_picks_detail,
                PickView,
            },
        },
        layouts::base::{base, PageConfig},
        pages::{
            competitions::{
                featured_ids, listed, lobby_page, shown_ids, CompetitionView, ListOptions, Lobby,
                Queue, Tab,
            },
            entries::{
                entries_page, older_entries, sign_in_required, EntryRow, PaidRow, UnpaidRow,
                PAGE_SIZE,
            },
            help::{help_page, help_page_with_terms},
            payouts::{payouts_page, profile_page, RecoveryBackupNotice},
            watch::{watch_page, TuningCity, Viewer, WatchContest},
        },
    },
};

/// The `HX-Target` htmx 4 sends for a navigation of the page's main content.
const MAIN_CONTENT: &str = "main#main-content";

/// Whether to answer with content only: htmx swaps it into the open page.
/// History restores (Back) need the whole page.
pub(super) fn is_fragment(headers: &HeaderMap) -> bool {
    headers.contains_key("HX-Request") && !headers.contains_key("HX-History-Restore-Request")
}

/// Who may keep a copy of a response.
#[derive(Clone, Copy)]
pub(super) enum Caching {
    /// Anyone's view of public data: revalidate before reuse.
    Public,
    /// One account's data: never store it.
    Private,
}

impl Caching {
    pub(super) fn header(self) -> HeaderValue {
        HeaderValue::from_static(match self {
            Caching::Public => "no-cache",
            Caching::Private => "private, no-store",
        })
    }
}

/// A fragment that is only ever loaded into a page: rows, forecasts,
/// picks' refreshes, a ticket's status.
fn fragment(content: Markup, caching: Caching) -> Response {
    let mut response = Html(content.into_string()).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, caching.header());
    response
}

/// A fragment saying the server failed, which the elements that load
/// fragments swap in (`hx-status:500`).
fn failed(id: &str, url: &str, what: &str) -> Response {
    let mut response = fragment(
        placeholder(id, url, what, Pending::Failed, 0),
        Caching::Public,
    );
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

/// Addresses of the songs the music button plays; none unless configured.
fn songs(state: &AppState) -> Vec<String> {
    state
        .music
        .as_ref()
        .map(|music| music.files())
        .unwrap_or_default()
}

/// What the Watch party's satellite channels play.
async fn watch_video_playlists(state: &AppState) -> WatchLoops {
    use crate::domain::watch_videos::{
        resolve_highlight_loops, resolve_live_loops, resolve_region_loops, ChannelSelection,
        WatchVideoChannel,
    };

    let (live_state, highlights_state) = tokio::join!(
        state.watch_videos.get(WatchVideoChannel::Live),
        state.watch_videos.get(WatchVideoChannel::Highlights),
    );
    let live_selection = live_state
        .inspect_err(|error| warn!("watch live video selection unavailable: {error}"))
        .map(|s| s.selection)
        .unwrap_or(ChannelSelection::Default);
    let highlights_selection = highlights_state
        .inspect_err(|error| warn!("watch highlights video selection unavailable: {error}"))
        .map(|s| s.selection)
        .unwrap_or(ChannelSelection::Default);

    let manifest = state.satellite_manifest.as_ref();
    let folder_urls = state
        .loops
        .as_ref()
        .map(|loops| loops.files())
        .unwrap_or_default();
    WatchLoops {
        live: resolve_live_loops(manifest, &live_selection),
        highlights: resolve_highlight_loops(&folder_urls, &highlights_selection),
        regions: resolve_region_loops(manifest),
    }
}

/// Content for htmx, or the whole page for a direct visit.
pub(super) fn page(
    headers: &HeaderMap,
    state: &AppState,
    title: &str,
    content: Markup,
    caching: Caching,
) -> Response {
    let body = if is_fragment(headers) {
        // htmx takes the document title from a <title> in the response; only
        // navigations of the main content change it.
        let navigation = headers
            .get("HX-Target")
            .is_some_and(|target| target == MAIN_CONTENT);
        html! {
            @if navigation {
                title { (title) }
            }
            (content)
        }
        .into_string()
    } else {
        let network = state.bitcoin.get_network().to_string();
        let satellite_url = state
            .satellite_manifest
            .as_ref()
            .and_then(|manifest| manifest.conus_url())
            .unwrap_or_else(|| crate::api::satellite::SATELLITE_PATH.to_owned());
        let request_id = crate::api::request_context::current().map(|ctx| ctx.rid);
        let config = PageConfig {
            title,
            api_base: &state.remote_url,
            oracle_base: &state.oracle_url,
            network: &network,
            wasm_version: &state.wasm_version,
            recovery: match state.recovery.as_deref() {
                None => RecoveryHelp::Off,
                Some(recovery) if recovery.relays().is_empty() => RecoveryHelp::File,
                Some(_) => RecoveryHelp::FileAndRelays,
            },
            satchel_url: state.satchel_url.as_deref(),
            chat_relay: state.chat_relay_url.as_deref(),
            profile_relays: &state.profile_relays,
            feedback: state.feedback.enabled,
            mainnet_signup: state.mainnet_signup.enabled,
            songs: &songs(state),
            satellite_url: &satellite_url,
            google_drive_client_id: state.google_drive_client_id.as_deref(),
            google_drive_oauth_url: state.google_drive_oauth_url.as_deref(),
            google_drive_api_url: state.google_drive_api_url.as_deref(),
            request_id: request_id.as_deref(),
            telemetry_enabled: crate::api::telemetry::enabled(),
        };
        base(&config, content).into_string()
    };
    let mut response = Html(body).into_response();
    let headers = response.headers_mut();
    // The same address answers with a fragment or a page; caches must not mix them.
    headers.insert(
        header::VARY,
        HeaderValue::from_static("HX-Request, HX-History-Restore-Request, HX-Target"),
    );
    headers.insert(header::CACHE_CONTROL, caching.header());
    response
}

/// A NIP-98 signature when the request carries a valid one. Pages that work
/// for everyone use it to personalize; an invalid header counts as absent.
pub struct MaybeAuth(pub Option<NostrAuth>);

impl<S> FromRequestParts<S> for MaybeAuth
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        if !parts.headers.contains_key(header::AUTHORIZATION) {
            return Ok(MaybeAuth(None));
        }
        Ok(MaybeAuth(
            NostrAuth::from_request_parts(parts, state)
                .await
                .inspect_err(|error| debug!("ignoring page authorization: {error}"))
                .ok(),
        ))
    }
}

/// The `npub` form of a key; nostr's bech32 encoding cannot fail.
fn npub(pubkey: &PublicKey) -> String {
    pubkey.to_bech32().unwrap_or_else(|never| match never {})
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Every competition as the lists show it, read without contracts: until [`complete`] is given
/// a view, it has no refunds and doesn't say whether its pot went back to the players.
async fn competition_views(state: &AppState, now: OffsetDateTime) -> Vec<CompetitionView> {
    let (competitions, network_fee) = tokio::join!(
        state.coordinator.list_competitions(),
        state.coordinator.shown_network_fee_quote(),
    );
    // What a ticket issued now adds, so the price shown is what entering costs.
    let network_fee = network_fee.ok().map(|quote| quote.network_fee_sats);
    match competitions {
        Ok(competitions) => competitions
            .iter()
            .map(|competition| {
                let mut view = super::views::competition_view(competition, now);
                view.network_fee = network_fee.filter(|_| view.can_enter);
                view
            })
            .collect(),
        Err(error) => {
            error!("failed to load competitions: {error}");
            vec![]
        }
    }
}

/// Adds what the page shows of the competitions `shown` and the list leaves out: their refunds,
/// and for a scored one whether its pot went back to the players, which takes its contract.
async fn complete(state: &AppState, views: &mut [CompetitionView], shown: &[String]) {
    let ids: Vec<Uuid> = shown
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect();
    let scored: Vec<Uuid> = views
        .iter()
        .filter(|view| view.phase == Phase::Scored && shown.contains(&view.id))
        .filter_map(|view| Uuid::parse_str(&view.id).ok())
        .collect();
    let (refunds, scored) = tokio::join!(
        refund_status(state, &ids),
        futures::future::join_all(
            scored
                .into_iter()
                .map(|id| state.coordinator.get_competition_for_page(id))
        )
    );
    for view in views.iter_mut() {
        if let Some(progress) = Uuid::parse_str(&view.id)
            .ok()
            .and_then(|id| refunds.get(&id))
        {
            view.refunds = *progress;
        }
    }
    for competition in scored {
        match competition {
            Ok(competition) => {
                let id = competition.id.to_string();
                if let Some(view) = views.iter_mut().find(|view| view.id == id) {
                    super::views::add_competition_contract(view, &competition);
                }
            }
            Err(error) => error!("failed to load a shown competition: {error}"),
        }
    }
}

/// How far the escrow refunds of `competition_ids` have got; none if that can't be read, so a
/// page still renders.
async fn refund_status(
    state: &AppState,
    competition_ids: &[Uuid],
) -> std::collections::HashMap<Uuid, RefundProgress> {
    state
        .coordinator
        .refund_status(competition_ids)
        .await
        .unwrap_or_else(|error| {
            error!("failed to read refund progress: {error}");
            Default::default()
        })
}

/// One competition as the page shows it, with its refunds and its funding output.
async fn competition_view(
    state: &AppState,
    competition: &Competition,
    now: OffsetDateTime,
) -> CompetitionView {
    let mut view = super::views::competition_view(competition, now);
    view.refunds = refund_status(state, &[competition.id])
        .await
        .remove(&competition.id)
        .unwrap_or_default();
    super::views::add_competition_funding(&mut view, competition, &state.explorer_url);
    view
}

/// `?show=finished&q=portland&page=1&cancelled=1` on the competitions list.
#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    show: Option<String>,
    q: Option<String>,
    page: Option<usize>,
    cancelled: Option<String>,
}

impl From<ListQuery> for ListOptions {
    fn from(query: ListQuery) -> Self {
        let page = query.page.unwrap_or(0);
        let tab = query
            .show
            .as_deref()
            .and_then(Tab::from_param)
            // A page of finished competitions, as they were addressed before their tab.
            .unwrap_or(if page > 0 { Tab::Finished } else { Tab::Live });
        ListOptions {
            tab,
            page,
            show_cancelled: query
                .cancelled
                .is_some_and(|value| value == "1" || value == "true"),
            search: query.q.as_deref().and_then(ListOptions::search_for),
            stations: Default::default(),
        }
    }
}

/// `?again=3`: a placeholder's own third request (see `fragments::loading`).
#[derive(Debug, Default, Deserialize)]
pub struct Again {
    again: Option<u8>,
}

impl Again {
    fn asked(&self) -> u8 {
        self.again.unwrap_or(0).min(MAX_ASKS)
    }
}

/// Public home page - competitions list
pub async fn public_page_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListQuery>,
    headers: HeaderMap,
) -> Response {
    competitions_fragment(State(state), Query(query), headers).await
}

/// Competitions page, grouped, with paging and the cancelled toggle.
pub async fn competitions_fragment(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListQuery>,
    headers: HeaderMap,
) -> Response {
    let now = now();
    let mut options = ListOptions::from(query);
    // A search finds competitions by their stations' names too, when the oracle's stations
    // are cached; without them, by id and station code alone.
    let named = async {
        match options.search.as_deref() {
            Some(search) => {
                let stations = state.leaderboards.stations(FIRST_READ_WAIT).await;
                stations_named(
                    stations.value().map(Vec::as_slice).unwrap_or_default(),
                    search,
                )
            }
            None => Default::default(),
        }
    };
    let (mut competitions, named) = tokio::join!(competition_views(&state, now), named);
    options.stations = named;
    let shown = shown_ids(&competitions, &options);
    let featured = featured_ids(&competitions, &options);
    let (_, lobby) = tokio::join!(
        complete(&state, &mut competitions, &shown),
        lobby(&state, featured),
    );
    let content = lobby_page(&competitions, &options, &lobby, now);
    let content = if state.coordinator.settle_only() {
        html! { (entries_paused_banner()) (content) }
    } else {
        content
    };
    page(
        &headers,
        &state,
        "5day4cast: daily fantasy weather",
        content,
        Caching::Public,
    )
}

/// The lobby's cities, from the oracle's stations, and each featured competition's forecasts
/// for its map, when the caches have them in time.
async fn lobby(state: &AppState, featured: Vec<String>) -> Lobby {
    let weather = futures::future::join_all(featured.into_iter().map(|id| async move {
        let competition = find_competition(state, Uuid::parse_str(&id).ok()?)
            .await
            .ok()
            .flatten()?;
        match forecasts(state, &competition, FIRST_READ_WAIT).await {
            Forecasts::Ready {
                stations,
                pins,
                heat,
            } => Some((id, (stations, pins, heat))),
            Forecasts::Pending(_) => None,
        }
    }));
    let (cities, weather) = tokio::join!(cities(state), weather);
    Lobby {
        cities,
        weather: weather.into_iter().flatten().collect(),
    }
}

/// Each station's city, when the cache has the oracle's stations in time.
async fn cities(state: &AppState) -> HashMap<String, String> {
    let stations = state.leaderboards.stations(FIRST_READ_WAIT).await;
    let stations = stations_by_id(stations.value().map(Vec::as_slice).unwrap_or_default());
    stations
        .keys()
        .filter_map(|id| Some((id.clone(), city_name(&station_name(&stations, id)?))))
        .collect()
}

/// Only the signed-in player's submitted entry counts. Never stored by a shared cache.
pub async fn player_entry_counts(
    State(state): State<Arc<AppState>>,
    NostrAuth { pubkey, .. }: NostrAuth,
) -> Response {
    let result = state
        .coordinator
        .competition_store
        .player_entry_counts(&pubkey.to_hex())
        .await;
    let mut response = match result {
        Ok(counts) => axum::Json(counts).into_response(),
        Err(error) => {
            error!("failed to load player entry counts: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, Caching::Private.header());
    response
}

/// `?from=25` on the entries page: the rows after the first 25, for "Show older entries".
#[derive(Debug, Default, Deserialize)]
pub struct EntriesPage {
    from: Option<usize>,
}

/// Entries page (requires auth; signed-out visitors get the log-in prompt): the totals of
/// the player's money over every entry, and a page of the entries with theirs. `?from=` asks
/// htmx for the next page's rows alone.
pub async fn entries_fragment(
    State(state): State<Arc<AppState>>,
    Query(query): Query<EntriesPage>,
    headers: HeaderMap,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let title = "My entries · 5day4cast";
    let Some(NostrAuth { pubkey, .. }) = auth else {
        return signed_out(&headers, &state, title, "/entries", "your entries");
    };
    let now = now();
    let pubkey = pubkey.to_hex();
    let (ledger, mut competitions, unpaid, unentered, cities) = tokio::join!(
        state.coordinator.player_ledger(&pubkey),
        competition_views(&state, now),
        state.coordinator.unpaid_tickets(&pubkey, None),
        state.coordinator.unentered_tickets(&pubkey, None),
        cities(&state),
    );
    let unpaid = unpaid
        .inspect_err(|error| warn!("failed to load unpaid tickets: {error}"))
        .unwrap_or_default();
    let unentered = unentered
        .inspect_err(|error| warn!("failed to load paid tickets: {error}"))
        .unwrap_or_default();
    let ledger = ledger
        .inspect_err(|error| error!("failed to load entries: {error}"))
        .unwrap_or_default();
    let phases: HashMap<&str, Phase> = competitions
        .iter()
        .map(|competition| (competition.id.as_str(), competition.phase))
        .collect();
    let returned: Vec<Returned> = ledger
        .iter()
        .map(|entry| entry.returned(phases.get(entry.competition_id.as_str()).copied(), now))
        .collect();
    let mut totals = LedgerTotals::default();
    for (entry, returned) in ledger.iter().zip(&returned) {
        totals.add(entry, returned);
    }
    let from = query
        .from
        .filter(|_| is_fragment(&headers))
        .unwrap_or(0)
        .min(ledger.len());
    let shown = from..(from + PAGE_SIZE).min(ledger.len());
    let shown_ids: Vec<String> = ledger[shown.clone()]
        .iter()
        .map(|entry| entry.competition_id.clone())
        .collect();
    complete(&state, &mut competitions, &shown_ids).await;
    let views: HashMap<&str, &CompetitionView> = competitions
        .iter()
        .map(|competition| (competition.id.as_str(), competition))
        .collect();
    let rows: Vec<EntryRow> = ledger[shown.clone()]
        .iter()
        .zip(&returned[shown])
        .map(|(entry, returned)| {
            let competition = views.get(entry.competition_id.as_str()).copied();
            EntryRow {
                entry,
                competition,
                cities: competition
                    .map_or_else(Vec::new, |competition| competition.cities(&cities)),
                returned,
            }
        })
        .collect();
    let explorers = Explorers {
        chain: &state.explorer_url,
        ark: &state.ark_explorer_url,
    };
    if from > 0 {
        return fragment(
            older_entries(&rows, from, ledger.len(), explorers),
            Caching::Private,
        );
    }
    let open = competitions
        .iter()
        .filter(|competition| competition.can_enter && !competition.unlisted)
        .min_by_key(|competition| competition.start);
    // Unpaid entries in competitions still taking entries; the others can no longer be paid.
    let unpaid_rows: Vec<UnpaidRow> = unpaid
        .iter()
        .filter_map(|ticket| {
            let competition = views
                .get(ticket.competition_id.to_string().as_str())
                .copied()?;
            competition.can_enter.then_some(UnpaidRow {
                ticket,
                competition,
            })
        })
        .collect();
    // Paid tickets whose entry never went in, in competitions still taking entries: those that
    // can still be entered, then those that lapsed.
    let paid_rows: Vec<PaidRow> = unentered
        .paid
        .iter()
        .map(|ticket| (ticket.competition_id, Some(ticket)))
        .chain(
            unentered
                .lapsed
                .iter()
                .map(|ticket| (ticket.competition_id, None)),
        )
        .filter_map(|(competition_id, ticket)| {
            let competition = views.get(competition_id.to_string().as_str()).copied()?;
            (competition.phase == Phase::Upcoming).then_some(PaidRow {
                ticket,
                competition,
            })
        })
        .collect();
    page(
        &headers,
        &state,
        title,
        entries_page(
            &rows,
            &totals,
            ledger.len(),
            open,
            explorers,
            &unpaid_rows,
            &paid_rows,
        ),
        Caching::Private,
    )
}

/// Wallet page (requires auth; signed-out visitors get the log-in prompt)
pub async fn payouts_fragment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let title = "Wallet · 5day4cast";
    let Some(NostrAuth { pubkey, .. }) = auth else {
        return signed_out(&headers, &state, title, "/wallet", "your wallet");
    };
    let pubkey_hex = pubkey.to_hex();
    let npub = npub(&pubkey);
    let (payouts, user, downloaded_at, record_summary, player_relays) = tokio::join!(
        state.coordinator.eligible_payouts(&pubkey_hex),
        state.users_info.login(npub.clone()),
        state.users_info.get_recovery_kit_downloaded_at(&npub),
        state
            .coordinator
            .competition_store
            .recovery_record_summary(&pubkey_hex),
        state
            .coordinator
            .competition_store
            .player_recovery_relays(&pubkey_hex),
    );
    let payouts = payouts
        .inspect_err(|error| error!("failed to load payouts: {error}"))
        .unwrap_or_default();
    let user = user.ok();
    let username = user.as_ref().and_then(|user| user.username.clone());
    let lightning_address = user.and_then(|user| user.lightning_address);
    let downloaded_at = downloaded_at
        .inspect_err(|error| error!("failed to load recovery download timestamp: {error}"))
        .ok()
        .flatten();
    let record_summary = record_summary
        .inspect_err(|error| error!("failed to load recovery record summary: {error}"))
        .unwrap_or_default();
    let player_relays = player_relays
        .inspect_err(|error| error!("failed to load player recovery relays: {error}"))
        .unwrap_or_default();
    let recovery_notice =
        RecoveryBackupNotice::from_state(state.recovery.is_some(), downloaded_at, record_summary);
    let content = payouts_page(
        &payouts,
        lightning_address.as_deref(),
        username.as_deref(),
        recovery_notice,
        state.satchel_url.as_deref(),
        &player_relays,
    );
    page(&headers, &state, title, content, Caching::Private)
}

/// Profile page: the leaderboard name and avatar (requires auth; signed-out visitors get the
/// log-in prompt)
pub async fn profile_fragment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let title = "Profile · 5day4cast";
    let Some(NostrAuth { pubkey, .. }) = auth else {
        return signed_out(&headers, &state, title, "/profile", "your profile");
    };
    let npub = npub(&pubkey);
    let (user, display_name, avatar) = tokio::join!(
        state.users_info.login(npub.clone()),
        state.users_info.get_display_name_by_pubkey(&npub),
        state.users_info.get_avatar_by_pubkey(&npub),
    );
    let username = user.ok().and_then(|user| user.username);
    let display_name = display_name
        .inspect_err(|error| error!("failed to load the leaderboard name: {error}"))
        .ok()
        .flatten();
    let avatar = avatar
        .inspect_err(|error| error!("failed to load the avatar: {error}"))
        .ok()
        .flatten();
    let content = profile_page(
        display_name.as_deref(),
        username.as_deref(),
        avatar.as_deref(),
    );
    page(&headers, &state, title, content, Caching::Private)
}

/// The one room the watch party opens today. It reaches the page as `data-room` and the chat
/// relay indexes it from each message's `h` tag, so a per-competition room needs no new kind
/// and no migration: pass `competition:<id>` here instead.
const WATCH_ROOM: &str = "lobby";

/// The Watch party: WeatherStar monitors and players' chat, carried by the chat relay. Anyone
/// can watch. The relay holds and serves every message, so this handler renders the page alone
/// and never connects. Chatting takes an account, and so do the names above the messages,
/// which come from a signed lookup: a signed-out visitor reads the messages under npubs.
pub async fn watch_fragment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let title = "Watch · 5day4cast";
    let player = auth.as_ref().map(|auth| auth.pubkey);
    let (viewer, contests, loops) = tokio::join!(
        watch_viewer(&state, auth),
        watch_lineup(&state, player),
        watch_video_playlists(&state),
    );
    page(
        &headers,
        &state,
        title,
        watch_page(WATCH_ROOM, viewer, &contests, &loops),
        Caching::Private,
    )
}

/// Live NOAA GOES loops and curated highlight clips as JSON, polled by open Watch party tabs so
/// they pick up newly synced weather hashes and admin curation changes without reloading.
pub async fn watch_loops_handler(State(state): State<Arc<AppState>>) -> Response {
    (
        [(header::CACHE_CONTROL, "public, max-age=30")],
        Json(watch_video_playlists(&state).await),
    )
        .into_response()
}

/// The cities the Watch party's map shows: the ones a competition could be created on now, by the
/// admin page's own check. 503 until that has been read, so no browser keeps an empty map.
pub async fn watch_map_cities(State(state): State<Arc<AppState>>) -> Response {
    let Ok(window) = Filters::default().window(now()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let discovery = state.admin_weather.read(window).await;
    match discovery.value() {
        Some(discovery) if !discovery.candidates.is_empty() => (
            [(header::CACHE_CONTROL, "public, max-age=300")],
            Json(eligible_cities(&discovery.candidates)),
        )
            .into_response(),
        _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// The running contests as JSON, which an open Watch party reads again when one starts or ends,
/// and when the player logs in.
pub async fn watch_contests(
    State(state): State<Arc<AppState>>,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let contests = watch_lineup(&state, auth.map(|auth| auth.pubkey)).await;
    ([(header::CACHE_CONTROL, "no-store")], Json(contests)).into_response()
}

/// A player is known by their leaderboard name, else their username. A Nostr-extension account
/// has neither and shows as an npub to everyone in the room, so the page offers it the way to
/// pick a name.
async fn watch_viewer(state: &AppState, auth: Option<NostrAuth>) -> Viewer {
    let Some(NostrAuth { pubkey, .. }) = auth else {
        return Viewer::SignedOut;
    };
    let npub = npub(&pubkey);
    let (display_name, username) = tokio::join!(
        state.users_info.get_display_name_by_pubkey(&npub),
        state.users_info.get_username_by_pubkey(&npub),
    );
    let named = |result: Result<Option<String>, _>| {
        result
            .inspect_err(|error| warn!("the watch party's name lookup failed: {error}"))
            .ok()
            .flatten()
            .is_some()
    };
    if named(display_name) || named(username) {
        Viewer::Named
    } else {
        Viewer::Unnamed
    }
}

/// Every city the Watch party's tuners search, from the oracle's stations, with the tags the chat
/// knows the contest cities by. 503 until those are read, so no browser keeps an empty list.
pub async fn watch_search_cities(State(state): State<Arc<AppState>>) -> Response {
    let stations = state.leaderboards.stations(FIRST_READ_WAIT).await;
    match stations.value() {
        Some(stations) if !stations.is_empty() => (
            [(header::CACHE_CONTROL, "public, max-age=3600")],
            Json(tagged_cities(stations)),
        )
            .into_response(),
        _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// The contests the Watch party offers `player`, when the oracle's stations are cached in time.
async fn watch_lineup(state: &AppState, player: Option<PublicKey>) -> Vec<WatchContest> {
    let now = now();
    let entries = async {
        let Some(player) = player else {
            return Vec::<AddEventEntry>::new();
        };
        state
            .coordinator
            .get_entries(player.to_hex(), SearchBy { event_ids: None })
            .await
            .inspect_err(|error| warn!("the watch party could not list the entries: {error}"))
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.entry_submission)
            .collect()
    };
    let (competitions, stations, entries) = tokio::join!(
        state.coordinator.list_competitions(),
        state.leaderboards.stations(FIRST_READ_WAIT),
        entries,
    );
    let competitions: Vec<CompetitionView> = match competitions {
        Ok(competitions) => competitions
            .iter()
            .map(|competition| super::views::competition_view(competition, now))
            .collect(),
        Err(error) => {
            warn!("the watch party could not list the competitions: {error}");
            vec![]
        }
    };
    let stations = stations_by_id(stations.value().map(Vec::as_slice).unwrap_or_default());
    lineup(&competitions, &entries, &stations)
}

/// The listed competitions still running, and the player's own, which may be unlisted. A queue
/// split into pools has no board of its own, so its pools stand in for it, and a competition that
/// started without any players has nothing to watch.
fn lineup(
    competitions: &[CompetitionView],
    entries: &[AddEventEntry],
    stations: &StationsById,
) -> Vec<WatchContest> {
    let listed: HashSet<String> = listed(competitions).into_iter().map(|c| c.id).collect();
    let pools_of = |id: &str| {
        competitions
            .iter()
            .filter(|c| matches!(&c.queue, Queue::Pool(pool) if pool.parent_id == id))
            .count()
    };
    competitions
        .iter()
        .filter(|competition| match competition.phase {
            Phase::Upcoming => true,
            Phase::Live | Phase::AwaitingResult => competition.total_entries > 0,
            _ => false,
        })
        .filter(|competition| pools_of(&competition.id) == 0)
        .filter_map(|competition| {
            let mut mine: Vec<&AddEventEntry> = entries
                .iter()
                .filter(|entry| entry.event_id.to_string() == competition.id)
                .collect();
            // Ids are in the order the entries were made.
            mine.sort_by_key(|entry| entry.id);
            let (queue, pool) = match &competition.queue {
                Queue::Pool(pool) if pools_of(&pool.parent_id) > 1 => {
                    (Some(&pool.parent_id), Some(pool.label()))
                }
                Queue::Pool(pool) => (Some(&pool.parent_id), None),
                _ => (None, None),
            };
            let public = [Some(&competition.id), queue]
                .into_iter()
                .flatten()
                .any(|id| listed.contains(id));
            if mine.is_empty() && !public {
                return None;
            }
            let picks: HashSet<&str> = mine.iter().flat_map(|e| picked_stations(e)).collect();
            let (picked, others): (Vec<&String>, Vec<&String>) = competition
                .locations
                .iter()
                .partition(|id| picks.contains(id.as_str()));
            let mut cities = tuning_cities(&picked, stations);
            let picked = cities.len();
            cities.extend(tuning_cities(&others, stations));
            if cities.is_empty() {
                return None;
            }
            // One with no name is labelled by its cities, as the lobby shows it.
            let mut label = competition.name.clone().unwrap_or_else(|| {
                let names: Vec<&str> = cities.iter().map(|city| city.name.as_str()).collect();
                names.join(" · ")
            });
            let weekly = competition.streak.is_some();
            for part in [weekly.then(|| "Survivor".to_owned()), pool]
                .into_iter()
                .flatten()
            {
                label = format!("{label} · {part}");
            }
            Some(WatchContest {
                id: competition.id.clone(),
                queue: queue.cloned(),
                label,
                weekly,
                start: competition.start,
                end: competition.end,
                entries: competition.total_entries,
                cities,
                picked,
                mine: mine.iter().map(|entry| entry.id.to_string()).collect(),
            })
        })
        .collect()
}

/// The stations `entry` has a pick at.
fn picked_stations(entry: &AddEventEntry) -> impl Iterator<Item = &str> {
    entry
        .expected_observations
        .iter()
        .filter(|choice| {
            choice.wind_speed.is_some() || choice.temp_high.is_some() || choice.temp_low.is_some()
        })
        .map(|choice| choice.stations.as_str())
}

/// The cities at `locations`, which the oracle has stations for.
fn tuning_cities(locations: &[&String], stations: &StationsById) -> Vec<TuningCity> {
    locations
        .iter()
        .filter_map(|id| {
            let station = stations.get(id.as_str())?;
            let name = city_name(&station_name(stations, id)?);
            Some(TuningCity {
                station: Some((*id).clone()),
                ..TuningCity::new(name, station.latitude, station.longitude)
            })
        })
        .collect()
}

/// How it works: the rules and scoring the competition pages leave out.
#[derive(Debug, Default, Deserialize)]
pub struct HelpQuery {
    competition: Option<Uuid>,
    /// `advanced` unfolds "How the tech works", for links into it.
    #[serde(default)]
    open: Option<String>,
}

pub async fn help_fragment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HelpQuery>,
) -> Response {
    let open_advanced = query.open.as_deref() == Some("advanced");
    let content = if let Some(id) = query.competition {
        let competition = match find_competition(&state, id).await {
            Ok(Some(competition)) => competition,
            Ok(None) => return not_found(&headers, &state, "Competition"),
            Err(error) => {
                error!("help terms for {id}: {error}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        let terms = state
            .coordinator
            .payout_terms_quote(id)
            .await
            .inspect_err(|error| warn!("help payout terms for {id}: {error}"))
            .ok();
        let view = super::views::competition_view(&competition, now());
        help_page_with_terms(open_advanced, Some((&view, terms.as_ref())))
    } else {
        help_page(open_advanced)
    };
    page(
        &headers,
        &state,
        "How to play · 5day4cast",
        content,
        Caching::Public,
    )
}

/// An account page opened without a signature: a prompt that loads the page
/// once the visitor logs in. htmx requests get 401, which it does not swap.
fn signed_out(
    headers: &HeaderMap,
    state: &AppState,
    title: &str,
    path: &str,
    what: &str,
) -> Response {
    let mut response = page(
        headers,
        state,
        title,
        sign_in_required(path, what),
        Caching::Private,
    );
    if is_fragment(headers) {
        *response.status_mut() = StatusCode::UNAUTHORIZED;
    }
    response
}

/// Where the signed-in player's winnings go, from their account.
async fn payout_destination(state: &AppState, auth: Option<&NostrAuth>) -> PayoutDestination {
    let Some(auth) = auth else {
        return PayoutDestination::LoggedOut;
    };
    match state.users_info.login(npub(&auth.pubkey)).await {
        Ok(user) => match user.lightning_address {
            Some(address) if !address.is_empty() => PayoutDestination::Address(address),
            _ => PayoutDestination::NoAddress,
        },
        Err(error) => {
            warn!("profile lookup for the entry form failed: {error}");
            PayoutDestination::LoggedOut
        }
    }
}

/// A page that is not there, with the way back, and status 404.
pub fn not_found(headers: &HeaderMap, state: &AppState, what: &str) -> Response {
    let content = html! {
        div class="notification is-warning" {
            (what) " not found. "
            a href="/competitions" hx-get="/competitions" hx-target="#main-content" hx-push-url="true" {
                "See all competitions"
            }
        }
    };
    let mut response = page(
        headers,
        state,
        "Not found · 5day4cast",
        content,
        Caching::Public,
    );
    *response.status_mut() = StatusCode::NOT_FOUND;
    response
}

/// A competition by id, read as the pages read it, without its signed contract (see
/// `Coordinator::get_competition_for_page`): `Ok(None)` when there is none, `Err` when it could
/// not be looked up.
async fn find_competition(state: &AppState, id: Uuid) -> Result<Option<Competition>, Error> {
    match state.coordinator.get_competition_for_page(id).await {
        Ok(competition) => Ok(Some(competition)),
        Err(Error::NotFound(_) | Error::DbError(sqlx::Error::RowNotFound)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Why cached weather is missing: still on its way, or the last fetch failed.
fn pending<V>(cached: &Cached<V>) -> Pending {
    if cached.refreshing {
        Pending::Loading
    } else {
        Pending::Unavailable
    }
}

/// The entry form's forecasts, from what the cache has after up to `wait`.
async fn forecasts(state: &AppState, competition: &Competition, wait: Duration) -> Forecasts {
    let (weather, stations) = tokio::join!(
        state.leaderboards.weather(competition, wait),
        state.leaderboards.stations(wait),
    );
    match weather.value() {
        Some(value) if !value.forecasts_unavailable() => {
            let stations = stations_by_id(stations.value().map(Vec::as_slice).unwrap_or_default());
            let event = &competition.event_submission;
            let locations = &event.locations;
            // A Streak season's map is coloured for the round being picked. The highs never
            // hold the page up: until they are fetched, its land is plain.
            let window = value.round.as_ref().map_or(
                (event.start_observation_date, event.end_observation_date),
                |round| (round.start, round.end),
            );
            let heat = state
                .leaderboards
                .forecast_highs(window, Duration::ZERO)
                .await;
            Forecasts::Ready {
                stations: station_forecasts(
                    locations,
                    &competition.event_submission.metrics(),
                    competition.event_submission.scoring_rules(),
                    value,
                    &stations,
                    state.satellite_manifest.as_ref(),
                ),
                pins: station_pins(locations, &stations),
                heat: heat
                    .value()
                    .map(|highs| heat_points(highs, &stations))
                    .unwrap_or_default(),
            }
        }
        Some(_) => Forecasts::Pending(Pending::Unavailable),
        None => Forecasts::Pending(pending(&weather)),
    }
}

/// The Streak round whose forecasts [`forecasts`] gave, from the weather it just read.
async fn streak_round(state: &AppState, competition: &Competition) -> Option<StreakRound> {
    let weather = state
        .leaderboards
        .weather(competition, Duration::ZERO)
        .await;
    let round = weather.value()?.round.as_ref()?;
    Some(StreakRound {
        number: round.number,
        start: round.start,
        end: round.end,
    })
}

/// Entry form for a competition
pub async fn entry_form_fragment(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
    headers: HeaderMap,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let competition = match find_competition(&state, competition_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return not_found(&headers, &state, "Competition"),
        Err(error) => {
            error!("entry form for {competition_id}: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let view = competition_view(&state, &competition, now()).await;
    // A player who paid and has not entered yet finishes the entry here, even with every seat
    // taken.
    let unentered = unentered_tickets(&state, auth.as_ref(), competition_id).await;
    if !view.can_enter && unentered.paid.is_empty() {
        // Entries are closed; the leaderboard is what there is to see.
        return leaderboard_response(&state, &headers, &view);
    }
    let (forecasts, terms, destination, network_fee, unpaid) = tokio::join!(
        forecasts(&state, &competition, FIRST_READ_WAIT),
        state.coordinator.payout_terms_quote(competition_id),
        payout_destination(&state, auth.as_ref()),
        state.coordinator.shown_network_fee_quote(),
        unpaid_ticket(&state, auth.as_ref(), competition_id),
    );
    let terms = terms
        .inspect_err(|error| warn!("payout terms for {competition_id}: {error}"))
        .ok();
    // Logged where the estimate failed; the form says it is unavailable.
    let arkade = terms.as_ref().is_some_and(|terms| terms.arkade);
    let network_fee = match network_fee {
        _ if state.coordinator.settle_only() => NetworkFee::SettleOnly,
        Ok(quote) if arkade && quote.arkade_unavailable => {
            NetworkFee::ArkadeUnavailable(quote.network_fee_sats)
        }
        Ok(quote) if quote.pauses(view.entry_fee) => NetworkFee::Paused(quote.network_fee_sats),
        Ok(quote) => NetworkFee::Estimate(quote.network_fee_sats),
        Err(_) => NetworkFee::Unavailable,
    };
    let content = entry_form(
        &view,
        &forecasts,
        terms.as_ref(),
        &destination,
        network_fee,
        unpaid.as_ref(),
        PaidNotice::of(&unentered),
    );
    let title = if view.scoring_rules.is_streak() {
        format!("Join {} · 5day4cast", view.weekly_game())
    } else {
        "Make picks · 5day4cast".to_string()
    };
    page(&headers, &state, &title, content, Caching::Private)
}

/// The entry form's forecasts, loaded after the form when the cache had none
/// yet: public, so they load without asking the wallet to sign.
pub async fn entry_forecasts_fragment(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
    Query(again): Query<Again>,
) -> Response {
    let url = forecasts_url(&competition_id.to_string());
    let competition = match find_competition(&state, competition_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            error!("forecasts for {competition_id}: {error}");
            return failed("entryForecasts", &url, "forecasts");
        }
    };
    let view = super::views::competition_view(&competition, now());
    let rules = competition.event_submission.scoring_rules();
    let content = if rules.is_streak() {
        // A season is picked round by round, long after entries close.
        let (forecasts, round) = if matches!(view.phase, Phase::Upcoming | Phase::Live) {
            let forecasts = forecasts(&state, &competition, FIRST_READ_WAIT).await;
            (forecasts, streak_round(&state, &competition).await)
        } else {
            (
                Forecasts::Ready {
                    stations: vec![],
                    pins: vec![],
                    heat: vec![],
                },
                None,
            )
        };
        forecast_choices(
            &competition_id.to_string(),
            &forecasts,
            PickKind::Streak(round),
            again.asked(),
        )
    } else if view.can_enter {
        let forecasts = forecasts(&state, &competition, FIRST_READ_WAIT).await;
        forecast_choices(
            &competition_id.to_string(),
            &forecasts,
            PickKind::of(rules, None),
            again.asked(),
        )
    } else {
        // A competition that filled while the form loaded says so, not that entries closed.
        entries_closed(&view)
    };
    fragment(content, Caching::Public)
}

/// How long a station's hourly forecast is kept; NOAA renews its own as often.
const HOURLY_REFRESH: Duration = Duration::from_secs(30 * 60);
/// How long a closed competition's scores wait for the first fetch of the highs that colour
/// their map, which takes the oracle seconds.
const HEAT_WAIT: Duration = Duration::from_secs(3);

/// A station's hourly forecast through a competition that has not started, which its picks'
/// Forecast button opens. Only a competition's own stations are asked of NOAA.
pub async fn hourly_forecast_fragment(
    State(state): State<Arc<AppState>>,
    Path((competition_id, station_id)): Path<(Uuid, String)>,
    Query(again): Query<Again>,
) -> Response {
    let url = hourly_url(&competition_id.to_string(), &station_id);
    let id = hourly_id(&station_id);
    let what = "hourly forecasts";
    let competition = match find_competition(&state, competition_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            error!("hourly forecast for {competition_id}: {error}");
            return failed(&id, &url, what);
        }
    };
    if !competition.event_submission.locations.contains(&station_id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let now = now();
    let view = super::views::competition_view(&competition, now);
    let streak = competition.event_submission.scoring_rules().is_streak();
    if !streak && view.start <= now {
        return fragment(entries_closed(&view), Caching::Public);
    }
    let (stations, pins) = match forecasts(&state, &competition, FIRST_READ_WAIT).await {
        Forecasts::Ready { stations, pins, .. } => (stations, pins),
        Forecasts::Pending(pending) => {
            return fragment(
                placeholder(&id, &url, what, pending, again.asked()),
                Caching::Public,
            )
        }
    };
    // A Streak season's picks are on the day its round plays.
    let window = match streak {
        false => (view.start, view.end),
        true => match streak_round(&state, &competition).await {
            Some(round) if round.start > now => (round.start, round.end),
            _ => return fragment(entries_closed(&view), Caching::Public),
        },
    };
    let station = stations
        .iter()
        .find(|station| station.station_id == station_id);
    let pin = pins.iter().find(|pin| pin.station_id == station_id);
    let (Some(station), Some(pin)) = (station, pin) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let area = Area::around(pin);
    let places = area.places();
    let cached = state
        .hourly
        .get(station_id, HOURLY_REFRESH, FIRST_READ_WAIT, move || {
            ndfd::fetch(places)
        })
        .await;
    let content = match cached.latest.as_deref() {
        Some(hours) => hourly_forecast(station, &area, &hours.value, window, hours.fetched_at),
        None => placeholder_from("NOAA", &id, &url, what, pending(&cached), again.asked()),
    };
    fragment(content, Caching::Public)
}

/// A station's past results against a competition's ranges, which its picks' History button opens.
pub async fn history_fragment(
    State(state): State<Arc<AppState>>,
    Path((competition_id, station_id)): Path<(Uuid, String)>,
    Query(again): Query<Again>,
) -> Response {
    let url = history_url(&competition_id.to_string(), &station_id);
    let id = history_id(&station_id);
    let what = "past results";
    let competition = match find_competition(&state, competition_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            error!("past results for {competition_id}: {error}");
            return failed(&id, &url, what);
        }
    };
    if !competition.event_submission.locations.contains(&station_id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (forecasts, past) = tokio::join!(
        forecasts(&state, &competition, FIRST_READ_WAIT),
        state
            .leaderboards
            .past_days(station_id.clone(), FIRST_READ_WAIT),
    );
    let waiting = |pending| placeholder(&id, &url, what, pending, again.asked());
    let content = match (forecasts, past.value()) {
        (Forecasts::Pending(pending), _) => waiting(pending),
        (_, None) => waiting(pending(&past)),
        (Forecasts::Ready { stations, .. }, Some(past)) => {
            match stations
                .iter()
                .find(|station| station.station_id == station_id)
            {
                Some(station) => history(
                    station,
                    past,
                    competition.event_submission.scoring_rules().is_streak(),
                ),
                None => return StatusCode::NOT_FOUND.into_response(),
            }
        }
    };
    fragment(content, Caching::Public)
}

/// The entry form's payout line, reloaded when the player logs in or out.
pub async fn entry_payout_fragment(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let (terms, destination) = tokio::join!(
        state.coordinator.payout_terms_quote(competition_id),
        payout_destination(&state, auth.as_ref()),
    );
    fragment(
        payout_line(
            &competition_id.to_string(),
            terms.ok().as_ref(),
            &destination,
        ),
        Caching::Private,
    )
}

/// The player's oldest unpaid ticket in a queued competition, which the entry form's Pay
/// resumes; none when signed out, or when it cannot be read (Pay then finds it itself).
async fn unpaid_ticket(
    state: &AppState,
    auth: Option<&NostrAuth>,
    competition_id: Uuid,
) -> Option<UnpaidTicket> {
    let pubkey = auth?.pubkey.to_hex();
    state
        .coordinator
        .unpaid_tickets(&pubkey, Some(competition_id))
        .await
        .inspect_err(|error| warn!("unpaid tickets in {competition_id}: {error}"))
        .ok()?
        .into_iter()
        .next()
}

/// The entry form's unpaid-entry notice, reloaded when the player logs in or out.
pub async fn entry_unpaid_fragment(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let unpaid = unpaid_ticket(&state, auth.as_ref(), competition_id).await;
    fragment(
        unpaid_notice(&competition_id.to_string(), unpaid.as_ref(), now()),
        Caching::Private,
    )
}

/// The player's paid tickets in the competition whose entry never went in: the one the entry
/// form's Pay enters without paying again, and any that lapsed, their entries no longer possible
/// and their fees refunded. None when signed out, when entries are closed, or when they cannot be
/// read.
async fn unentered_tickets(
    state: &AppState,
    auth: Option<&NostrAuth>,
    competition_id: Uuid,
) -> UnenteredTickets {
    let Some(auth) = auth else {
        return UnenteredTickets::default();
    };
    state
        .coordinator
        .unentered_tickets(&auth.pubkey.to_hex(), Some(competition_id))
        .await
        .inspect_err(|error| warn!("paid tickets in {competition_id}: {error}"))
        .unwrap_or_default()
}

/// The entry form's paid-entry notice, reloaded when the player logs in or out.
pub async fn entry_paid_fragment(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let unentered = unentered_tickets(&state, auth.as_ref(), competition_id).await;
    fragment(
        paid_notice(
            &competition_id.to_string(),
            PaidNotice::of(&unentered),
            now(),
        ),
        Caching::Private,
    )
}

/// A ticket's payment status for the payment dialog, signed like the account
/// pages. Once the ticket is paid or has failed, the response tells
/// `entry_form.js` with an `HX-Trigger` event, and the polling stops.
pub async fn ticket_status_fragment(
    State(state): State<Arc<AppState>>,
    Path((competition_id, ticket_id)): Path<(Uuid, Uuid)>,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let Some(NostrAuth { pubkey, .. }) = auth else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let status = match state
        .coordinator
        .get_ticket_status(pubkey.to_hex(), competition_id, ticket_id)
        .await
    {
        Ok(status) => status,
        Err(error @ (Error::NotFound(_) | Error::BadRequest(_) | Error::InvalidSignature(_))) => {
            // Terminal ownership/lookup failure (e.g. account switch while polling): stop HTMX
            // polling cleanly instead of retrying forever.
            warn!("ticket {ticket_id} status stopped: {error}");
            let mut response = fragment(
                ticket_status(
                    &format!("/competitions/{competition_id}/tickets/{ticket_id}/status"),
                    TicketProgress::Failed("This payment session is no longer active."),
                ),
                Caching::Private,
            );
            if let Some(event) = TicketProgress::Failed("This payment session is no longer active.")
                .event(&ticket_id.to_string())
                .and_then(|event| HeaderValue::from_str(&event).ok())
            {
                response
                    .headers_mut()
                    .insert(HeaderName::from_static("hx-trigger"), event);
            }
            return response;
        }
        Err(error) => {
            // Not swapped: the dialog keeps its status line and asks again.
            warn!("ticket {ticket_id} status: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let progress = TicketProgress::from(&status);
    let url = format!("/competitions/{competition_id}/tickets/{ticket_id}/status");
    let mut response = fragment(ticket_status(&url, progress), Caching::Private);
    if let Some(event) = progress
        .event(&ticket_id.to_string())
        .and_then(|event| HeaderValue::from_str(&event).ok())
    {
        response
            .headers_mut()
            .insert(HeaderName::from_static("hx-trigger"), event);
    }
    response
}

/// Leaderboard for a competition. It needs only the competition, so it
/// renders at once; the scores load into it from the rows fragment.
pub async fn leaderboard_fragment(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let competition = match find_competition(&state, competition_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return not_found(&headers, &state, "Competition"),
        Err(error) => {
            error!("leaderboard for {competition_id}: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let view = competition_view(&state, &competition, now()).await;
    leaderboard_response(&state, &headers, &view)
}

/// A queued competition's pools, with the signed-in player's marked: loaded by its leaderboard,
/// signed when the player is logged in (see `htmx_auth.js`).
pub async fn queue_pools_fragment(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let competition = match find_competition(&state, competition_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            // Not swapped: the leaderboard keeps the pools it showed.
            error!("pools of {competition_id}: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let view = super::views::competition_view(&competition, now());
    let Some(queue) = view.queue.queued() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mine: Vec<Uuid> = match auth {
        Some(NostrAuth { pubkey, .. }) => state
            .coordinator
            .get_user_entry_views(pubkey.to_hex())
            .await
            .inspect_err(|error| warn!("entries for the pools of {competition_id}: {error}"))
            .unwrap_or_default()
            .iter()
            .filter_map(|entry| Uuid::parse_str(&entry.competition_id).ok())
            .collect(),
        None => vec![],
    };
    fragment(queue_pools(&view.id, queue, Some(&mine)), Caching::Private)
}

fn leaderboard_response(state: &AppState, headers: &HeaderMap, view: &CompetitionView) -> Response {
    let content = leaderboard(view, now());
    page(
        headers,
        state,
        "Leaderboard · 5day4cast",
        content,
        Caching::Public,
    )
}

/// Whether a phase's scores come from the oracle's weather.
fn scored_from_weather(phase: Phase) -> bool {
    matches!(
        phase,
        Phase::Live | Phase::AwaitingResult | Phase::Scored | Phase::Expired
    )
}

/// Why a leaderboard's weather is missing, when its scores need it.
fn missing_weather(board: &Leaderboard) -> Option<Pending> {
    (scored_from_weather(board.phase) && board.weather_fetched_at.is_none()).then_some(
        if board.refreshing {
            Pending::Loading
        } else {
            Pending::Unavailable
        },
    )
}

/// The leaderboard's scores: loaded after the page, then every minute while
/// the window is open.
pub async fn leaderboard_rows_fragment(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
    Query(again): Query<Again>,
) -> Response {
    const ID: &str = "leaderboardScores";
    const WHAT: &str = "observations and scores";
    let url = rows_url(&competition_id.to_string());
    let competition = match find_competition(&state, competition_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            error!("leaderboard rows for {competition_id}: {error}");
            return failed(ID, &url, WHAT);
        }
    };
    if competition.event_submission.scoring_rules().is_streak() {
        let now = now();
        let view = competition_view(&state, &competition, now).await;
        return match state.coordinator.get_streak_rounds(competition_id).await {
            Ok(mut rounds) => {
                // Redact open-round picks on public leaderboard so players cannot copy before lock.
                for round in &mut rounds.rounds {
                    if round.status.private_picks() {
                        round.picks.clear();
                    }
                }
                let entries = state
                    .coordinator
                    .get_competition_paid_entries(competition_id)
                    .await
                    .unwrap_or_default();
                let mut names = std::collections::HashMap::new();
                let mut owners = std::collections::HashMap::new();
                for entry in entries {
                    let lookup_key = PublicKey::from_hex(&entry.pubkey)
                        .ok()
                        .map(|key| npub(&key))
                        .unwrap_or_else(|| entry.pubkey.clone());
                    let display = state
                        .users_info
                        .get_display_name_by_pubkey(&lookup_key)
                        .await
                        .ok()
                        .flatten()
                        .filter(|s| !s.trim().is_empty());
                    let display = match display {
                        Some(name) => name,
                        None => state
                            .users_info
                            .get_username_by_pubkey(&lookup_key)
                            .await
                            .ok()
                            .flatten()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| {
                                format!("{}…", &lookup_key[..lookup_key.len().min(12)])
                            }),
                    };
                    names.insert(entry.entry_submission.id, display);
                    owners.insert(entry.entry_submission.id, owner_tag(&lookup_key));
                }
                let cities = cities(&state).await;
                fragment(
                    crate::templates::fragments::leaderboard::streak_board(
                        &view, &rounds, &names, &owners, &cities, now,
                    ),
                    Caching::Public,
                )
            }
            Err(error) => {
                error!("streak rounds for {competition_id}: {error}");
                failed(ID, &url, WHAT)
            }
        };
    }
    let board = match state.leaderboards.get(&competition, FIRST_READ_WAIT).await {
        Ok(board) => board,
        Err(error) => {
            error!("leaderboard for {competition_id}: {error}");
            return failed(ID, &url, WHAT);
        }
    };
    if let Some(pending) = missing_weather(&board) {
        return fragment(
            placeholder(ID, &url, WHAT, pending, again.asked()),
            Caching::Public,
        );
    }
    let now = now();
    let (view, stations) = tokio::join!(
        competition_view(&state, &competition, now),
        state.leaderboards.stations(FIRST_READ_WAIT),
    );
    let stations = stations_by_id(stations.value().map(Vec::as_slice).unwrap_or_default());
    let event = &competition.event_submission;
    let mut board = leaderboard_view(&board, &event.locations, &stations);
    // Nothing is observed before the window opens. A live board picks the highs up at its next
    // refresh; a closed one never refreshes, so it waits for them.
    if now >= event.start_observation_date {
        let window = (event.start_observation_date, event.end_observation_date);
        let wait = if board.phase == Phase::Live {
            Duration::ZERO
        } else {
            HEAT_WAIT
        };
        let highs = state.leaderboards.observed_highs(window, wait).await;
        board.heat = highs
            .value()
            .map(|highs| heat_points(highs, &stations))
            .unwrap_or_default();
    }
    fragment(leaderboard_scores(&view, &board, now), Caching::Public)
}

/// The domain's leaderboard as the page shows it: shared ranks, player names,
/// and a tag the browser matches to mark the viewer's own rows.
fn leaderboard_view(
    board: &Leaderboard,
    locations: &[String],
    stations: &StationsById,
) -> LeaderboardView {
    let live = board.phase == Phase::Live;
    // Every entry's picks at a station see the same observations: the first found will do.
    let reading = |station_id: &str, metric: Metric| {
        board
            .rows
            .iter()
            .flat_map(|row| &row.picks)
            .find(|pick| pick.station_id == station_id && pick.metric == metric)
            .and_then(|pick| pick.observed)
    };
    LeaderboardView {
        readings: locations
            .iter()
            .map(|station_id| StationReadings {
                station_id: station_id.clone(),
                city: station_name(stations, station_id).map(|name| city_name(&name)),
                high: reading(station_id, Metric::TempHigh),
                low: reading(station_id, Metric::TempLow),
                wind: reading(station_id, Metric::WindSpeed),
            })
            .collect(),
        pins: station_pins(locations, stations),
        heat: vec![],
        ownership: ownership(board, locations, stations),
        rows: board
            .rows
            .iter()
            .map(|row| {
                let npub = PublicKey::from_hex(&row.player.pubkey)
                    .ok()
                    .map(|key| npub(&key));
                let name = row.player.name.trim();
                let unnamed = name.is_empty()
                    || (name.len() <= 16 && name.chars().all(|c| c.is_ascii_hexdigit()));
                LeaderboardRow {
                    rank: row.standing.rank,
                    entry_id: row.entry_id.to_string(),
                    player: if unnamed {
                        npub.as_deref()
                            .map(short_npub)
                            .unwrap_or_else(|| "Player".into())
                    } else {
                        name.into()
                    },
                    avatar: row.player.avatar.clone(),
                    owner: npub.as_deref().map(owner_tag).unwrap_or_default(),
                    score: i32::try_from(row.standing.score).unwrap_or(i32::MAX),
                    picks: row
                        .picks
                        .iter()
                        .map(|pick| PickSquare {
                            mark: PickMark::of(pick.state, pick.points),
                            pick: format!(
                                "{} {} · {}",
                                station_name(stations, &pick.station_id)
                                    .map(|name| city_name(&name))
                                    .unwrap_or_else(|| pick.station_id.clone()),
                                pick.metric.label(),
                                pick_text(pick.metric, pick.forecast, pick.rule, &pick.pick),
                            ),
                            captain: pick.captain,
                        })
                        .collect(),
                    max: (live && !row.picks.is_empty()).then(|| {
                        let max: u64 = row.picks.iter().map(PickProgress::max_points).sum();
                        i32::try_from(max).unwrap_or(i32::MAX)
                    }),
                }
            })
            .collect(),
        phase: board.phase,
        updated_at: board.observed_until.or(board.weather_fetched_at),
        any_readings: board
            .rows
            .iter()
            .any(|row| row.picks.iter().any(|pick| pick.observed.is_some())),
        unverified: board.settlement_blocked,
    }
}

/// How the entries split on each row of picks, in the competition's order, with the side the
/// reading so far is on, locked while the window is open if the reading can't leave it.
fn ownership(board: &Leaderboard, locations: &[String], stations: &StationsById) -> Vec<Ownership> {
    let mut rows: Vec<Ownership> = Vec::new();
    for pick in board.rows.iter().flat_map(|row| &row.picks) {
        let side = match pick.pick {
            ValueOptions::Under => 0,
            ValueOptions::Par => 1,
            ValueOptions::Over => 2,
            ValueOptions::Dry | ValueOptions::Rain | ValueOptions::Mix | ValueOptions::Snow => {
                continue;
            }
        };
        let index = rows
            .iter()
            .position(|row| row.station_id == pick.station_id && row.metric == pick.metric)
            .unwrap_or_else(|| {
                rows.push(Ownership {
                    station_id: pick.station_id.clone(),
                    city: station_name(stations, &pick.station_id).map(|name| city_name(&name)),
                    metric: pick.metric,
                    forecast: pick.forecast,
                    observed: pick.observed,
                    rule: pick.rule,
                    counts: [0; 3],
                    right: None,
                    locked: false,
                });
                rows.len() - 1
            });
        rows[index].counts[side] += 1;
    }
    for row in &mut rows {
        let states = side_states(row, row.observed);
        row.right = right_side(&states);
        row.locked = board.phase == Phase::Live && states.contains(&PickState::LockedIn);
    }
    // Entries can skip picks, so the order they come in can split a station's rows.
    rows.sort_by_key(|row| {
        let station = locations.iter().position(|id| *id == row.station_id);
        (station, row.metric)
    });
    rows
}

/// How Under, In range and Over stand on a row of picks with the reading at `observed`.
fn side_states(row: &Ownership, observed: Option<f64>) -> [PickState; 3] {
    [ValueOptions::Under, ValueOptions::Par, ValueOptions::Over]
        .map(|pick| pick_state(&pick, row.metric, row.rule, row.forecast, observed))
}

/// The side that is right so far, of a row's `states`.
fn right_side(states: &[PickState; 3]) -> Option<usize> {
    states
        .iter()
        .position(|state| matches!(state, PickState::LockedIn | PickState::OnTrack))
}

/// Public, like the leaderboard; ownership is highlighted locally without a signature.
pub fn owner_tag(npub: &str) -> String {
    hex::encode(Sha256::digest(npub.as_bytes()))[..16].to_owned()
}

/// An entry's picks, public once entries close (the leaderboard withholds
/// them before). While the window is open they refresh every minute.
pub async fn entry_detail_fragment(
    State(state): State<Arc<AppState>>,
    Path(entry_id): Path<Uuid>,
    Query(again): Query<Again>,
    headers: HeaderMap,
) -> Response {
    const ID: &str = "entryPickScores";
    const WHAT: &str = "picks' readings";
    let url = detail_url(&entry_id.to_string());
    let entry = match state.coordinator.get_entry_by_id(entry_id).await {
        Ok(Some(entry)) => entry,
        Ok(None) => return not_found(&headers, &state, "Entry"),
        Err(error) => {
            error!("entry {entry_id}: {error}");
            return failed(ID, &url, WHAT);
        }
    };
    let competition = match find_competition(&state, entry.event_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return not_found(&headers, &state, "Competition"),
        Err(error) => {
            error!("competition of entry {entry_id}: {error}");
            return failed(ID, &url, WHAT);
        }
    };
    let (board, stations) = tokio::join!(
        state.leaderboards.get(&competition, FIRST_READ_WAIT),
        state.leaderboards.stations(FIRST_READ_WAIT),
    );
    let board = match board {
        Ok(board) => board,
        Err(error) => {
            error!("leaderboard for entry {entry_id}: {error}");
            return failed(ID, &url, WHAT);
        }
    };
    let content = match missing_weather(&board) {
        Some(pending) => placeholder(ID, &url, WHAT, pending, again.asked()),
        None => {
            let stations = stations_by_id(stations.value().map(Vec::as_slice).unwrap_or_default());
            let picks: Vec<PickView> = board
                .rows
                .iter()
                .find(|row| row.entry_id == entry_id)
                .map(|row| {
                    row.picks
                        .iter()
                        .map(|pick| PickView {
                            pick,
                            station_name: station_name(&stations, &pick.station_id),
                        })
                        .collect()
                })
                .unwrap_or_default();
            picks_detail(
                &entry_id.to_string(),
                &picks,
                board.phase,
                board.observed_until.or(board.weather_fetched_at),
                now(),
            )
        }
    };
    page(
        &headers,
        &state,
        "Picks · 5day4cast",
        content,
        Caching::Public,
    )
}

/// A player's own picks before the window opens, signed when they are logged
/// in (see `htmx_auth.js`): the public dialog asks here for what the
/// leaderboard withholds. Anyone else gets the dialog's message again.
pub async fn own_entry_detail_fragment(
    State(state): State<Arc<AppState>>,
    Path(entry_id): Path<Uuid>,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let entry = match state.coordinator.get_entry_by_id(entry_id).await {
        Ok(Some(entry)) => entry,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            // Not swapped: the dialog keeps its message.
            error!("entry {entry_id}: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let competition = match find_competition(&state, entry.event_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            error!("competition of entry {entry_id}: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let now = now();
    let id = entry_id.to_string();
    let owner = auth.is_some_and(|auth| auth.pubkey.to_hex() == entry.pubkey);
    if !owner || crate::domain::leaderboard::phase_of(&competition, now) != Phase::Upcoming {
        return fragment(withheld_picks_detail(&id, now), Caching::Private);
    }
    let (picks, stations) = tokio::join!(
        state
            .leaderboards
            .own_picks(&competition, &entry, FIRST_READ_WAIT),
        state.leaderboards.stations(FIRST_READ_WAIT),
    );
    let stations = stations_by_id(stations.value().map(Vec::as_slice).unwrap_or_default());
    let views: Vec<PickView> = picks
        .iter()
        .map(|pick| PickView {
            pick,
            station_name: station_name(&stations, &pick.station_id),
        })
        .collect();
    fragment(own_picks_detail(&id, &views, now), Caching::Private)
}

/// An entry's picks as the Watch party shows them, in its Cities panel and on our WeatherStar's
/// `pick-tracker` screen, in the picks dialog's words. Public like the dialog, and like it
/// without picks until the window opens, except to the player who made them.
pub async fn entry_progress(
    State(state): State<Arc<AppState>>,
    Path(entry_id): Path<Uuid>,
    MaybeAuth(auth): MaybeAuth,
) -> Response {
    let entry = match state.coordinator.get_entry_by_id(entry_id).await {
        Ok(Some(entry)) => entry,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            error!("entry {entry_id}: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let competition = match find_competition(&state, entry.event_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            error!("competition of entry {entry_id}: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let (board, stations) = tokio::join!(
        state.leaderboards.get(&competition, FIRST_READ_WAIT),
        state.leaderboards.stations(FIRST_READ_WAIT),
    );
    let board = match board {
        Ok(board) => board,
        Err(error) => {
            error!("leaderboard for entry {entry_id}: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let stations = stations_by_id(stations.value().map(Vec::as_slice).unwrap_or_default());
    let opens_at = competition.event_submission.start_observation_date;
    let prizes = in_the_money(
        &super::views::competition_view(&competition, now()),
        board.phase,
        board.rows.iter().any(|row| row.standing.score > 0),
    );
    let rules = competition.event_submission.scoring_rules();
    let mut progress = entry_progress_view(&board, entry_id, opens_at, rules, &prizes, &stations);
    let owner = auth.is_some_and(|auth| auth.pubkey.to_hex() == entry.pubkey);
    if rules.is_streak() {
        let season = state.coordinator.get_streak_rounds(competition.id).await;
        let week = season
            .inspect_err(|error| warn!("rounds of {}: {error}", competition.id))
            .ok()
            .and_then(|season| week_pick(&season, entry_id, owner, &stations));
        let opening = || {
            let pick = entry.entry_submission.opening_pick.as_ref()?;
            let pick = pick.for_entry(entry_id);
            survivor_line(
                &pick.target,
                &pick.metric,
                pick.prediction,
                None,
                None,
                &stations,
            )
        };
        progress.picks = week
            .or_else(|| owner.then(opening).flatten())
            .into_iter()
            .collect();
    } else if owner && board.phase == Phase::Upcoming {
        progress.picks = state
            .leaderboards
            .own_picks(&competition, &entry, FIRST_READ_WAIT)
            .await
            .iter()
            .map(|pick| pick_line(pick, board.phase, &stations))
            .collect();
    }
    ([(header::CACHE_CONTROL, "no-store")], Json(progress)).into_response()
}

/// A Survivor entry's pick of the week: the newest one whose round is closed, or that its player
/// may see.
fn week_pick(
    season: &EventRoundsResponse,
    entry_id: Uuid,
    owner: bool,
    stations: &StationsById,
) -> Option<PickLine> {
    season
        .rounds
        .iter()
        .rev()
        .filter(|round| owner || !round.status.private_picks())
        .find_map(|round| {
            let pick = round.picks.iter().find(|pick| pick.entry_id == entry_id)?;
            let reading = round
                .readings
                .iter()
                .find(|reading| reading.target == pick.target && reading.metric == pick.metric);
            survivor_line(
                &pick.target,
                &pick.metric,
                pick.prediction,
                reading,
                Some(pick.outcome),
                stations,
            )
        })
}

/// A Survivor pick in the season page's words.
fn survivor_line(
    station_id: &str,
    metric: &str,
    prediction: StreakPrediction,
    reading: Option<&StreakReading>,
    outcome: Option<StreakPickOutcome>,
    stations: &StationsById,
) -> Option<PickLine> {
    let metric = [Metric::TempHigh, Metric::TempLow, Metric::WindSpeed]
        .into_iter()
        .find(|known| known.id() == metric)?;
    let side = match (metric, prediction) {
        (Metric::WindSpeed, StreakPrediction::NotUnder) => "Windier",
        (Metric::WindSpeed, StreakPrediction::NotOver) => "Calmer",
        (_, StreakPrediction::NotUnder) => "Warmer",
        (_, StreakPrediction::NotOver) => "Cooler",
    };
    let (standing, mark) = match outcome {
        Some(StreakPickOutcome::Win) => ("Hit", PickMark::Right),
        Some(StreakPickOutcome::Loss) => ("Miss", PickMark::Wrong),
        Some(StreakPickOutcome::Push) => ("Didn't count", PickMark::Void),
        Some(StreakPickOutcome::Pending) | None => ("Waiting for the result", PickMark::Open),
    };
    Some(PickLine {
        city: line_city(stations, station_id),
        stat: metric.id(),
        call: format!("{side} than forecast"),
        forecast: reading
            .and_then(|reading| reading.baseline)
            .map(|value| metric.short_value(value)),
        now: reading
            .and_then(|reading| reading.observed)
            .map(|value| metric.short_value(value)),
        standing,
        mark: mark.class(),
    })
}

#[derive(Debug, PartialEq, Serialize)]
struct EntryProgress {
    /// When the window opens, and the picks show.
    #[serde(with = "time::serde::rfc3339")]
    opens_at: OffsetDateTime,
    /// `3rd of 12`, and the points, once there are picks.
    place: Option<String>,
    points: Option<u64>,
    /// The points as the leaderboard shows them: `53.5 pts`.
    score: Option<String>,
    /// The sats the entry's place would win if the result were the scores now, once a prize
    /// is won by rank and anyone has scored.
    winnings: Option<u64>,
    /// The nearest place above that would win more, when there is one.
    next_prize: Option<NextPrize>,
    /// The points the entry leads the next one by, when its place would win the most, and as the
    /// leaderboard shows them.
    lead: Option<u64>,
    lead_score: Option<String>,
    picks: Vec<PickLine>,
}

#[derive(Debug, PartialEq, Serialize)]
struct NextPrize {
    /// How far behind that place the entry is, 0 when only the tiebreak separates them.
    points: u64,
    /// The points as the leaderboard shows them: `36.8 pts`.
    score: String,
    sats: u64,
}

#[derive(Debug, PartialEq, Serialize)]
struct PickLine {
    city: String,
    /// The oracle's metric id: `temp_high`.
    stat: &'static str,
    /// `Over 52°F`
    call: String,
    /// The forecast the pick was made against: `52°`.
    forecast: Option<String>,
    /// The reading so far: `54°`.
    now: Option<String>,
    /// `Locked in`
    standing: &'static str,
    /// The class the leaderboard colours it with: `is-right`.
    mark: &'static str,
}

fn line_city(stations: &StationsById, station_id: &str) -> String {
    station_name(stations, station_id)
        .map(|name| city_name(&name))
        .unwrap_or_else(|| station_id.to_owned())
}

fn pick_line(pick: &PickProgress, phase: Phase, stations: &StationsById) -> PickLine {
    PickLine {
        city: line_city(stations, &pick.station_id),
        stat: pick.metric.id(),
        call: pick_text(pick.metric, pick.forecast, pick.rule, &pick.pick),
        forecast: pick.forecast.map(|value| pick.metric.short_value(value)),
        now: pick.observed.map(|value| pick.metric.short_value(value)),
        standing: mark_word(mark(pick), phase),
        mark: mark(pick).class(),
    }
}

/// An entry's score as the leaderboard shows it; a Survivor's is its weeks.
fn score_text(rules: ScoringRules, score: u64) -> String {
    if rules.is_streak() {
        rules.format_points(score)
    } else {
        rules.format_score(score)
    }
}

/// `prizes` are what each place would win now, in payout order, as the leaderboard's rows are.
fn entry_progress_view(
    board: &Leaderboard,
    entry_id: Uuid,
    opens_at: OffsetDateTime,
    rules: ScoringRules,
    prizes: &[u64],
    stations: &StationsById,
) -> EntryProgress {
    let place = board
        .rows
        .iter()
        .position(|row| row.entry_id == entry_id && !row.picks.is_empty());
    let row = place.map(|place| &board.rows[place]);
    let prize = |place: usize| prizes.get(place).copied().unwrap_or(0);
    let score = |place: usize| board.rows[place].standing.score;
    let paying = place.filter(|_| !prizes.is_empty());
    let lead = paying
        .filter(|&place| place == 0)
        .and_then(|_| board.rows.get(1))
        .map(|next| score(0).saturating_sub(next.standing.score));
    EntryProgress {
        opens_at,
        place: row.map(|row| format!("{} of {}", ordinal(row.standing.rank), board.rows.len())),
        points: row.map(|row| row.standing.score),
        score: row.map(|row| score_text(rules, row.standing.score)),
        winnings: paying.map(prize),
        next_prize: paying.and_then(|place| {
            let above = (0..place)
                .rev()
                .find(|&above| prize(above) > prize(place))?;
            let points = score(above).saturating_sub(score(place));
            Some(NextPrize {
                points,
                score: score_text(rules, points),
                sats: prize(above),
            })
        }),
        lead,
        lead_score: lead.map(|lead| score_text(rules, lead)),
        picks: row
            .map(|row| row.picks.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|pick| pick_line(pick, board.phase, stations))
            .collect(),
    }
}

/// A competition's leaderboard and how its entries split on each row of picks, as the Watch
/// party's contest channels show them on our WeatherStar's `standings` and `city-board` screens.
/// Public like the leaderboard.
pub async fn contest_board(
    State(state): State<Arc<AppState>>,
    Path(competition_id): Path<Uuid>,
) -> Response {
    let competition = match find_competition(&state, competition_id).await {
        Ok(Some(competition)) => competition,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            error!("board of {competition_id}: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let (board, stations) = tokio::join!(
        state.leaderboards.get(&competition, FIRST_READ_WAIT),
        state.leaderboards.stations(FIRST_READ_WAIT),
    );
    let board = match board {
        Ok(board) => board,
        Err(error) => {
            error!("leaderboard for the board of {competition_id}: {error}");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let stations = stations_by_id(stations.value().map(Vec::as_slice).unwrap_or_default());
    let view = super::views::competition_view(&competition, now());
    let lines: Vec<Vec<PickLine>> = board
        .rows
        .iter()
        .map(|row| {
            let picks = row.picks.iter();
            picks
                .map(|pick| pick_line(pick, board.phase, &stations))
                .collect()
        })
        .collect();
    let board = leaderboard_view(&board, &competition.event_submission.locations, &stations);
    let scored = ran(board.phase) && view.has_ranked_prizes();
    let prizes: Vec<u64> = if scored {
        view.prizes()
            .into_iter()
            .map(|(_, amount)| amount)
            .collect()
    } else {
        vec![]
    };
    let money = in_the_money(
        &view,
        board.phase,
        board.rows.iter().any(|row| row.score > 0),
    );
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(contest_board_view(
            &board,
            view.start,
            scored,
            view.scoring_rules,
            &prizes,
            &money,
            lines,
        )),
    )
        .into_response()
}

#[derive(Debug, PartialEq, Serialize)]
struct ContestBoard {
    #[serde(with = "time::serde::rfc3339")]
    opens_at: OffsetDateTime,
    /// The leaderboard's phase in a word or two, none before the window opens.
    status: Option<&'static str>,
    /// What each paid place wins, best first.
    prizes: Vec<u64>,
    rows: Vec<StandingsRow>,
    /// Each row of picks, in the competition's order; none before the window opens, while picks
    /// are private.
    cities: Vec<CityLine>,
    /// The rows of picks nearest to putting another side right while the window is open, nearest
    /// first.
    close_calls: Vec<CloseCall>,
}

#[derive(Debug, PartialEq, Serialize)]
struct StandingsRow {
    /// Follows a row as it moves.
    entry: String,
    /// `2nd`, shared by ties, once anyone has scored.
    place: Option<String>,
    player: String,
    points: Option<i32>,
    /// The points as the leaderboard shows them: `91.9 pts`.
    score: Option<String>,
    /// What the row's place would win if the result were the scores now.
    sats: Option<u64>,
    /// Each pick's class, as the leaderboard colours it: `is-right`.
    picks: Vec<&'static str>,
    /// The same picks in full, for the Watch party's leaderboard.
    lines: Vec<PickLine>,
}

#[derive(Debug, PartialEq, Serialize)]
struct CityLine {
    city: String,
    /// The oracle's metric id: `temp_high`.
    stat: &'static str,
    /// The reading so far: `54°`.
    now: Option<String>,
    /// Under, In range and Over.
    sides: Vec<Side>,
    /// The side the reading so far is on.
    right: Option<usize>,
    /// The reading can't leave its side before the window closes, or the result is final.
    locked: bool,
}

#[derive(Debug, PartialEq, Serialize)]
struct CloseCall {
    city: String,
    /// The oracle's metric id: `temp_high`.
    stat: &'static str,
    /// The reading so far: `53°`.
    now: Option<String>,
    /// How far the reading has to move, to the nearest whole degree or knot, at least one: `2°`.
    gap: String,
    /// The side that would be right then: `Over 54.5°`.
    next: String,
    /// The entries on that side, who would gain its points.
    gain: usize,
    /// The entries on the side right now, who would lose them.
    lose: usize,
}

#[derive(Debug, PartialEq, Serialize)]
struct Side {
    /// `Under 52°`, `52-54°`, `Over 54°`.
    covers: String,
    entries: usize,
}

/// `scored`: the entries have scores, as the leaderboard shows them; `money`: what each place
/// would win now, and `lines` each entry's picks, both in the rows' order.
fn contest_board_view(
    board: &LeaderboardView,
    opens_at: OffsetDateTime,
    scored: bool,
    rules: ScoringRules,
    prizes: &[u64],
    money: &[u64],
    lines: Vec<Vec<PickLine>>,
) -> ContestBoard {
    // Until someone scores, everyone would share first place: no places yet.
    let ranked = scored && board.rows.iter().any(|row| row.score != 0);
    let mut lines = lines.into_iter();
    ContestBoard {
        opens_at,
        status: match board.phase {
            Phase::Upcoming => None,
            Phase::Live => Some("Live"),
            Phase::AwaitingResult => Some("Window closed"),
            Phase::Scored | Phase::Expired => Some("Final"),
            Phase::Unfilled | Phase::Cancelled | Phase::Failed => Some("Didn't run"),
        },
        prizes: prizes.to_vec(),
        rows: board
            .rows
            .iter()
            .enumerate()
            .map(|(position, row)| StandingsRow {
                entry: row.entry_id.clone(),
                place: ranked.then(|| ordinal(row.rank)),
                player: row.player.clone(),
                points: scored.then_some(row.score),
                score: scored.then(|| score_text(rules, row.score.max(0).unsigned_abs().into())),
                sats: money.get(position).copied(),
                picks: row.picks.iter().map(|square| square.mark.class()).collect(),
                lines: lines.next().unwrap_or_default(),
            })
            .collect(),
        cities: board
            .ownership
            .iter()
            .map(|row| CityLine {
                city: row.city.clone().unwrap_or_else(|| row.station_id.clone()),
                stat: row.metric.id(),
                now: row.observed.map(|value| row.metric.short_value(value)),
                sides: side_covers(row)
                    .into_iter()
                    .zip(row.counts)
                    .map(|(covers, entries)| Side { covers, entries })
                    .collect(),
                right: row.right,
                locked: row.locked || board.phase == Phase::Scored,
            })
            .collect(),
        close_calls: close_calls(board),
    }
}

/// How many close calls the board names at most.
const CLOSE_CALLS: usize = 5;
/// How far a reading can be from another side and still be a close call: five degrees or knots,
/// in tenths.
const CLOSE_CALL_TENTHS: u32 = 50;

/// The rows whose reading is nearest to putting another side right, moving the way it still can,
/// while the window is open and anyone has a pick on either side.
fn close_calls(board: &LeaderboardView) -> Vec<CloseCall> {
    if board.phase != Phase::Live {
        return vec![];
    }
    let mut calls: Vec<(u32, &Ownership, usize, usize)> = board
        .ownership
        .iter()
        .filter(|row| !row.locked)
        .filter_map(|row| {
            let (observed, right) = (row.observed?, row.right?);
            let step = match row.metric.trend() {
                Trend::Rises => 0.1,
                Trend::Falls => -0.1,
                Trend::PhaseLattice => return None,
            };
            // The scorer's own comparisons, so rounding and inclusive bounds count as it counts them.
            (1..=CLOSE_CALL_TENTHS).find_map(|tenths| {
                let next =
                    right_side(&side_states(row, Some(observed + step * f64::from(tenths))))?;
                (next != right).then_some((tenths, row, right, next))
            })
        })
        .filter(|&(_, row, right, next)| row.counts[right] + row.counts[next] > 0)
        .collect();
    calls.sort_by_key(|&(tenths, ..)| tenths);
    calls
        .into_iter()
        .take(CLOSE_CALLS)
        .map(|(tenths, row, right, next)| CloseCall {
            city: row.city.clone().unwrap_or_else(|| row.station_id.clone()),
            stat: row.metric.id(),
            now: row.observed.map(|value| row.metric.short_value(value)),
            gap: row
                .metric
                .short_value((f64::from(tenths) / 10.0).round().max(1.0)),
            next: side_covers(row)[next].clone(),
            gain: row.counts[next],
            lose: row.counts[right],
        })
        .collect()
}

/// What Under, In range and Over cover on a row of picks, short enough for a third of a
/// WeatherStar line, or with no forecast to measure from, just their names.
fn side_covers(row: &Ownership) -> [String; 3] {
    let Some((low, high)) = side_bounds(row.forecast, row.rule) else {
        return [ValueOptions::Under, ValueOptions::Par, ValueOptions::Over]
            .map(|side| pick_word(&side, row.rule).to_owned());
    };
    let (metric, unit) = (row.metric, row.metric.short_unit());
    let middle = if high > low {
        format!(
            "{}-{}",
            bound(metric, low).trim_end_matches(unit),
            bound(metric, high)
        )
    } else {
        format!("Exactly {}", bound(metric, low))
    };
    [
        format!("Under {}", bound(metric, low)),
        middle,
        format!("Over {}", bound(metric, high)),
    ]
}

#[cfg(test)]
mod account_page_tests {
    use crate::api::routes::ACCOUNT_PAGES;

    /// Every page that needs an account must be signed by the htmx extension.
    /// `/watch` shipped in v2.28.0 without this, so logging in and opening the
    /// Watch party left a blank page: the request went unsigned, the server
    /// answered 401, and htmx swapped nothing.
    #[test]
    fn every_account_page_is_signed_by_the_htmx_extension() {
        let script = include_str!("../../../../../coordinator-templates/src/shared/htmx_auth.js");
        let required = script
            .split("const AUTH_OPTIONAL")
            .next()
            .expect("AUTH_REQUIRED is declared before AUTH_OPTIONAL");
        for path in ACCOUNT_PAGES {
            let pattern = format!(r"/^\{path}$/");
            assert!(
                required.contains(&pattern),
                "{path} answers 401 unsigned but is not in AUTH_REQUIRED; expected {pattern}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::leaderboard::{LeaderboardRow, Player, Rule, Standing},
        infra::{
            oracle::{ScoringRules, WeatherChoices},
            oracle_weather::Station,
        },
    };
    use time::macros::datetime;

    fn view(id: &str, phase: Phase, start_offset_minutes: i64) -> CompetitionView {
        let start = datetime!(2026-09-24 12:00 UTC) + time::Duration::minutes(start_offset_minutes);
        CompetitionView {
            id: id.to_owned(),
            phase,
            start,
            end: start + time::Duration::minutes(10),
            signing: start + time::Duration::minutes(15),
            expiry: None,
            entry_fee: 5000,
            ticket_price: 5250,
            network_fee: None,
            service_fee_percent: "5%".into(),
            total_pool: 15000,
            total_entries: 1,
            total_allowed_entries: 3,
            paid_places: 1,
            can_enter: phase == Phase::Upcoming,
            number_of_values_per_entry: 9,
            max_entries_per_player: 1,
            name: None,
            locations: vec!["KPWM".into()],
            scoring_rules: ScoringRules::Fixed,
            metrics: Metric::DEFAULT.to_vec(),
            window_shape: None,
            refunds: RefundProgress::default(),
            pot_refunded: false,
            refund_shares: None,
            queue: Queue::Single,
            unlisted: false,
            funding: None,
            streak: None,
        }
    }

    fn season_rules() -> serde_json::Value {
        serde_json::json!({
            "total_rounds": 12, "round_interval_secs": 604_800, "observation_window_secs": 86_400
        })
    }

    /// Each contest's label, cities, how many of them the player picked, and the player's entries.
    fn watched(contests: &[WatchContest]) -> Vec<(&str, Vec<&str>, usize, usize)> {
        contests
            .iter()
            .map(|contest| {
                let cities = contest.cities.iter().map(|city| city.name.as_str());
                (
                    contest.label.as_str(),
                    cities.collect(),
                    contest.picked,
                    contest.mine.len(),
                )
            })
            .collect()
    }

    #[test]
    fn the_watch_party_offers_the_listed_competitions_still_running() {
        let mut named = view("a", Phase::Live, -5);
        named.name = Some("Lake Effect".into());
        // The oracle doesn't list KXXX, so it is left out.
        named.locations = vec!["KBUF".into(), "KXXX".into()];
        let mut unnamed = view("b", Phase::Upcoming, 60);
        unnamed.locations = vec!["KBUF".into(), "KSYR".into()];
        unnamed.total_entries = 0;
        let mut scored = view("c", Phase::Scored, -60);
        scored.locations = vec!["KSYR".into()];
        let mut unlisted = named.clone();
        (unlisted.id, unlisted.unlisted) = ("d".into(), true);
        let mut empty = named.clone();
        empty.id = "e".into();
        empty.total_entries = 0;

        let contests = lineup(&[named, unnamed, scored, unlisted, empty], &[], &upstate());
        assert_eq!(
            watched(&contests),
            [
                ("Lake Effect", vec!["Buffalo, NY"], 0, 0),
                (
                    "Buffalo, NY · Syracuse, NY",
                    vec!["Buffalo, NY", "Syracuse, NY"],
                    0,
                    0
                ),
            ]
        );
        assert_eq!(contests[0].cities[0].station.as_deref(), Some("KBUF"));
        assert_eq!(contests[0].cities[0].region, Some("ne"));
    }

    /// A queue split into pools has an empty board, so its pools are what there is to watch.
    #[test]
    fn a_queues_pools_stand_in_for_it() {
        use crate::templates::pages::competitions::{PoolOf, QueueView};

        let contest = |id: &str, queue| {
            let mut contest = view(id, Phase::Live, -5);
            contest.name = Some("Chowda Fest".into());
            contest.locations = vec!["KBUF".into()];
            contest.queue = queue;
            contest
        };
        let pool = |id: &str, parent: &str, index| {
            let parent_id = parent.to_owned();
            contest(
                id,
                Queue::Pool(PoolOf {
                    parent_id,
                    index: Some(index),
                }),
            )
        };
        let queued = |id: &str| {
            contest(
                id,
                Queue::Queued(QueueView {
                    min_players: None,
                    max_players: 20,
                    entries: None,
                    max_entries: None,
                    held: None,
                    pools: vec![],
                }),
            )
        };
        let mut hidden = queued("hidden");
        hidden.unlisted = true;
        let competitions = [
            queued("one"),
            pool("one-1", "one", 0),
            queued("two"),
            pool("two-1", "two", 0),
            pool("two-2", "two", 1),
            hidden,
            pool("hidden-1", "hidden", 0),
        ];
        let contests = lineup(&competitions, &[], &upstate());
        let shown: Vec<_> = contests
            .iter()
            .map(|contest| {
                (
                    contest.id.as_str(),
                    contest.queue.as_deref(),
                    &*contest.label,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("one-1", Some("one"), "Chowda Fest"),
                ("two-1", Some("two"), "Chowda Fest · Pool 1"),
                ("two-2", Some("two"), "Chowda Fest · Pool 2"),
            ]
        );
    }

    #[test]
    fn the_watch_party_puts_a_players_own_cities_first() {
        let lake = "0193f3a0-0000-7000-8000-000000000001";
        let unlisted = "0193f3a0-0000-7000-8000-000000000002";
        let scored = "0193f3a0-0000-7000-8000-000000000003";
        let mut competitions = [
            view(lake, Phase::Live, -5),
            view(unlisted, Phase::Upcoming, 60),
            view(scored, Phase::Scored, -60),
        ];
        competitions[0].name = Some("Lake Effect".into());
        competitions[0].streak = serde_json::from_value(season_rules()).unwrap();
        for competition in &mut competitions {
            competition.locations = vec!["KBUF".into(), "KSYR".into()];
        }
        competitions[1].unlisted = true;
        let second = AddEventEntry {
            id: Uuid::from_u128(2),
            ..submission(lake, &["KSYR"])
        };
        let first = AddEventEntry {
            id: Uuid::from_u128(1),
            ..submission(lake, &["KSYR"])
        };
        let entries = [
            second,
            first,
            submission(unlisted, &["KBUF", "KSYR"]),
            submission(scored, &["KBUF"]),
        ];

        let contests = lineup(&competitions, &entries, &upstate());
        assert_eq!(
            watched(&contests),
            [
                (
                    "Lake Effect · Survivor",
                    vec!["Syracuse, NY", "Buffalo, NY"],
                    1,
                    2
                ),
                (
                    "Buffalo, NY · Syracuse, NY",
                    vec!["Buffalo, NY", "Syracuse, NY"],
                    2,
                    1
                ),
            ]
        );
        assert_eq!(
            contests[0].mine,
            [Uuid::from_u128(1), Uuid::from_u128(2)].map(|id| id.to_string())
        );
    }

    #[test]
    fn owner_tags_are_stable_and_short() {
        let tag = owner_tag("npub1example");
        assert_eq!(tag.len(), 16);
        assert_eq!(tag, owner_tag("npub1example"));
        assert_ne!(tag, owner_tag("npub1other"));
    }

    /// Entries that skip picks name the rows out of order; each station's still come together,
    /// in the competition's order.
    #[test]
    fn a_stations_ownership_rows_come_together() {
        let entry = |picks: &[(&str, Metric)]| LeaderboardRow {
            entry_id: Uuid::nil(),
            player: Player {
                name: String::new(),
                pubkey: String::new(),
                avatar: None,
            },
            standing: Standing { rank: 1, score: 0 },
            picks: picks
                .iter()
                .map(|(station_id, metric)| PickProgress {
                    station_id: (*station_id).into(),
                    metric: *metric,
                    pick: ValueOptions::Over,
                    captain: false,
                    rules: crate::infra::oracle::ScoringRules::Lines,
                    rule: None,
                    forecast: None,
                    observed: None,
                    state: PickState::Pending,
                    points: 0,
                    hit: false,
                    hours_covered: 0.0,
                    hours_total: 24.0,
                })
                .collect(),
        };
        let board = Leaderboard {
            phase: Phase::Live,
            provisional: true,
            rows: vec![
                entry(&[("KJFK", Metric::WindSpeed), ("KORD", Metric::TempLow)]),
                entry(&[("KORD", Metric::TempHigh), ("KJFK", Metric::TempHigh)]),
            ],
            weather_fetched_at: None,
            refreshing: false,
            observed_until: None,
            settlement_blocked: false,
        };
        let locations = ["KORD".to_owned(), "KJFK".to_owned()];
        let rows = ownership(&board, &locations, &StationsById::new());
        let order: Vec<_> = rows
            .iter()
            .map(|row| (row.station_id.as_str(), row.metric))
            .collect();
        assert_eq!(
            order,
            [
                ("KORD", Metric::TempHigh),
                ("KORD", Metric::TempLow),
                ("KJFK", Metric::TempHigh),
                ("KJFK", Metric::WindSpeed),
            ]
        );
    }

    #[test]
    fn only_scores_from_weather_wait_for_it() {
        for phase in [
            Phase::Live,
            Phase::AwaitingResult,
            Phase::Scored,
            Phase::Expired,
        ] {
            assert!(scored_from_weather(phase), "{phase:?}");
        }
        for phase in [
            Phase::Upcoming,
            Phase::Unfilled,
            Phase::Cancelled,
            Phase::Failed,
        ] {
            assert!(!scored_from_weather(phase), "{phase:?}");
        }
    }

    /// The Pick tracker reads an entry's picks in the picks dialog's words, and before the
    /// window opens gets none, as the dialog does.
    #[test]
    fn an_entrys_progress_reads_like_its_picks() {
        let entry_id = Uuid::from_u128(7);
        let pick = |station_id: &str, metric, pick, observed, state| PickProgress {
            station_id: String::from(station_id),
            metric,
            pick,
            captain: false,
            rules: crate::infra::oracle::ScoringRules::Fixed,
            rule: Some(Rule::Fixed),
            forecast: Some(52.0),
            observed,
            state,
            points: 0,
            hit: false,
            hours_covered: 6.0,
            hours_total: 24.0,
        };
        let row = |entry_id, rank, score, picks| LeaderboardRow {
            entry_id,
            player: Player {
                name: String::new(),
                pubkey: String::new(),
                avatar: None,
            },
            standing: Standing { rank, score },
            picks,
        };
        let leader = Uuid::from_u128(1);
        let mut board = Leaderboard {
            phase: Phase::Live,
            provisional: true,
            rows: vec![
                row(
                    leader,
                    1,
                    20,
                    vec![pick(
                        "KBUF",
                        Metric::TempLow,
                        ValueOptions::Under,
                        Some(50.0),
                        PickState::LockedIn,
                    )],
                ),
                row(
                    entry_id,
                    2,
                    10,
                    vec![
                        pick(
                            "KBUF",
                            Metric::TempHigh,
                            ValueOptions::Over,
                            Some(54.0),
                            PickState::LockedIn,
                        ),
                        pick(
                            "KSYR",
                            Metric::WindSpeed,
                            ValueOptions::Par,
                            None,
                            PickState::Pending,
                        ),
                    ],
                ),
            ],
            weather_fetched_at: None,
            refreshing: false,
            observed_until: None,
            settlement_blocked: false,
        };
        let opens_at = OffsetDateTime::UNIX_EPOCH;

        let progress = entry_progress_view(
            &board,
            entry_id,
            opens_at,
            ScoringRules::Showdown,
            &[700, 300],
            &upstate(),
        );
        assert_eq!(progress.place.as_deref(), Some("2nd of 2"));
        assert_eq!(progress.points, Some(10));
        assert_eq!(progress.score.as_deref(), Some("1.0 pts"));
        // Second place's prize, or nothing at a place no prize pays, and how far behind the
        // place above it is, which first place leads by.
        assert_eq!(progress.winnings, Some(300));
        assert_eq!(
            progress.next_prize,
            Some(NextPrize {
                points: 10,
                score: "1.0 pts".into(),
                sats: 700
            })
        );
        assert_eq!(progress.lead, None);
        let out = entry_progress_view(
            &board,
            entry_id,
            opens_at,
            ScoringRules::Showdown,
            &[1000],
            &upstate(),
        );
        assert_eq!(out.winnings, Some(0));
        assert_eq!(
            out.next_prize,
            Some(NextPrize {
                points: 10,
                score: "1.0 pts".into(),
                sats: 1000
            })
        );
        let first = entry_progress_view(
            &board,
            leader,
            opens_at,
            ScoringRules::Showdown,
            &[700, 300],
            &upstate(),
        );
        assert_eq!((first.next_prize, first.lead), (None, Some(10)));
        assert_eq!(first.lead_score.as_deref(), Some("1.0 pts"));
        assert_eq!(
            progress.picks,
            [
                PickLine {
                    city: "Buffalo, NY".into(),
                    stat: "temp_high",
                    call: "Over 52°F".into(),
                    forecast: Some("52°".into()),
                    now: Some("54°".into()),
                    standing: "Locked in",
                    mark: "is-right",
                },
                PickLine {
                    city: "Syracuse, NY".into(),
                    stat: "wind_speed",
                    call: "Exactly 52 knots".into(),
                    forecast: Some("52 kt".into()),
                    now: None,
                    standing: "No reading yet",
                    mark: "is-open",
                },
            ]
        );

        board.phase = Phase::Upcoming;
        board.rows[0].picks.clear();
        board.rows[1].picks.clear();
        let progress = entry_progress_view(
            &board,
            entry_id,
            opens_at,
            ScoringRules::Showdown,
            &[],
            &upstate(),
        );
        assert_eq!(
            progress,
            EntryProgress {
                opens_at,
                place: None,
                points: None,
                score: None,
                winnings: None,
                next_prize: None,
                lead: None,
                lead_score: None,
                picks: vec![],
            }
        );
    }

    /// A Survivor entry's picks are the season's, and an open week's shows to its player alone.
    #[test]
    fn a_survivor_entry_shows_its_pick_of_the_week() {
        let entry_id = Uuid::from_u128(7);
        let round = |number: u32, status: &str, outcome: &str, observed: Option<f64>| {
            serde_json::json!({
                "round_number": number,
                "status": status,
                "open_at": "2026-12-14T00:00:00Z",
                "start_observation_date": "2026-12-20T00:00:00Z",
                "end_observation_date": "2026-12-21T00:00:00Z",
                "readings": [{
                    "target": "KBUF", "metric": "temp_low", "baseline": 20.0, "observed": observed
                }],
                "picks": [{
                    "round_number": number, "entry_id": entry_id, "target": "KBUF",
                    "metric": "temp_low", "prediction": "not_over",
                    "submitted_at": "2026-12-15T00:00:00Z", "outcome": outcome,
                    "margin_tenths": 0
                }],
            })
        };
        let season = |rounds: Vec<serde_json::Value>| -> EventRoundsResponse {
            serde_json::from_value(serde_json::json!({
                "event_id": entry_id,
                "streak": season_rules(),
                "standings": [],
                "rounds": rounds,
            }))
            .unwrap()
        };
        let settled = round(1, "settled", "win", Some(18.0));
        let weeks = season(vec![settled, round(2, "open", "pending", None)]);

        let theirs = week_pick(&weeks, entry_id, false, &upstate()).unwrap();
        assert_eq!(
            theirs,
            PickLine {
                city: "Buffalo, NY".into(),
                stat: "temp_low",
                call: "Cooler than forecast".into(),
                forecast: Some("20°".into()),
                now: Some("18°".into()),
                standing: "Hit",
                mark: "is-right",
            }
        );
        let mine = week_pick(&weeks, entry_id, true, &upstate()).unwrap();
        assert_eq!((mine.standing, mine.now), ("Waiting for the result", None));
        let open = season(vec![round(1, "open", "pending", None)]);
        assert_eq!(week_pick(&open, entry_id, false, &upstate()), None);
    }

    /// The Standings screen places the rows once anyone has scored, ties sharing a place, with
    /// what each place in the money would win now, and the City board says what each side of a
    /// row of picks covers and how many entries took it.
    #[test]
    fn a_contest_board_places_the_rows_and_splits_the_picks() {
        let row =
            |entry: &str, rank, score| crate::templates::fragments::leaderboard::LeaderboardRow {
                rank,
                entry_id: entry.into(),
                player: format!("Player {entry}"),
                avatar: None,
                owner: String::new(),
                score,
                picks: vec![PickSquare {
                    mark: PickMark::Right,
                    pick: String::new(),
                    captain: false,
                }],
                max: None,
            };
        let mut board = LeaderboardView {
            rows: vec![row("a", 1, 20), row("b", 2, 10), row("c", 2, 10)],
            phase: Phase::Live,
            updated_at: None,
            any_readings: true,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        let opens_at = OffsetDateTime::UNIX_EPOCH;

        let standings = contest_board_view(
            &board,
            opens_at,
            true,
            ScoringRules::Showdown,
            &[700, 300],
            &[700, 300],
            vec![],
        );
        assert_eq!(standings.status, Some("Live"));
        let places: Vec<_> = standings
            .rows
            .iter()
            .map(|row| (row.place.as_deref(), row.score.as_deref(), row.sats))
            .collect();
        assert_eq!(
            places,
            [
                (Some("1st"), Some("2.0 pts"), Some(700)),
                (Some("2nd"), Some("1.0 pts"), Some(300)),
                (Some("2nd"), Some("1.0 pts"), None),
            ]
        );
        assert_eq!(standings.rows[0].picks, ["is-right"]);

        let split = |metric, rule, counts, observed, right| Ownership {
            station_id: "KBUF".into(),
            city: Some("Buffalo, NY".into()),
            metric,
            forecast: Some(53.0),
            observed,
            rule: Some(rule),
            counts,
            right,
            locked: false,
        };
        board.ownership = vec![
            split(
                Metric::TempHigh,
                Rule::Line {
                    lower: -1.0,
                    upper: 1.5,
                },
                [4, 9, 7],
                Some(53.4),
                Some(1),
            ),
            split(Metric::WindSpeed, Rule::Fixed, [1, 0, 2], None, None),
            split(
                Metric::TempLow,
                Rule::Line {
                    lower: -1.0,
                    upper: 1.5,
                },
                [5, 3, 2],
                Some(52.3),
                Some(1),
            ),
        ];
        let cities = contest_board_view(
            &board,
            opens_at,
            true,
            ScoringRules::Showdown,
            &[],
            &[],
            vec![],
        )
        .cities;
        let covers = |line: &CityLine| {
            line.sides
                .iter()
                .map(|side| format!("{} {}", side.covers, side.entries))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            covers(&cities[0]),
            ["Under 52° 4", "52-54.5° 9", "Over 54.5° 7"]
        );
        assert_eq!(
            (cities[0].stat, cities[0].now.as_deref(), cities[0].right),
            ("temp_high", Some("53°"), Some(1))
        );
        assert_eq!(
            covers(&cities[1]),
            ["Under 53 kt 1", "Exactly 53 kt 0", "Over 53 kt 2"]
        );
        assert!(!cities[0].locked);

        // The low has 0.4° to fall before Under is right, and the high 1.4° to rise before Over
        // is; a row without a reading is no close call.
        let calls = contest_board_view(
            &board,
            opens_at,
            true,
            ScoringRules::Showdown,
            &[],
            &[],
            vec![],
        )
        .close_calls;
        let call = |call: &CloseCall| {
            format!(
                "{} {} {} from {}: {} gain, {} lose",
                call.city, call.stat, call.gap, call.next, call.gain, call.lose
            )
        };
        assert_eq!(
            calls.iter().map(call).collect::<Vec<_>>(),
            [
                "Buffalo, NY temp_low 1° from Under 52°: 5 gain, 3 lose",
                "Buffalo, NY temp_high 1° from Over 54.5°: 7 gain, 9 lose",
            ]
        );

        // Once the result is final, no reading can leave its side.
        board.phase = Phase::Scored;
        let final_board = contest_board_view(
            &board,
            opens_at,
            true,
            ScoringRules::Showdown,
            &[],
            &[],
            vec![],
        );
        assert!(final_board.cities.iter().all(|line| line.locked));
        assert!(final_board.close_calls.is_empty());

        // Before the window opens nobody has scored, so there are no places or winnings yet.
        for row in &mut board.rows {
            row.score = 0;
        }
        board.phase = Phase::Upcoming;
        let standings = contest_board_view(
            &board,
            opens_at,
            true,
            ScoringRules::Showdown,
            &[700, 300],
            &[],
            vec![],
        );
        assert_eq!(standings.status, None);
        assert!(standings
            .rows
            .iter()
            .all(|row| row.place.is_none() && row.sats.is_none()));
    }

    /// Buffalo and Syracuse, as the oracle lists them.
    fn upstate() -> StationsById {
        let station = |id: &str, name: &str, latitude, longitude| Station {
            station_id: id.into(),
            station_name: name.into(),
            state: "NY".into(),
            iata_id: String::new(),
            elevation_m: None,
            latitude,
            longitude,
        };
        stations_by_id(&[
            station("KBUF", "Buffalo/Greater Buffalo Intl", 42.94, -78.73),
            station("KSYR", "Syracuse/Hancock Intl", 43.11, -76.10),
        ])
    }

    /// An entry in `event_id` with a pick at each of `stations`.
    fn submission(event_id: &str, stations: &[&str]) -> AddEventEntry {
        AddEventEntry {
            opening_pick: None,
            id: Uuid::nil(),
            event_id: event_id.parse().unwrap(),
            expected_observations: stations
                .iter()
                .map(|station| WeatherChoices {
                    stations: (*station).into(),
                    wind_speed: None,
                    temp_high: Some(ValueOptions::Over),
                    temp_low: None,
                    ..Default::default()
                })
                .collect(),
            captain: None,
        }
    }
}
