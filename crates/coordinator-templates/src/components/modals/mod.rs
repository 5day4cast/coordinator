use maud::{html, Markup};

use super::avatar_picker;
use crate::assets::POW_WORKER_JS;

/// What a player is told about their recovery key at sign-up, which depends on whether this
/// deployment keeps recovery records (`[recovery]`) and publishes them to relays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryHelp {
    /// No recovery records: the key signs the player in, and nothing more.
    Off,
    /// Records kept for the recovery file only.
    File,
    /// Records kept for the recovery file and published to Nostr relays.
    FileAndRelays,
}

impl RecoveryHelp {
    pub fn text(self) -> &'static str {
        match self {
            Self::Off => "Keep this key safe: it is the only way back into your account.",
            Self::File => {
                "Your recovery key and the recovery file from your Payouts page are what you \
                 need to recover your funds with our recovery tool."
            }
            Self::FileAndRelays => {
                "Your recovery key and the recovery file from your Payouts page are what you \
                 need to recover your funds with our recovery tool. Your recovery records are \
                 also published to our Nostr relay."
            }
        }
    }
}

/// `satchel` is the Satchel wallet's origin, when configured: the payment dialog offers it.
pub fn auth_modals(recovery: RecoveryHelp, satchel: Option<&str>) -> Markup {
    html! {
        // Login Modal
        (login_modal())

        // Registration Modal
        (register_modal(recovery, satchel))

        // Forgot Password Modal
        (forgot_password_modal())

        // Show Recovery Key Modal (password accounts)
        (show_recovery_key_modal(recovery))

        // Pre-First-Paid-Entry Save Recovery Key Modal (passkey accounts)
        (passkey_save_key_modal(recovery))

        // Periodic Google Drive Backup Passphrase Reminder Modal
        (drive_passphrase_reminder_modal())

        // Payment Modal (for entry ticket payments)
        (payment_modal(satchel.is_some()))

        // Payout Modal (for submitting lightning invoices)
        (payout_modal())

        // Entry Score Modal (for viewing entry details)
        (entry_score_modal())
    }
}

/// The rule `validatePasswordStrength` in modals.js enforces.
const PASSWORD_RULE: &str = "At least 10 characters, with an upper-case letter, a lower-case letter, a number and a symbol.";

/// Log-in and sign-up offer a password account, a passkey, or a Nostr extension.
fn auth_tabs(username_panel: &str, passkey_panel: &str, extension_panel: &str) -> Markup {
    html! {
        div class="tabs is-centered auth-tabs" {
            ul role="tablist" aria-label="Sign-in method" {
                li class="is-active" data-target=(username_panel) role="presentation" {
                    a id=(format!("{username_panel}Tab")) href=(format!("#{username_panel}"))
                        role="tab" aria-controls=(username_panel) aria-selected="true" tabindex="0" {
                        "Username and password"
                    }
                }
                li data-target=(passkey_panel) role="presentation" {
                    a id=(format!("{passkey_panel}Tab")) href=(format!("#{passkey_panel}"))
                        role="tab" aria-controls=(passkey_panel) aria-selected="false" tabindex="-1" {
                        "Passkey"
                    }
                }
                li data-target=(extension_panel) role="presentation" {
                    a id=(format!("{extension_panel}Tab")) href=(format!("#{extension_panel}"))
                        role="tab" aria-controls=(extension_panel) aria-selected="false" tabindex="-1" {
                        "Nostr extension"
                    }
                }
            }
        }
    }
}

/// Logins are remembered in this browser (see remembered_login.js), so say for how long.
fn session_note() -> Markup {
    html! {
        p class="help session-note mb-3" {
            "You stay logged in on this browser, in every tab, until you log out or 30 days pass without a visit."
        }
    }
}

/// Independent second-origin mirror of the single-file recovery page (GitHub Pages, not hosted
/// on `5day4cast.com`). Published from every coordinator release alongside `5day4cast-recovery.html`.
pub const RECOVERY_MIRROR_URL: &str = "https://5day4cast.github.io/coordinator/";

