use maud::{html, Markup};

use crate::domain::{EligiblePayout, PlayerRecoveryRelay, RecoveryRecordSummary};
use crate::templates::components::avatar_picker;
use crate::templates::format::{copyable_id, sats};

/// Whether the player's last downloaded recovery file is still up to date with their records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryBackupNotice {
    /// Recovery records are disabled on this deployment.
    Off,
    /// Recovery records are enabled and either up to date or no entries exist yet.
    Current,
    /// Player has active entries and has never downloaded their recovery file.
    NeverDownloaded,
    /// Recovery records changed since the player's last download.
    RecordsChanged,
    /// A competition contract was signed since the player's last download.
    ContractSigned,
}

impl RecoveryBackupNotice {
    pub fn from_state(
        enabled: bool,
        downloaded_at: Option<i64>,
        summary: RecoveryRecordSummary,
    ) -> Self {
        if !enabled {
            return Self::Off;
        }
        match downloaded_at {
            Some(dl) => {
                if summary.latest_contract_at.is_some_and(|t| t > dl) {
                    Self::ContractSigned
                } else if summary.latest_record_at.is_some_and(|t| t > dl) {
                    Self::RecordsChanged
                } else {
                    Self::Current
                }
            }
            None => {
                if summary.latest_contract_at.is_some() {
                    Self::ContractSigned
                } else if summary.has_entries {
                    Self::NeverDownloaded
                } else {
                    Self::Current
                }
            }
        }
    }

    pub fn enabled(self) -> bool {
        self != Self::Off
    }

    pub fn stale_kind(self) -> Option<&'static str> {
        match self {
            Self::ContractSigned => Some("contract"),
            Self::RecordsChanged => Some("records"),
            Self::NeverDownloaded => Some("never"),
            Self::Off | Self::Current => None,
        }
    }
}

/// One-line explanation shared between the post-entry prompt and the Wallet page.
pub const RECOVERY_FILES_ONE_LINER: &str = "Your recovery file holds your encrypted entries and signed contracts, 5day4cast-recovery.html is the offline tool that reads them, and your recovery key (nsec) unlocks them — your password alone recovers nothing once this site is gone.";

