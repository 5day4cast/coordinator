use maud::{html, Markup};

use crate::domain::EligiblePayout;
use crate::templates::components::avatar_picker;
use crate::templates::format::{copyable_id, sats};

/// The Wallet page: where winnings go, the name the player shows on leaderboards and the avatar
/// after it, their recovery file, then payout status and invoice fallback. Each entry retains
/// its authorized address; the profile address is a default for future entries only.
/// `recovery_file` offers the player's recovery file; `satchel`, the Satchel wallet's origin
/// when configured, a Lightning Address from it.
pub fn payouts_page(
    payouts: &[EligiblePayout],
    lightning_address: Option<&str>,
    display_name: Option<&str>,
    username: Option<&str>,
    avatar: Option<&str>,
    recovery_file: bool,
    satchel: Option<&str>,
) -> Markup {
    html! {
        div id="payouts" class="account-page wallet-page" {
            div {
                h1 class="title page-title" { "Wallet" }

                div class="wallet-cards" {
                    section class="wallet-card" {
                        h2 class="striped-title" { "Winnings go to" }
                        (lightning_address_panel(lightning_address, satchel))
                    }
                    section class="wallet-card" {
                        h2 class="striped-title" { "Leaderboard name" }
                        (display_name_panel(display_name, username))
                    }
                    @if recovery_file || username.is_some() {
                        section class="wallet-card" {
                            h2 class="striped-title" { "Account safety" }
                            @if let Some(username) = username {
                                (show_recovery_key_panel(username))
                            }
                            @if recovery_file {
                                (recovery_file_link())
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

/// The recovery file, downloaded with the player's signature (`payouts.js`).
fn recovery_file_link() -> Markup {
    html! {
        p class="help" id="recoveryFile" {
            a href="/api/v1/recovery/kit" data-payout-action="recovery-file" { "Download recovery file" }
            ". With your recovery key (nsec), it is what you need to recover your funds with our recovery tool if this site is ever gone."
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
            false,
            None,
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
        assert!(html.contains("recovery tool"));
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
        let closed =
            payouts_page(&[payout.clone()], None, None, None, None, false, None).into_string();
        assert!(!closed.contains("Legacy recovery"));
        payout.status = "Awaiting invoice".into();
        payout.allow_invoice_fallback = true;
        assert!(payouts_page(&[payout], None, None, None, None, false, None)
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
            let html = payouts_page(&[], address, None, None, None, false, None).into_string();
            assert!(!html.contains("Satchel"), "{address:?}");

            let html = payouts_page(
                &[],
                address,
                None,
                None,
                None,
                false,
                Some("https://wallet.5day4cast.com"),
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
        let with_pw = payouts_page(&[], None, None, Some("alice"), None, false, None).into_string();
        assert!(with_pw.contains(r#"id="showRecoveryKeyButton""#));
        assert!(with_pw.contains(r#"data-payout-action="show-recovery-key""#));
        assert!(with_pw.contains(r#"data-username="alice""#));

        let extension = payouts_page(&[], None, None, None, None, true, None).into_string();
        assert!(!extension.contains("showRecoveryKeyButton"));
        assert!(extension.contains("Download recovery file"));
    }
}