/// Reusable recovery-key save controls shared by sign-up and "Show my recovery key".
/// Leaves a `data-recovery-default-slot` at the top so a default option (such as Google Drive
/// backup) can be added without redesigning the step.
pub fn recovery_key_save_controls(
    prefix: &str,
    display_id: &str,
    copy_id: &str,
    recovery_text: &str,
) -> Markup {
    let drive_opt_id = format!("{prefix}DriveBackupOption");
    let drive_toggle_id = format!("{prefix}DriveBackupToggle");
    let drive_fields_id = format!("{prefix}DriveBackupFields");
    let drive_pass_id = format!("{prefix}DrivePassphrase");
    let drive_pass_help_id = format!("{prefix}DrivePassphraseHelp");
    let drive_confirm_id = format!("{prefix}DrivePassphraseConfirm");
    let drive_btn_id = format!("{prefix}DriveBackupButton");
    let drive_err_id = format!("{prefix}DriveBackupError");
    let drive_skip_id = format!("{prefix}DriveBackupSkippedNote");
    let form_id = format!("{prefix}PasswordManagerForm");
    let mgr_user_id = format!("{prefix}ManagerUsername");
    let mgr_pass_id = format!("{prefix}ManagerPassword");
    let mgr_btn_id = format!("{prefix}SaveManagerButton");
    let dl_btn_id = format!("{prefix}DownloadButton");
    let status_id = format!("{prefix}SaveStatus");
    html! {
        div class="recovery-save-group mt-4" data-recovery-save-group=(prefix) {
            div class="recovery-default-slot" data-recovery-default-slot=(prefix) {
                div id=(drive_opt_id) class="recovery-save-option is-hidden"
                    data-recovery-save="google-drive" {
                    label class="checkbox recovery-save-heading" {
                        input type="checkbox" id=(drive_toggle_id) checked;
                        " Back up encrypted recovery key to Google Drive (recommended)"
                    }
                    div id=(drive_fields_id) class="mt-2" {
                        p class="help mb-2" {
                            "Choose a backup passphrase used only to open this encrypted file. "
                            "You need both your Google account and this passphrase to recover."
                        }
                        div class="field" {
                            label class="label is-small" for=(drive_pass_id) { "Backup passphrase" }
                            div class="control" {
                                input class="input is-small" type="password" id=(drive_pass_id)
                                      autocomplete="new-password" spellcheck="false"
                                      placeholder="At least 12 characters, not a common password";
                            }
                            p class="help" id=(drive_pass_help_id) {}
                        }
                        div class="field" {
                            label class="label is-small" for=(drive_confirm_id) { "Confirm backup passphrase" }
                            div class="control" {
                                input class="input is-small" type="password" id=(drive_confirm_id)
                                      autocomplete="new-password" spellcheck="false"
                                      placeholder="Re-enter backup passphrase";
                            }
                        }
                        p class="help is-danger" id=(drive_err_id) role="alert" {}
                        button type="button" class="button is-primary is-fullwidth mt-2" id=(drive_btn_id) {
                            "Save encrypted backup to Google Drive"
                        }
                        p class="help mt-2" {
                            "Google learns that you use 5day4cast, though it cannot read your recovery key "
                            "without your backup passphrase. Written directly from your browser as a visible "
                            "file (" code { "5day4cast recovery key (encrypted).json" } "); never sent to 5day4cast."
                        }
                    }
                    p class="help is-warning is-hidden mt-2" id=(drive_skip_id) {
                        "Google Drive backup skipped — save your recovery key using one of the options below before continuing."
                    }
                }
            }

            form id=(form_id) class="recovery-save-option" data-recovery-save="manager"
                 method="post" {
                p class="recovery-save-heading" { "1. Save to my password manager" }
                div class="recovery-manager-fields" {
                    div class="field" {
                        label class="label is-small" for=(mgr_user_id) { "Password manager entry name" }
                        div class="control" {
                            input class="input is-small" type="text" name="username"
                                  id=(mgr_user_id) autocomplete="username" spellcheck="false";
                        }
                    }
                    div class="field" {
                        label class="label is-small" for=(mgr_pass_id) { "Recovery key" }
                        div class="control" {
                            input class="input is-small" type="password" name="password"
                                  id=(mgr_pass_id) autocomplete="new-password" spellcheck="false";
                        }
                    }
                }
                button type="submit" class="button is-primary is-fullwidth" id=(mgr_btn_id) {
                    "Save to my password manager"
                }
                p class="help" {
                    "Uses a separate entry name so your password manager keeps both your login and recovery key. Never sent to the server."
                }
            }

            div class="recovery-save-option" data-recovery-save="download" {
                p class="recovery-save-heading" { "2. Download my recovery key" }
                button type="button" class="button is-light is-fullwidth" id=(dl_btn_id) {
                    "Download my recovery key"
                }
                p class="help is-warning" {
                    "Anyone who has this file can take your funds; keep it off shared and synced folders."
                }
            }

            div class="recovery-save-option" data-recovery-save="copy" {
                p class="recovery-save-heading" { "3. Copy" }
                div class="field" {
                    label class="label recovery-key-label" for=(display_id) { "Your Recovery Key (nsec)" }
                    div class="control" {
                        input class="input" type="text" id=(display_id) readonly;
                    }
                }
                p class="help" {
                    (recovery_text)
                }
                button type="button" class="button is-light is-fullwidth mt-2" id=(copy_id) {
                    "Copy to clipboard"
                }
            }

            p class="help is-success mt-2" id=(status_id) aria-live="polite" {}
            p class="help mt-2" {
                "If this site is ever offline, you can also open the independent recovery page at "
                a href=(RECOVERY_MIRROR_URL) target="_blank" rel="noopener noreferrer" {
                    "5day4cast.github.io/coordinator"
                }
                "."
            }
        }
    }
}

fn extension_note() -> Markup {
    html! {
        p class="mb-4" {
            "Use a Nostr signer extension (NIP-07) such as Alby or nos2x. "
            "Your key stays in the extension; it signs for this site when asked."
        }
    }
}