/// The Wallet page: where winnings go, the name the player shows on leaderboards and the avatar
/// after it, their recovery file, then payout status and invoice fallback. Each entry retains
/// its authorized address; the profile address is a default for future entries only.
/// `recovery_notice` controls the recovery file downloads and stale-records notice; `satchel`,
/// the Satchel wallet's origin when configured, a Lightning Address from it.
#[allow(clippy::too_many_arguments)]
pub fn payouts_page(
    payouts: &[EligiblePayout],
    lightning_address: Option<&str>,
    display_name: Option<&str>,
    username: Option<&str>,
    avatar: Option<&str>,
    recovery_notice: RecoveryBackupNotice,
    satchel: Option<&str>,
    player_relays: &[PlayerRecoveryRelay],
) -> Markup {
    html! {
        div id="payouts" class="account-page wallet-page" {
            div {
                h1 class="title page-title" { "Wallet" }

                @if let Some(stale) = recovery_notice.stale_kind() {
                    (recovery_stale_notice(recovery_notice, stale, username))
                }

                div class="wallet-cards" {
                    section class="wallet-card" {
                        h2 class="striped-title" { "Winnings go to" }
                        (lightning_address_panel(lightning_address, satchel))
                    }
                    section class="wallet-card" {
                        h2 class="striped-title" { "Leaderboard name" }
                        (display_name_panel(display_name, username))
                    }
                    @if recovery_notice.enabled() || username.is_some() {
                        section class="wallet-card" {
                            h2 class="striped-title" { "Account safety" }
                            @if let Some(username) = username {
                                (show_recovery_key_panel(username))
                            }
                            @if recovery_notice.enabled() {
                                (recovery_file_link())
                                (recovery_relays_panel(player_relays, username.is_none()))
                            }
                        }
                    }
                    section class="wallet-card avatar-card" {
                        h2 class="striped-title" { "Avatar" }
                        (avatar_panel(avatar))
                    }
                }

                h2 class="title striped-title" { "Payouts" }
                @if payouts.is_empty() {
                    (no_payouts())
                } @else {
                    div class="table-container" {
                        table class="table is-fullwidth is-card-mobile board" {
                            thead {
                                tr {
                                    th { "Contest" }
                                    th { "Entry" }
                                    th { "Amount" }
                                    th { "Status" }
                                    th { "Action" }
                                }
                            }
                            tbody {
                                @for payout in payouts {
                                    tr class=(status_class(&payout.status)) {
                                        td data-label="Contest" {
                                            a class="board-link" href=(format!("/competitions/{}/leaderboard", payout.competition_id))
                                              hx-get=(format!("/competitions/{}/leaderboard", payout.competition_id))
                                              hx-target="#main-content" hx-push-url="true" { "Leaderboard" }
                                        }
                                        td data-label="Entry" { (copyable_id(&payout.entry_id.to_string())) }
                                        td data-label="Amount" { b class="sats" { (sats(payout.amount_sats)) } }
                                        td data-label="Status" { (payout.status) }
                                        td data-label="Action" {
                                            div class="payout-actions" {
                                                @if let Some(address) = &payout.automatic_lightning_address {
                                                    p class="is-size-7 mb-2" { "Automatic payout to " (address) }
                                                }
                                                @if payout.escrow_enabled {
                                                    @if payout.allow_invoice_fallback && matches!(payout.status.as_str(), "Awaiting invoice" | "Queued automatically" | "Retrying automatically") {
                                                        button class="button is-light is-small"
                                                            data-entry-id=(payout.entry_id)
                                                            data-competition-id=(payout.competition_id)
                                                            data-payout-amount=(payout.amount_sats)
                                                            data-payout-action="invoice" {
                                                            "Use invoice"
                                                        }
                                                    }
                                                } @else if payout.allow_invoice_fallback {
                                                    button class="button is-warning is-light is-small"
                                                        data-entry-id=(payout.entry_id)
                                                        data-competition-id=(payout.competition_id)
                                                        data-payout-amount=(payout.amount_sats)
                                                        data-legacy="true"
                                                        data-payout-action="invoice" {
                                                        "Legacy recovery"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                div id="payoutsError" class="notification is-danger hidden" {}
            }
        }
    }
}

/// The class a payout's row takes for its status, which sets its stripes: paid, waiting on the
/// player, or on its way.
fn status_class(status: &str) -> &'static str {
    match status {
        "Awaiting invoice" => "is-due",
        status if status.starts_with("Paid") => "is-paid",
        _ => "is-waiting",
    }
}

/// The account's payout address with an inline form to change it.
fn lightning_address_panel(lightning_address: Option<&str>, satchel: Option<&str>) -> Markup {
    html! {
        // Telemetry ignores the address and its form (shared/telemetry.js).
        div class="content" id="payoutAddressPanel" data-telemetry="off" {
            @match lightning_address {
                Some(address) => {
                    p id="payoutAddress" {
                        "Default address for new entries: " strong { (address) } " "
                        button type="button" class="button is-text is-small" data-payout-action="edit-address" aria-controls="lightningAddressForm" aria-expanded="false" { "Change" }
                    }
                }
                None => {
                    p id="payoutAddress" class="has-text-danger" {
                        "Add a Lightning Address to receive automatic payouts on new entries. "
                        button type="button" class="button is-text is-small" data-payout-action="edit-address" aria-controls="lightningAddressForm" aria-expanded="false" { "Add" }
                    }
                }
            }
            p class="help" {
                "Automatic payouts run after finalization; you do not need to click Claim or keep this page open. "
                "An address change applies to future entries. Existing entries keep the address you authorized."
            }
            div id="lightningAddressForm" class="is-hidden" {
                label class="label" for="payoutLightningAddress" { "Lightning Address" }
                div class="field has-addons" {
                    div class="control is-expanded" {
                        input class="input" type="text" id="payoutLightningAddress"
                              placeholder="you@cash.app" value=[lightning_address]
                              autocomplete="off" spellcheck="false" aria-describedby="lightningAddressError";
                    }
                    div class="control" {
                        button type="button" class="button is-primary" id="saveLightningAddress"
                               data-payout-action="save-address" { "Save" }
                    }
                }
                @if let Some(satchel) = satchel {
                    (satchel_address(satchel))
                }
            }
            p class="help is-danger" id="lightningAddressError" role="alert" {}
        }
    }
}

/// The name the player shows on leaderboards and in the Watch party's chat, with a field to
/// set or clear it (`payouts.js`).
///
/// `username` is the account's own, when it has one: a player who chose no leaderboard name is
/// known by it, this site's public handle, so the panel must not claim they show as an npub.
/// A Nostr-extension account has neither and does show as its npub.
fn display_name_panel(display_name: Option<&str>, username: Option<&str>) -> Markup {
    html! {
        div id="displayNamePanel" data-telemetry="off" {
            p id="displayName" {
                @match (display_name, username) {
                    (Some(name), _) => {
                        "You show as " strong { (name) } " on leaderboards and in chat."
                    }
                    (None, Some(username)) => {
                        "You show as your username, " strong { (username) }
                        ", on leaderboards and in chat."
                    }
                    (None, None) => {
                        "You show as your short npub on leaderboards and in chat."
                    }
                }
            }
            div class="field has-addons" {
                div class="control is-expanded" {
                    label class="is-sr-only" for="displayNameInput" { "Leaderboard name" }
                    input class="input" type="text" id="displayNameInput" maxlength="24"
                          placeholder="Storm Chaser" value=[display_name] autocomplete="off"
                          spellcheck="false" aria-describedby="displayNameError";
                }
                div class="control" {
                    button type="button" class="button is-primary" id="saveDisplayName"
                           data-payout-action="save-display-name" { "Save" }
                }
            }
            p class="help" {
                "3 to 24 letters, numbers or spaces. Shown on leaderboards and in the "
                "Watch party chat. Leave it empty to keep the name above."
            }
            p class="help is-danger" id="displayNameError" role="alert" {}
        }
    }
}

/// The avatar shown after the player's name, picked from the set and saved by `payouts.js`.
fn avatar_panel(avatar: Option<&str>) -> Markup {
    html! {
        div id="avatarPanel" data-telemetry="off" {
            p class="help" { "Optional. It shows after your name." }
            (avatar_picker("walletAvatar", avatar))
            div class="mt-3" {
                button type="button" class="button is-primary" id="saveAvatar"
                       data-payout-action="save-avatar" { "Save" }
            }
            p class="help is-danger" id="avatarError" role="alert" {}
        }
    }
}

/// One line under the address field: a link that signs the player in to Satchel for a
/// Lightning Address there. `shared/satchel.js` replaces it with a button that fills in the
/// address once Satchel says the player has one.
fn satchel_address(satchel: &str) -> Markup {
    html! {
        p class="help" id="satchelAddress" {
            a href=(format!("{satchel}/wallet")) target="_blank" rel="noopener" data-satchel-next="/wallet" {
                "Get a Lightning Address with Satchel"
            }
        }
    }
}

/// Re-enter password to unseal and save the recovery key (`modals.js`). Shown only for
/// password accounts (`username.is_some()`).
fn show_recovery_key_panel(username: &str) -> Markup {
    html! {
        div id="showRecoveryKeyPanel" class="mb-3" data-telemetry="off" {
            button type="button" class="button is-light is-small" id="showRecoveryKeyButton"
                   data-payout-action="show-recovery-key" data-username=(username) {
                "Show my recovery key"
            }
            p class="help" {
                "Re-enter your password to view or back up your recovery key (nsec). Your password and key stay in this browser."
            }
        }
    }
}

/// Banner shown when the player's recovery records changed since their last download (most
/// importantly when a competition contract was signed) or they have active entries without a
/// download yet. Cleared once a new recovery file is downloaded.
fn recovery_stale_notice(
    notice: RecoveryBackupNotice,
    stale_kind: &str,
    username: Option<&str>,
) -> Markup {
    let headline = match notice {
        RecoveryBackupNotice::ContractSigned => {
            "A competition contract was signed since your last download — download an updated recovery file so you have the signed contract and your signatures."
        }
        RecoveryBackupNotice::RecordsChanged => {
            "Your recovery records changed since your last download — download an updated recovery file."
        }
        RecoveryBackupNotice::NeverDownloaded => {
            "Save your recovery file and the offline recovery tool while you have active entries."
        }
        RecoveryBackupNotice::Off | RecoveryBackupNotice::Current => "",
    };
    html! {
        div id="recoveryBackupNotice" class="notification is-warning is-light mb-4"
            data-recovery-stale=(stale_kind) {
            p class="mb-2" { strong { (headline) } }
            p class="is-size-7 mb-3" { (RECOVERY_FILES_ONE_LINER) }
            div class="buttons are-small" {
                button type="button" class="button is-warning"
                       data-payout-action="recovery-file" {
                    "Download recovery file"
                }
                a class="button is-light" href="/recover/5day4cast-recovery.html"
                  download="5day4cast-recovery.html" {
                    "Download 5day4cast-recovery.html"
                }
                @if let Some(username) = username {
                    button type="button" class="button is-light"
                           data-payout-action="show-recovery-key" data-username=(username) {
                        "Show my recovery key"
                    }
                }
            }
        }
    }
}

/// The recovery file and offline recovery tool, offered together (`payouts.js`).
fn recovery_file_link() -> Markup {
    html! {
        div id="recoveryFile" {
            p class="help mb-2" {
                (RECOVERY_FILES_ONE_LINER)
            }
            div class="buttons are-small" {
                a class="button is-light" href="/api/v1/recovery/kit"
                  data-payout-action="recovery-file" {
                    "Download recovery file"
                }
                a class="button is-light" href="/recover/5day4cast-recovery.html"
                  download="5day4cast-recovery.html" {
                    "Download 5day4cast-recovery.html"
                }
                a class="button is-light" href="/recover" {
                    "Open recovery page"
                }
                a class="button is-light"
                  href=(crate::templates::components::RECOVERY_MIRROR_URL)
                  target="_blank" rel="noopener noreferrer" {
                    "Open independent recovery page"
                }
            }
            p class="help is-success is-hidden" id="recoveryFileStatus" aria-live="polite" {}
        }
    }
}

fn format_relay_timestamp(unix_secs: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(unix_secs)
        .ok()
        .and_then(|dt| {
            dt.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| unix_secs.to_string())
}

/// Player-chosen Nostr relays for recovery records (`GET`/`PUT /api/v1/recovery/destinations` and
/// `POST /api/v1/recovery/destinations/test`, wired in `payouts.js`).
fn recovery_relays_panel(player_relays: &[PlayerRecoveryRelay], is_extension: bool) -> Markup {
    html! {
        div id="playerRecoveryRelays" class="mt-4 pt-3" data-max-relays="3"
            data-extension-account=(if is_extension { "true" } else { "false" })
            data-telemetry="off" {
            p class="is-size-6 has-text-weight-semibold mb-1" {
                "Your recovery relays"
            }
            p class="help mb-2" {
                "Add up to 3 Nostr relays (wss:// only). We list them in your recovery file and let you test that each relay accepts and returns your encrypted wallet record."
            }
            ul id="playerRecoveryRelaysList" class="mb-2" {
                @for relay in player_relays {
                    li class="mb-2" data-relay-url=(relay.url) {
                        div class="buttons are-small is-align-items-center mb-1" {
                            code class="mr-2" { (relay.url) }
                            button type="button" class="button is-light is-small"
                                   data-payout-action="test-recovery-relay"
                                   data-relay-url=(relay.url) {
                                "Test"
                            }
                            button type="button" class="button is-light is-small"
                                   data-payout-action="remove-recovery-relay"
                                   data-relay-url=(relay.url) {
                                "Remove"
                            }
                        }
                        p class="help recovery-relay-status" {
                            @if let Some(err) = &relay.last_error {
                                span class="has-text-danger" { "Refused: " (err) }
                                @if let Some(accepted) = relay.last_accepted_at {
                                    " (last accepted " (format_relay_timestamp(accepted)) ")"
                                }
                            } @else if let Some(accepted) = relay.last_accepted_at {
                                span class="has-text-success" {
                                    "Last accepted " (format_relay_timestamp(accepted))
                                }
                            } @else {
                                "Not tested yet"
                            }
                        }
                    }
                }
            }
            div class="field has-addons" {
                div class="control is-expanded" {
                    label class="is-sr-only" for="playerRecoveryRelayInput" { "Relay URL" }
                    input class="input is-small" type="url" id="playerRecoveryRelayInput"
                          placeholder="wss://relay.example.com" autocomplete="off"
                          spellcheck="false" aria-describedby="playerRecoveryRelaysError";
                }
                div class="control" {
                    button type="button" class="button is-light is-small" id="addPlayerRecoveryRelay"
                           data-payout-action="add-recovery-relay" {
                        "Add relay"
                    }
                }
            }
            @if is_extension {
                div class="mb-2" {
                    button type="button" class="button is-light is-small" id="importNip65Relays"
                           data-payout-action="import-nip65-relays" {
                        "Use my Nostr relays"
                    }
                }
            }
            p class="help is-success is-hidden" id="playerRecoveryRelaysStatus" aria-live="polite" {}
            p class="help is-danger" id="playerRecoveryRelaysError" role="alert" {}
        }
    }
}

/// No payouts available message
pub fn no_payouts() -> Markup {
    html! {
        div id="noPayoutsMessage" class="empty-state-box" {
            "Nothing to collect right now. Winnings and pot returns appear here after the competition settles."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_carry_actions_instead_of_inline_handlers() {
        let payout = EligiblePayout {
            competition_id: uuid::Uuid::now_v7(),
            entry_id: "01a0d0f5-52e1-7141-b4e1-8dbd7169fc2e".parse().unwrap(),
            status: "Awaiting invoice".into(),
            amount_sats: 10_500,
            automatic_lightning_address: None,
            allow_invoice_fallback: true,
            escrow_enabled: true,
        };
        let html = payouts_page(
            &[payout],
            Some("freya@lnurl.example"),
            None,
            None,
            None,
            RecoveryBackupNotice::Off,
            None,
            &[],
        )
        .into_string();
        // The page's CSP allows no inline script, handlers included.
        assert!(!html.contains("onclick"));
        assert!(html.contains(r#"data-payout-action="invoice""#));
        assert!(html.contains(r#"data-payout-action="edit-address""#));
        assert!(html.contains(r#"data-payout-action="save-address""#));
        assert!(html.contains(r#"data-payout-action="save-avatar""#));
        assert!(html.contains("10,500 sats"));
    }

    #[test]
    fn the_recovery_file_link_says_what_it_and_the_key_are_for() {
        let html = recovery_file_link().into_string();
        assert!(html.contains("recovery key (nsec)"));
        assert!(html.contains("5day4cast-recovery.html"));
        assert!(html.contains("password alone recovers nothing"));
        assert!(!html.contains("all you need"));
    }

    #[test]
    fn closed_legacy_payouts_do_not_offer_recovery() {
        let mut payout = EligiblePayout {
            competition_id: uuid::Uuid::now_v7(),
            entry_id: uuid::Uuid::now_v7(),
            status: "On-chain settlement".into(),
            amount_sats: 1_000,
            automatic_lightning_address: None,
            allow_invoice_fallback: false,
            escrow_enabled: false,
        };
        let closed = payouts_page(
            &[payout.clone()],
            None,
            None,
            None,
            None,
            RecoveryBackupNotice::Off,
            None,
            &[],
        )
        .into_string();
        assert!(!closed.contains("Legacy recovery"));
        payout.status = "Awaiting invoice".into();
        payout.allow_invoice_fallback = true;
        assert!(payouts_page(
            &[payout],
            None,
            None,
            None,
            None,
            RecoveryBackupNotice::Off,
            None,
            &[],
        )
        .into_string()
        .contains("Legacy recovery"));
    }

    #[test]
    fn a_payouts_stripes_say_where_it_stands() {
        assert_eq!(status_class("Awaiting invoice"), "is-due");
        assert_eq!(status_class("Paid"), "is-paid");
        assert_eq!(status_class("Paid; completing settlement"), "is-paid");
        assert_eq!(status_class("Payment in progress"), "is-waiting");
        assert_eq!(status_class("Retrying automatically"), "is-waiting");
    }

    /// With Satchel configured, one line under the address field offers it; without, nothing.
    #[test]
    fn satchel_is_offered_under_the_address_field_only_when_configured() {
        for address in [None, Some("freya@lnurl.example")] {
            let html = payouts_page(
                &[],
                address,
                None,
                None,
                None,
                RecoveryBackupNotice::Off,
                None,
                &[],
            )
            .into_string();
            assert!(!html.contains("Satchel"), "{address:?}");

            let html = payouts_page(
                &[],
                address,
                None,
                None,
                None,
                RecoveryBackupNotice::Off,
                Some("https://wallet.5day4cast.com"),
                &[],
            )
            .into_string();
            let field = html.find(r#"id="payoutLightningAddress""#).unwrap();
            let line = html.find(r#"id="satchelAddress""#).unwrap();
            assert!(line > field, "{address:?}");
            assert!(html[line..].contains(
                r#"href="https://wallet.5day4cast.com/wallet" target="_blank" rel="noopener" data-satchel-next="/wallet""#
            ));
            assert_eq!(
                html.matches("Get a Lightning Address with Satchel").count(),
                1
            );
            assert!(!html.contains("network fee"));
        }
    }

    #[test]
    fn password_accounts_get_show_recovery_key_and_extension_accounts_do_not() {
        let with_pw = payouts_page(
            &[],
            None,
            None,
            Some("alice"),
            None,
            RecoveryBackupNotice::Off,
            None,
            &[],
        )
        .into_string();
        assert!(with_pw.contains(r#"id="showRecoveryKeyButton""#));
        assert!(with_pw.contains(r#"data-payout-action="show-recovery-key""#));
        assert!(with_pw.contains(r#"data-username="alice""#));

        let extension = payouts_page(
            &[],
            None,
            None,
            None,
            None,
            RecoveryBackupNotice::Current,
            None,
            &[],
        )
        .into_string();
        assert!(!extension.contains("showRecoveryKeyButton"));
        assert!(extension.contains("Download recovery file"));
        assert!(extension.contains("/recover/5day4cast-recovery.html"));
        assert!(extension.contains(r#"id="importNip65Relays""#));
        assert!(extension.contains("Use my Nostr relays"));
    }

    #[test]
    fn player_recovery_relays_render_status_and_actions() {
        let relays = vec![
            PlayerRecoveryRelay {
                url: "wss://relay.good.example".into(),
                created_at: 1_700_000_000,
                last_accepted_at: Some(1_700_000_100),
                last_error: None,
            },
            PlayerRecoveryRelay {
                url: "wss://relay.picky.example".into(),
                created_at: 1_700_000_001,
                last_accepted_at: None,
                last_error: Some("restricted: paid relay".into()),
            },
        ];
        let html = payouts_page(
            &[],
            None,
            None,
            Some("alice"),
            None,
            RecoveryBackupNotice::Current,
            None,
            &relays,
        )
        .into_string();
        assert!(html.contains(r#"id="playerRecoveryRelays""#));
        assert!(html.contains("wss://relay.good.example"));
        assert!(html.contains("Last accepted "));
        assert!(html.contains("wss://relay.picky.example"));
        assert!(html.contains("Refused: restricted: paid relay"));
        assert!(html.contains(r#"data-payout-action="test-recovery-relay""#));
        assert!(html.contains(r#"data-payout-action="remove-recovery-relay""#));
        assert!(!html.contains(r#"id="importNip65Relays""#));
    }

    #[test]
    fn stale_notice_triggers_when_contract_signed_after_last_download_and_clears_after_new_download(
    ) {
        let before_contract = RecoveryRecordSummary {
            has_entries: true,
            latest_record_at: Some(1_000),
            latest_contract_at: None,
        };
        assert_eq!(
            RecoveryBackupNotice::from_state(true, None, before_contract),
            RecoveryBackupNotice::NeverDownloaded
        );
        assert_eq!(
            RecoveryBackupNotice::from_state(true, Some(1_000), before_contract),
            RecoveryBackupNotice::Current
        );

        let after_contract = RecoveryRecordSummary {
            has_entries: true,
            latest_record_at: Some(2_000),
            latest_contract_at: Some(2_000),
        };
        let notice = RecoveryBackupNotice::from_state(true, Some(1_000), after_contract);
        assert_eq!(notice, RecoveryBackupNotice::ContractSigned);
        let html =
            payouts_page(&[], None, None, Some("alice"), None, notice, None, &[]).into_string();
        assert!(html.contains(r#"id="recoveryBackupNotice""#));
        assert!(html.contains(r#"data-recovery-stale="contract""#));
        assert!(html.contains("contract was signed since your last download"));
        assert!(html.contains(r#"href="/recover""#));
        assert!(html.contains("/recover/5day4cast-recovery.html"));
        assert!(html.contains(crate::templates::components::RECOVERY_MIRROR_URL));
        assert!(html.contains("Show my recovery key"));

        // After a new download at 2_000, the notice clears.
        let cleared = RecoveryBackupNotice::from_state(true, Some(2_000), after_contract);
        assert_eq!(cleared, RecoveryBackupNotice::Current);
        let cleared_html =
            payouts_page(&[], None, None, Some("alice"), None, cleared, None, &[]).into_string();
        assert!(!cleared_html.contains(r#"id="recoveryBackupNotice""#));
    }
}