fn login_modal() -> Markup {
    html! {
        // Telemetry ignores the auth dialogs (shared/telemetry.js).
        div id="loginModal" class="modal auth-modal" role="dialog" aria-modal="true" aria-labelledby="loginModalTitle" tabindex="-1" data-telemetry="off" {
            div class="modal-background" {}
            div class="modal-card" {
                header class="modal-card-head" {
                    p id="loginModalTitle" class="modal-card-title" { "Log in" }
                    button id="closeLoginModal" class="delete" aria-label="close" {}
                }
                section class="modal-card-body" {
                    div id="drivePasswordChangeNotice" class="notification is-warning is-light is-hidden mb-3" {
                        p {
                            strong { "Google Drive backup note: " }
                            "Your encrypted Google Drive backup does not follow your account password. "
                            "If you used your old password as your backup passphrase, it still opens with the old one. "
                            "After logging in, open Wallet → Show my recovery key to write a new backup."
                        }
                    }
                    (session_note())
                    (auth_tabs("usernameLogin", "passkeyLogin", "extensionLogin"))

                    div id="usernameLogin" role="tabpanel" aria-labelledby="usernameLoginTab" {
                        div class="field" {
                            label class="label" for="loginUsername" { "Username" }
                            div class="control" {
                                input class="input" type="text" id="loginUsername" data-initial-focus
                                      autocomplete="username" placeholder="username";
                            }
                        }
                        div class="field" {
                            label class="label" for="loginPassword" { "Password" }
                            div class="control" {
                                input class="input" type="password" id="loginPassword"
                                      autocomplete="current-password" placeholder="password";
                            }
                        }
                        p class="help is-danger mt-2" id="usernameLoginError" role="alert" {}
                        div class="field mt-4" {
                            div class="control" {
                                button class="button is-primary is-fullwidth" id="usernameLoginButton" {
                                    "Log in"
                                }
                            }
                        }
                        p class="has-text-centered mt-3" {
                            a href="#" id="forgotPasswordLink" class="has-text-grey" {
                                "Forgot password?"
                            }
                        }
                    }

                    div id="passkeyLogin" role="tabpanel" aria-labelledby="passkeyLoginTab" class="is-hidden" {
                        p class="mb-4" {
                            "Log in in one tap with your 5day4cast passkey. Your recovery key is unsealed locally in this browser."
                        }
                        div class="field" {
                            div class="control" {
                                button type="button" class="button is-primary is-fullwidth" id="passkeyLoginButton" {
                                    "Log in with Passkey"
                                }
                            }
                            p class="help is-danger mt-2" id="passkeyLoginError" role="alert" {}
                        }
                    }

                    div id="extensionLogin" role="tabpanel" aria-labelledby="extensionLoginTab" class="is-hidden" {
                        (extension_note())
                        div class="field" {
                            div class="control" {
                                button class="button is-primary is-fullwidth" id="extensionLoginButton" {
                                    "Connect with Extension"
                                }
                            }
                            p class="help is-danger mt-2" id="extensionLoginError" role="alert" {}
                        }
                    }

                    p class="has-text-centered mt-5" {
                        a href="#" id="showRegisterButton" class="has-text-info" {
                            "Need an account? Sign up"
                        }
                    }
                }
            }
        }
    }
}

/// Where winnings are paid. Required at signup so payouts need no further
/// input from the winner.
fn lightning_address_field(id: &str, satchel: Option<&str>) -> Markup {
    let choice_id = format!("{id}Source");
    let help_id = format!("{id}Help");
    html! {
        div class="field" data-telemetry="off" {
            @if satchel.is_some() {
                label class="label" for=(&choice_id) { "Wallet for your winnings" }
                div class="control" {
                    div class="select is-fullwidth" {
                        select id=(&choice_id) data-wallet-choice=(id) aria-describedby=(&help_id) {
                            option value="satchel" { "Set up Satchel (recommended)" }
                            option value="address" { "I already have a Lightning Address" }
                        }
                    }
                }
                p class="help" id=(&help_id) {
                    "Satchel works in your browser. Next, connect a wallet to this account to pay entry fees and receive winnings."
                }
            }
            div id=(format!("{id}Fields")) class=(if satchel.is_some() { "mt-3 is-hidden" } else { "" }) {
                label class="label" for=(id) { "Lightning Address" }
                div class="control" {
                    input class="input" type="text" id=(id) placeholder="you@wallet.com"
                          autocomplete="off" spellcheck="false" aria-describedby=(format!("{id}Hint"));
                }
                p class="help" id=(format!("{id}Hint")) {
                    "Winnings are paid here automatically. Use your wallet's address in name@domain format (LNURL-pay), not an invoice."
                }
            }
        }
    }
}

/// The avatar shown after the player's name. Optional, so it stays folded until asked for.
fn avatar_field(name: &str) -> Markup {
    html! {
        details class="field avatar-field" {
            summary class="label" { "Avatar (optional)" }
            (avatar_picker(name, None))
        }
    }
}

fn signup_satchel_setup(satchel: &str, id: &str) -> Markup {
    html! {
        div id=(id) class="notification is-info is-light mt-4 is-hidden" {
            p class="has-text-weight-semibold" { "Connect your Satchel wallet" }
            ol class="ml-4 mt-2" {
                li { "Open Satchel below. It uses this account, so you do not need another password." }
                li { "Create your wallet, or continue with the wallet you already have for this account." }
                li { "Return to this tab and finish signup. We will fill in your Lightning Address automatically." }
            }
            a class="button is-primary mt-3" href=(format!("{satchel}/wallet")) target="_blank" rel="noopener"
              data-satchel-next="/wallet" data-signup-satchel {
                "Set up Satchel"
            }
            p class="help mt-2" { "Satchel opens in a new tab. Keep this signup tab open." }
            p class="help is-danger" data-satchel-status role="status" {}
        }
    }
}

fn register_modal(recovery: RecoveryHelp, satchel: Option<&str>) -> Markup {
    html! {
        // The worker that solves the sign-up proof of work (signup_pow.js).
        div id="registerModal" class="modal auth-modal" role="dialog" aria-modal="true" aria-labelledby="registerModalTitle" tabindex="-1"
            data-pow-worker=(POW_WORKER_JS.url) data-telemetry="off" {
            div class="modal-background" {}
            div class="modal-card" {
                header class="modal-card-head" {
                    p id="registerModalTitle" class="modal-card-title" { "Sign up" }
                    button id="closeResisterModal" class="delete" aria-label="close" {}
                }
                section class="modal-card-body" {
                    (session_note())
                    (auth_tabs("registerUsername", "registerPasskey", "registerExtension"))

                    div id="registerUsername" role="tabpanel" aria-labelledby="registerUsernameTab" {
                        // Where sign-up is; the step shown marks its own (modals.css).
                        ol class="signup-steps" aria-hidden="true" {
                            li { "Account" }
                            li { "Recovery key" }
                            li { "Done" }
                        }
                        div id="usernameRegisterStep1" {
                            div class="field" {
                                label class="label" for="registerUsernameInput" { "Username" }
                                div class="control" {
                                    input class="input" type="text" id="registerUsernameInput" data-initial-focus
                                          autocomplete="username" placeholder="username";
                                }
                                p class="help" {
                                    "3-32 characters, letters, numbers, underscores, hyphens. "
                                    "Other players see this name on leaderboards and in chat."
                                }
                            }
                            div class="field" {
                                label class="label" for="registerPassword" { "Password" }
                                div class="control" {
                                    input class="input" type="password" id="registerPassword"
                                          placeholder="Choose a strong password" autocomplete="new-password"
                                          aria-describedby="registerPasswordRule";
                                }
                                p class="help" id="registerPasswordRule" { (PASSWORD_RULE) }
                                // Each rule turns green as the password meets it (modals.js).
                                ul class="password-checks" id="registerPasswordChecks" aria-hidden="true" {
                                    li data-check="length" { "10+ characters" }
                                    li data-check="upper" { "An upper-case letter" }
                                    li data-check="lower" { "A lower-case letter" }
                                    li data-check="number" { "A number" }
                                    li data-check="symbol" { "A symbol" }
                                }
                            }
                            div class="field" {
                                label class="label" for="registerPasswordConfirm" { "Confirm Password" }
                                div class="control" {
                                    input class="input" type="password" id="registerPasswordConfirm"
                                          autocomplete="new-password" placeholder="Confirm your password";
                                }
                            }
                            (lightning_address_field("registerLightningAddress", satchel))
                            (avatar_field("registerUsernameAvatar"))
                            p class="help is-danger mt-2" id="usernameRegisterError" role="alert" {}
                            button class="button is-primary is-fullwidth mt-4" id="usernameRegisterStep1Button" {
                                "Continue"
                            }
                        }

                        div id="usernameRegisterStep2" class="is-hidden" {
                            div class="notification is-warning" {
                                strong { "Important: Save Your Recovery Key" }
                                p {
                                    "This key is the ONLY way to recover your account if you forget your password. "
                                    "Without it, your funds will be permanently lost."
                                }
                            }
                            (recovery_key_save_controls(
                                "username",
                                "usernameNsecDisplay",
                                "copyUsernameNsec",
                                recovery.text(),
                            ))
                            div class="field mt-4" {
                                label class="checkbox" {
                                    input type="checkbox" id="usernameNsecSavedCheckbox";
                                    " I have saved my recovery key in a safe place"
                                }
                            }
                            @if let Some(satchel) = satchel {
                                (signup_satchel_setup(satchel, "usernameSatchelSetup"))
                            }
                            p class="help is-danger mt-2" id="usernameRegisterStep2Error" role="alert" {}
                            button class="button is-primary is-fullwidth mt-4"
                                   id="usernameRegisterStep2Button" disabled {
                                "Complete Registration"
                            }
                            button type="button" class="button is-light is-fullwidth mt-2"
                                   id="usernameRegisterStep2BackButton" {
                                "Back"
                            }
                        }

                        div id="usernameRegisterStep3" class="is-hidden" {
                            div class="has-text-centered" {
                                h2 class="title" { "Welcome!" }
                                p class="subtitle" { "Your account has been created successfully." }
                            }
                        }
                    }

                    div id="registerPasskey" role="tabpanel" aria-labelledby="registerPasskeyTab" class="is-hidden" {
                        p class="mb-4" {
                            "Sign up in one tap with a passkey — no password to remember. "
                            "Before your first paid entry you'll save your recovery key so you can still recover if this site ever disappears."
                        }
                        (lightning_address_field("passkeyLightningAddress", satchel))
                        (avatar_field("registerPasskeyAvatar"))
                        @if let Some(satchel) = satchel {
                            (signup_satchel_setup(satchel, "passkeySatchelSetup"))
                        }
                        div class="field" {
                            div class="control" {
                                button type="button" class="button is-primary is-fullwidth" id="passkeyRegisterButton" {
                                    @if satchel.is_some() { "Create passkey to continue" }
                                    @else { "Sign up with Passkey" }
                                }
                            }
                            p class="help is-danger mt-2" id="passkeyRegisterError" role="alert" {}
                        }
                    }

                    div id="registerExtension" role="tabpanel" aria-labelledby="registerExtensionTab" class="is-hidden" {
                        (extension_note())
                        (lightning_address_field("extensionLightningAddress", satchel))
                        (avatar_field("registerExtensionAvatar"))
                        @if let Some(satchel) = satchel {
                            (signup_satchel_setup(satchel, "extensionSatchelSetup"))
                        }
                        div class="field" {
                            div class="control" {
                                button class="button is-primary is-fullwidth" id="extensionRegisterButton" {
                                    @if satchel.is_some() { "Connect extension to continue" }
                                    @else { "Register with Extension" }
                                }
                            }
                            p class="help is-danger mt-2" id="extensionRegisterError" role="alert" {}
                        }
                    }

                    p class="has-text-centered mt-5" {
                        a href="#" id="goToLoginButton" class="has-text-info" {
                            "Already have an account? Log in"
                        }
                    }
                }
            }
        }
    }
}

fn forgot_password_modal() -> Markup {
    html! {
        div id="forgotPasswordModal" class="modal auth-modal" role="dialog" aria-modal="true" aria-labelledby="forgotPasswordModalTitle" tabindex="-1" data-telemetry="off" {
            div class="modal-background" {}
            div class="modal-card" {
                header class="modal-card-head" {
                    p id="forgotPasswordModalTitle" class="modal-card-title" { "Reset Password" }
                    button class="delete" aria-label="close" id="closeForgotPasswordModal" {}
                }
                section class="modal-card-body" {
                    div id="forgotStep1" {
                        p { "Enter your username to start the password reset process." }
                        div class="field mt-4" {
                            label class="label" for="forgotUsername" { "Username" }
                            div class="control" {
                                input class="input" type="text" id="forgotUsername" data-initial-focus
                                      autocomplete="username" placeholder="username";
                            }
                        }
                        p class="help is-danger mt-2" id="forgotStep1Error" role="alert" {}
                        button class="button is-primary is-fullwidth mt-4" id="forgotStep1Button" {
                            "Continue"
                        }
                    }

                    div id="forgotStep2" class="is-hidden" {
                        div class="notification is-info is-light" {
                            p { "Enter your recovery key (nsec) to prove account ownership." }
                        }
                        div class="field mt-4" {
                            label class="label" for="forgotNsec" { "Your Recovery Key (nsec)" }
                            div class="control" {
                                input class="input" type="password" id="forgotNsec"
                                      autocomplete="off" placeholder="nsec1...";
                            }
                        }
                        p class="help is-danger mt-2" id="forgotStep2Error" role="alert" {}
                        button class="button is-primary is-fullwidth mt-4" id="forgotStep2Button" {
                            "Verify Ownership"
                        }
                    }

                    div id="forgotStep3" class="is-hidden" {
                        div class="notification is-success is-light" {
                            p { "Ownership verified! Set your new password." }
                        }
                        div class="field mt-4" {
                            label class="label" for="forgotNewPassword" { "New Password" }
                            div class="control" {
                                input class="input" type="password" id="forgotNewPassword"
                                      placeholder="Choose a new password" autocomplete="new-password";
                            }
                            p class="help" { (PASSWORD_RULE) }
                        }
                        div class="field" {
                            label class="label" for="forgotNewPasswordConfirm" { "Confirm New Password" }
                            div class="control" {
                                input class="input" type="password" id="forgotNewPasswordConfirm"
                                      autocomplete="new-password" placeholder="Confirm your new password";
                            }
                        }
                        p class="help is-danger mt-2" id="forgotStep3Error" role="alert" {}
                        button class="button is-primary is-fullwidth mt-4" id="forgotStep3Button" {
                            "Reset Password"
                        }
                    }

                    p class="has-text-centered mt-5" {
                        a href="#" id="backToLoginFromForgot" class="has-text-info" {
                            "Back to log in"
                        }
                    }
                }
            }
        }
    }
}

fn payment_modal(satchel: bool) -> Markup {
    html! {
        div id="ticketPaymentModal" class="modal" role="dialog" aria-modal="true" aria-labelledby="ticketPaymentModalTitle" tabindex="-1" {
            div class="modal-background" {}
            div class="modal-content" {
                div class="box" {
                    h3 id="ticketPaymentModalTitle" class="title is-4" { "Entry Ticket Payment" }
                    div class="content" {
                        p id="ticketPaymentAmount" { "Please pay the lightning invoice to enter the competition:" }
                        // The invoice's expiry, counted down by entry_form.js.
                        p id="ticketPaymentExpiry" class="has-text-centered is-size-7" role="timer" {}

                        // QR code on tablet/desktop screens; tapping it copies the invoice (entry_form.js),
                        // so the invoice text itself is not shown. Hidden on mobile-sized screens, where
                        // players use a wallet link or #copyInvoiceButton instead.
                        div id="qrContainer" class="has-text-centered mb-2" {}
                        p id="copyFeedback" class="has-text-centered has-text-weight-semibold mb-3" role="status" aria-live="polite" {
                            "Scan with your wallet, or click the QR code to copy the invoice"
                        }

                        // Links that hand the invoice to a wallet app on this
                        // device; entry_form.js fills in their hrefs.
                        div id="walletLinks" class="buttons is-centered mb-4" {
                            a id="walletLinkLightning" class="button is-light is-hidden" { "Open wallet app" }
                            a id="walletLinkZeus" class="button is-light is-hidden" { "Pay with Zeus" }
                            // Opens the invoice in Satchel, signed in as the player (shared/satchel.js).
                            @if satchel {
                                a id="walletLinkSatchel" class="button is-info" target="_blank" rel="noopener" { "Pay with Satchel" }
                            }
                            a id="walletLinkCashApp" class="button is-light is-hidden" target="_blank" rel="noopener noreferrer" { "Pay with Cash App" }
                            button id="copyInvoiceButton" type="button" class="button is-light payment-copy-button" aria-label="Copy the Lightning invoice" { "Copy invoice" }
                        }
                        @if satchel {
                            p class="help has-text-centered" {
                                "Satchel opens in your browser with this invoice ready to pay. Return here after paying."
                            }
                        }

                        div id="paymentStatus" class="mt-4" {
                            p { "Waiting for payment..." }
                            progress class="progress is-info" max="100" {}
                        }
                        div id="ticketPaymentError" class="notification is-danger is-hidden" role="alert" {}
                    }
                }
            }
            button class="modal-close is-large" aria-label="close" {}
        }
    }
}

fn passkey_save_key_modal(recovery: RecoveryHelp) -> Markup {
    html! {
        div id="passkeySaveKeyModal" class="modal auth-modal" role="dialog" aria-modal="true"
            aria-labelledby="passkeySaveKeyModalTitle" tabindex="-1" data-telemetry="off" {
            div class="modal-background" {}
            div class="modal-card" {
                header class="modal-card-head" {
                    p id="passkeySaveKeyModalTitle" class="modal-card-title" { "Save Your Recovery Key" }
                    button class="delete" aria-label="close" id="closePasskeySaveKeyModal" {}
                }
                section class="modal-card-body" {
                    div class="notification is-warning" {
                        strong { "Save your recovery key before your first paid entry" }
                        p {
                            "Your passkey is bound to this site's domain. If 5day4cast ever disappears, "
                            "your passkey cannot recover your funds — your saved recovery key (nsec) can."
                        }
                    }
                    (recovery_key_save_controls(
                        "passkeyGate",
                        "passkeyGateNsecDisplay",
                        "copyPasskeyGateNsec",
                        recovery.text(),
                    ))
                    div class="field mt-4" {
                        label class="checkbox" {
                            input type="checkbox" id="passkeyGateNsecSavedCheckbox";
                            " I have saved my recovery key in a safe place"
                        }
                    }
                    p class="help is-danger mt-2" id="passkeyGateError" role="alert" {}
                    div class="buttons mt-4" {
                        button type="button" class="button is-primary" id="passkeyGateConfirmButton" disabled {
                            "Continue to payment"
                        }
                        button type="button" class="button is-light" id="passkeyGateCancelButton" {
                            "Cancel"
                        }
                    }
                }
            }
        }
    }
}

fn show_recovery_key_modal(recovery: RecoveryHelp) -> Markup {
    html! {
        div id="showRecoveryKeyModal" class="modal auth-modal" role="dialog" aria-modal="true"
            aria-labelledby="showRecoveryKeyModalTitle" tabindex="-1" data-telemetry="off" {
            div class="modal-background" {}
            div class="modal-card" {
                header class="modal-card-head" {
                    p id="showRecoveryKeyModalTitle" class="modal-card-title" { "Show My Recovery Key" }
                    button class="delete" aria-label="close" id="closeShowRecoveryKeyModal" {}
                }
                section class="modal-card-body" {
                    div id="showRecoveryKeyStep1" {
                        p id="showRecoveryKeyUsernameNote" class="mb-4" {
                            "Re-enter your account password to reveal your recovery key. "
                            "Your password and recovery key never leave this browser."
                        }
                        div class="field" {
                            label class="label" for="showRecoveryKeyPassword" { "Password" }
                            div class="control" {
                                input class="input" type="password" id="showRecoveryKeyPassword"
                                      placeholder="Enter your password" autocomplete="current-password"
                                      data-initial-focus aria-describedby="showRecoveryKeyError";
                            }
                        }
                        p class="help is-danger" id="showRecoveryKeyError" role="alert" {}
                        div class="field is-grouped mt-4" {
                            div class="control is-expanded" {
                                button type="button" class="button is-primary is-fullwidth" id="showRecoveryKeySubmit" {
                                    "Show recovery key"
                                }
                            }
                            div class="control" {
                                button type="button" class="button is-light is-cancel" id="cancelShowRecoveryKey" {
                                    "Cancel"
                                }
                            }
                        }
                    }

                    div id="showRecoveryKeyStep2" class="is-hidden" {
                        div class="notification is-warning" {
                            p {
                                strong { "Keep this key private." }
                                " Anyone with your recovery key can take your funds. It clears when this dialog closes."
                            }
                        }
                        (recovery_key_save_controls(
                            "reveal",
                            "revealNsecDisplay",
                            "copyRevealNsec",
                            recovery.text(),
                        ))
                        button type="button" class="button is-primary is-fullwidth mt-4 is-cancel" id="doneShowRecoveryKey" {
                            "Done"
                        }
                    }
                }
            }
        }
    }
}

fn drive_passphrase_reminder_modal() -> Markup {
    html! {
        div id="drivePassphraseReminderModal" class="modal auth-modal" role="dialog" aria-modal="true"
            aria-labelledby="drivePassphraseReminderTitle" tabindex="-1" data-telemetry="off" {
            div class="modal-background" {}
            div class="modal-card" {
                header class="modal-card-head" {
                    p id="drivePassphraseReminderTitle" class="modal-card-title" {
                        "Check Your Google Drive Backup Passphrase"
                    }
                    button class="delete" aria-label="close" id="closeDriveReminderModal" {}
                }
                section class="modal-card-body" {
                    p class="mb-4" {
                        "It has been a while since you checked your encrypted Google Drive backup passphrase. "
                        "Enter it below to confirm you still remember it — checked locally in this browser with no network request."
                    }
                    div class="field" {
                        label class="label" for="driveReminderPassphrase" { "Backup passphrase" }
                        div class="control" {
                            input class="input" type="password" id="driveReminderPassphrase"
                                  autocomplete="off" spellcheck="false"
                                  placeholder="Enter your backup passphrase" data-initial-focus;
                        }
                    }
                    p class="help is-danger" id="driveReminderError" role="alert" {}
                    p class="help is-success" id="driveReminderStatus" aria-live="polite" {}
                    div class="buttons mt-4" {
                        button type="button" class="button is-primary is-fullwidth" id="driveReminderCheckButton" {
                            "Check passphrase"
                        }
                        button type="button" class="button is-warning is-light is-fullwidth" id="driveReminderForgotButton" {
                            "I forgot it: make a new backup"
                        }
                        button type="button" class="button is-light is-fullwidth" id="driveReminderCloseButton" {
                            "Remind me later"
                        }
                    }
                }
            }
        }
    }
}

fn payout_modal() -> Markup {
    html! {
        div id="payoutModal" class="modal" role="dialog" aria-modal="true" aria-labelledby="payoutModalTitle" tabindex="-1" {
            div class="modal-background" {}
            div class="modal-content" {
                div class="box" {
                    h3 id="payoutModalTitle" class="title is-4" { "Submit Lightning Invoice" }
                    p id="payoutAmountSummary" class="mb-3" {}
                    div class="field" data-telemetry="off" {
                        label class="label" for="lightningInvoice" { "Lightning Invoice" }
                        div class="control" {
                            textarea class="textarea" id="lightningInvoice"
                                     data-initial-focus aria-describedby="payoutAmountSummary payoutModalError"
                                     placeholder="Enter your Lightning invoice here..." {}
                        }
                    }
                    div class="field is-grouped" {
                        div class="control" {
                            button class="button is-primary" id="submitPayoutInvoice" { "Submit" }
                        }
                        div class="control" {
                            button class="button is-light" id="cancelPayoutModal" { "Cancel" }
                        }
                    }
                    div id="payoutModalError" class="notification is-danger is-hidden" role="alert" {}
                }
            }
            button class="modal-close is-large" aria-label="close" {}
        }
    }
}

fn entry_score_modal() -> Markup {
    html! {
        div id="entryScore" class="modal" role="dialog" aria-modal="true" aria-label="Entry picks" tabindex="-1" {
            div class="modal-background" {}
            div class="modal-content" {
                div class="box" {
                    // Emptied on close, which also stops a live entry's refresh.
                    div id="entryValues" data-clear-on-close {}
                }
            }
            button class="modal-close is-large" aria-label="close" {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sign-up help says what this deployment's recovery offers: the key and the recovery
    /// file, and the relay only when records are published. It no longer claims the key is all a
    /// player needs, nor offers a file a deployment without recovery records does not have.
    #[test]
    fn sign_up_says_what_recovery_this_deployment_offers() {
        for help in [
            RecoveryHelp::Off,
            RecoveryHelp::File,
            RecoveryHelp::FileAndRelays,
        ] {
            let html = auth_modals(help, None).into_string();
            assert!(html.contains(help.text()), "{help:?}");
            assert!(!html.contains("all you need"), "{help:?}");
            assert_eq!(
                html.contains("recovery file"),
                help != RecoveryHelp::Off,
                "{help:?}"
            );
            assert_eq!(
                html.contains("Nostr relay"),
                help == RecoveryHelp::FileAndRelays,
                "{help:?}"
            );
        }
    }

    /// The sign-up dialog names the proof-of-work worker's hashed asset, the one URL its
    /// Trusted Types policy admits.
    #[test]
    fn sign_up_names_its_proof_of_work_worker() {
        let html = auth_modals(RecoveryHelp::Off, None).into_string();
        assert!(POW_WORKER_JS.url.starts_with("/assets/pow-worker."));
        assert!(html.contains(&format!(
            r#"id="registerModal" class="modal auth-modal" role="dialog" aria-modal="true" aria-labelledby="registerModalTitle" tabindex="-1" data-pow-worker="{}""#,
            POW_WORKER_JS.url
        )));
    }

    #[test]
    fn sign_up_offers_linked_wallet_setup_only_when_satchel_is_configured() {
        let html = auth_modals(RecoveryHelp::Off, Some("https://wallet.example.org")).into_string();
        for id in [
            "registerLightningAddressSource",
            "passkeyLightningAddressSource",
            "extensionLightningAddressSource",
        ] {
            assert!(html.contains(&format!(r#"id="{id}""#)));
        }
        assert_eq!(html.matches("Set up Satchel (recommended)").count(), 3);
        assert_eq!(html.matches("data-signup-satchel").count(), 3);
        assert!(html.contains("fill in your Lightning Address automatically"));
        assert!(html.contains(r#"href="https://wallet.example.org/wallet""#));

        let html = auth_modals(RecoveryHelp::Off, None).into_string();
        assert!(!html.contains("Satchel"));
        assert!(!html.contains("data-wallet-choice"));
        assert!(html.contains(r#"id="registerLightningAddress""#));
    }

    #[test]
    fn sign_up_recovery_step_offers_manager_download_copy_in_order() {
        let html = auth_modals(RecoveryHelp::FileAndRelays, None).into_string();
        let default_slot = html
            .find(r#"data-recovery-default-slot="username""#)
            .expect("default option slot");
        let manager = html
            .find(r#"data-recovery-save="manager""#)
            .expect("password manager option");
        let download = html
            .find(r#"data-recovery-save="download""#)
            .expect("download option");
        let copy = html
            .find(r#"data-recovery-save="copy""#)
            .expect("copy option");
        assert!(default_slot < manager && manager < download && download < copy);
        assert!(html.contains(r#"id="usernameManagerUsername" autocomplete="username""#));
        assert!(html.contains(r#"id="usernameManagerPassword" autocomplete="new-password""#));
        assert!(!html.contains(r#"id="usernamePasswordManagerForm" class="recovery-save-option" data-recovery-save="manager" method="post" action="#));
        assert!(html.contains(
            "Anyone who has this file can take your funds; keep it off shared and synced folders."
        ));
    }

    #[test]
    fn show_recovery_key_modal_reuses_save_controls() {
        let html = auth_modals(RecoveryHelp::FileAndRelays, None).into_string();
        assert!(html.contains(r#"id="showRecoveryKeyModal""#));
        assert!(html.contains(r#"id="showRecoveryKeyPassword""#));
        let group = html
            .find(r#"data-recovery-save-group="reveal""#)
            .expect("reveal save controls group");
        let manager = html[group..]
            .find(r#"data-recovery-save="manager""#)
            .expect("manager option");
        let download = html[group..]
            .find(r#"data-recovery-save="download""#)
            .expect("download option");
        let copy = html[group..]
            .find(r#"data-recovery-save="copy""#)
            .expect("copy option");
        assert!(manager < download && download < copy);
        assert!(html.contains(r#"id="revealManagerUsername" autocomplete="username""#));
        assert!(html.contains(r#"id="revealManagerPassword" autocomplete="new-password""#));
        assert!(html.contains(r#"id="revealDownloadButton""#));
        assert!(html.contains(r#"id="copyRevealNsec""#));
        assert!(html.contains(r#"id="usernameDriveBackupToggle" checked"#));
        assert!(html.contains(r#"id="revealDriveBackupToggle" checked"#));
        assert!(html.contains(r#"id="drivePassphraseReminderModal""#));
        assert!(html.contains("Google learns that you use 5day4cast"));
        assert!(html.contains(RECOVERY_MIRROR_URL));
    }
}
