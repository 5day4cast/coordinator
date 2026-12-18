//! `/recover`: the hosted copy of the guided recovery page.
//!
//! Uses the same hand-written script, stylesheet, and recovery-only WASM module as the
//! self-contained `5day4cast-recovery.html` (`scripts/build-recover-page.sh`).

use maud::{html, Markup, DOCTYPE};

use crate::{
    assets::{RECOVER_CSS, RECOVER_JS},
    components::network_banner,
};

pub struct RecoverConfig<'a> {
    pub network: &'a str,
    pub oracle_base: &'a str,
    /// Hash of the WASM package on disk; versions its URLs so browsers can cache it.
    pub wasm_version: &'a str,
    /// Optional Google OAuth client ID for fetching encrypted recovery key backups from Drive.
    pub google_drive_client_id: Option<&'a str>,
    /// Optional OAuth authorization endpoint override (defaults to Google's endpoint in JS).
    pub google_drive_oauth_url: Option<&'a str>,
    /// Optional Drive REST API origin override (defaults to `https://www.googleapis.com` in JS).
    pub google_drive_api_url: Option<&'a str>,
}

pub fn recover_page(config: &RecoverConfig) -> Markup {
    let query = if config.wasm_version.is_empty() {
        String::new()
    } else {
        format!("?v={}", config.wasm_version)
    };
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="UTF-8";
                meta name="viewport" content="width=device-width, initial-scale=1.0";
                title { "5day4cast Recovery Tool" }
                link rel="stylesheet" href=(RECOVER_CSS.url);
                script src=(RECOVER_JS.url) defer {}
            }
            body data-network=(config.network) data-oracle=(config.oracle_base)
                 data-wasm-module=(format!("/ui/pkg/coordinator_recover_wasm.wasm{query}"))
                 data-info-url="/api/v1/recovery/info"
                 data-google-drive-client-id=[config.google_drive_client_id]
                 data-google-drive-oauth-url=[config.google_drive_oauth_url]
                 data-google-drive-api-url=[config.google_drive_api_url]
                 data-telemetry="off" {
                a class="skip-link" href="#recover-main" { "Skip to main content" }
                (network_banner(config.network))
                main class="page" id="recover-main" tabindex="-1" {
                    a class="back-link" href="/competitions" { "← Lobby" }
                    (recover_body())
                }
            }
        }
    }
}

/// The guided recovery flow. Kept in sync with `crates/coordinator-recover-wasm/page/template.html`;
/// a test verifies both carry the exact same element IDs.
fn recover_body() -> Markup {
    html! {
        header class="hero" {
            h1 { "5day4cast Fund Recovery" }
            p class="lead" {
                "Recover your entries and claim funds without the coordinator. Everything runs "
                "locally in your browser: your recovery key never leaves this page."
            }
        }
        section class="panel" aria-labelledby="step1-heading" {
            h2 id="step1-heading" {
                span class="step-badge" { "1" }
                " Who you are"
            }
            form id="recover-form" {
                div class="method-primary" {
                    h3 class="method-heading" { "Recovery key (nsec or key file)" }
                    div class="field-row" {
                        div class="field" {
                            label for="recover-username" { "Account label (optional, for password managers)" }
                            input id="recover-username" name="username" type="text"
                                  autocomplete="username" spellcheck="false"
                                  placeholder="your-username recovery key";
                        }
                        div class="field" {
                            label for="recover-nsec" { "Recovery key (nsec)" }
                            div class="input-with-btn" {
                                input id="recover-nsec" name="password" type="password"
                                      autocomplete="current-password" spellcheck="false"
                                      placeholder="nsec1…";
                                button type="button" id="recover-toggle-nsec" class="btn btn-secondary"
                                       aria-label="Show or hide recovery key" { "Show" }
                            }
                        }
                    }
                    div class="field" {
                        label for="recover-key-file" {
                            "Or choose your downloaded recovery key file ("
                            code { "5day4cast-recovery-key-*.txt" }
                            ")"
                        }
                        input id="recover-key-file" type="file" accept=".txt,text/plain";
                        p class="hint" id="recover-key-file-status" {
                            "Read locally in this page; never uploaded."
                        }
                    }
                }
                div class="method-grid" {
                    div class="method-card" {
                        h3 class="method-heading" { "Encrypted Google Drive backup" }
                        div class="field" {
                            label for="recover-drive-file" {
                                "Choose encrypted backup file ("
                                code { "5day4cast recovery key (encrypted).json" }
                                ")"
                            }
                            input id="recover-drive-file" type="file" accept=".json,application/json";
                            p class="hint" id="recover-drive-file-status" {
                                "Unsealed locally inside WebAssembly with your backup passphrase; never uploaded."
                            }
                        }
                        div class="field" id="recover-drive-passphrase-wrap" hidden {
                            label for="recover-drive-passphrase" { "Backup passphrase" }
                            input id="recover-drive-passphrase" type="password" autocomplete="off"
                                  spellcheck="false" placeholder="Passphrase used when saving to Google Drive";
                        }
                        div class="field" {
                            button type="button" id="recover-drive-load-btn" class="btn btn-secondary" {
                                "Load backup from Google Drive"
                            }
                            p class="hint" id="recover-drive-load-status" {
                                "Signs in to Google in your browser to download "
                                code { "5day4cast recovery key (encrypted).json" }
                                "; Google learns that you use 5day4cast, though it cannot read your key without your passphrase."
                            }
                        }
                    }
                    div class="method-card" id="recover-passkey-section" {
                        h3 class="method-heading" { "Passkey" }
                        div class="field" {
                            button type="button" id="recover-passkey-btn" class="btn btn-secondary" {
                                "Use my passkey"
                            }
                            p class="hint" id="recover-passkey-status" {
                                "Uses your 5day4cast.com passkey directly in this page to unseal your recovery key from relays or your recovery file; no server takes part."
                            }
                            p class="hint" id="recover-passkey-unavailable" hidden {
                                "Passkeys are bound to 5day4cast.com and cannot be used from disk or another site. Use your saved recovery key (nsec) or encrypted Google Drive backup instead."
                            }
                        }
                    }
                    div class="method-card" {
                        h3 class="method-heading" { "Nostr extension" }
                        div class="field" {
                            button type="button" id="recover-extension-btn" class="btn btn-secondary" {
                                "Sign in with Nostr extension"
                            }
                            p class="hint" id="recover-extension-status" {
                                "For accounts created with a NIP-07 Nostr extension that supports NIP-44 decryption."
                            }
                        }
                    }
                }
                hr class="divider";
                h2 id="step2-heading" {
                    span class="step-badge" { "2" }
                    " Find your records"
                }
                p class="hint" {
                    "Uses built-in relays automatically — no settings needed for the default path."
                }
                div class="field" {
                    label for="recover-kit" {
                        "Recovery file (optional, "
                        code { "coordinator-recovery-*.json" }
                        ")"
                    }
                    input id="recover-kit" type="file" accept=".json,application/json";
                }
                details class="settings" {
                    summary { "Additional relays & advanced settings" }
                    div class="settings-body" {
                        div class="field" {
                            label for="recover-relays" {
                                "Extra relays (one "
                                code { "wss://" }
                                " URL per line)"
                            }
                            textarea id="recover-relays" rows="3" spellcheck="false"
                                     placeholder="wss://relay.example" {}
                        }
                        div class="field-row" {
                            div class="field" {
                                label for="recover-network" { "Network" }
                                select id="recover-network" {
                                    option value="auto" selected { "Auto-detect from records" }
                                    option value="bitcoin" { "Bitcoin (mainnet)" }
                                    option value="signet" { "Mutinynet (signet)" }
                                }
                            }
                            div class="field" {
                                label for="recover-coordinator" { "Coordinator recovery key (hex or npub)" }
                                input id="recover-coordinator" autocomplete="off" spellcheck="false"
                                      placeholder="Uses built-in key";
                            }
                        }
                        div class="field-row" {
                            div class="field" {
                                label for="recover-esplora" { "Esplora API" }
                                input id="recover-esplora" autocomplete="off" spellcheck="false"
                                      placeholder="Default for network";
                            }
                            div class="field" {
                                label for="recover-oracle" { "Oracle API" }
                                input id="recover-oracle" autocomplete="off" spellcheck="false"
                                      placeholder="https://4casttruth.win";
                            }
                        }
                        div class="field" {
                            label for="recover-arkd" { "Arkade server URL (optional override)" }
                            input id="recover-arkd" autocomplete="off" spellcheck="false"
                                  placeholder="Uses escrow record or network default";
                        }
                    }
                }
                div class="actions" {
                    button type="submit" id="recover-start" class="btn btn-primary" {
                        "Find my entries"
                    }
                }
            }
            p id="recover-status" class="status" aria-live="polite" {}
        }
        section class="panel" id="recover-entries-section" hidden aria-labelledby="step3-heading" {
            h2 id="step3-heading" {
                span class="step-badge" { "3" }
                " Your entries"
            }
            div id="recover-warnings" {}
            div id="recover-entries" {}
        }
        section class="panel" id="recover-relay-report-section" hidden aria-labelledby="relay-report-heading" {
            h2 id="relay-report-heading" { "Relays tried" }
            p class="hint" {
                "Discovery order: built-in relays, relays in your recovery file, your NIP-65 relay list (kind 10002), then relays you typed."
            }
            div id="recover-relay-report" class="status" aria-live="polite" {}
        }
        section class="panel" id="recover-mirror-section" aria-labelledby="mirror-heading" {
            details id="recover-mirror-details" {
                summary id="mirror-heading" { "Copy my records to another relay" }
                p class="hint" {
                    "Re-publish your signed recovery records (from a v2 recovery file selected above, or from the records just loaded) to any Nostr relay you choose."
                }
                div class="field" {
                    label for="recover-mirror-relays" {
                        "Destination relays (one "
                        code { "wss://" }
                        " URL per line)"
                    }
                    textarea id="recover-mirror-relays" rows="3" spellcheck="false"
                             placeholder="wss://relay.example" {}
                }
                div class="actions" {
                    button type="button" id="recover-mirror-btn" class="btn btn-secondary" {
                        "Copy my records to these relays"
                    }
                }
                div id="recover-mirror-report" class="status" aria-live="polite" {}
            }
        }
        section class="panel" aria-labelledby="log-heading" {
            details id="recover-log-details" open {
                summary id="log-heading" {
                    "Network request log ("
                    span id="recover-log-count" { "0" }
                    ")"
                }
                p class="hint" { "Every outbound connection this page makes, with its host and purpose." }
                div class="table-wrap" tabindex="0" role="region" aria-label="Network request log" {
                    table class="log-table" {
                        thead {
                            tr {
                                th scope="col" { "Time" }
                                th scope="col" { "Kind" }
                                th scope="col" { "Host" }
                                th scope="col" { "Purpose" }
                                th scope="col" { "Result" }
                            }
                        }
                        tbody id="recover-request-log" {}
                    }
                }
            }
        }
        footer class="footer" {
            span { "5day4cast Recovery Tool v" (env!("CARGO_PKG_VERSION")) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> String {
        recover_page(&RecoverConfig {
            network: "signet",
            oracle_base: "https://oracle.example",
            wasm_version: "abc",
            google_drive_client_id: None,
            google_drive_oauth_url: None,
            google_drive_api_url: None,
        })
        .into_string()
    }

    fn ids(html: &str) -> Vec<&str> {
        let mut ids: Vec<&str> = html
            .split(" id=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        ids.sort();
        ids
    }

    /// The single-file template has the exact same element IDs as `/recover`.
    #[test]
    fn standalone_template_has_the_same_form_ids() {
        let standalone = include_str!("../../../../coordinator-recover-wasm/page/template.html");
        assert_eq!(ids(&page()), ids(standalone));
        assert!(standalone.contains("autocomplete=\"username\""));
        assert!(standalone.contains("autocomplete=\"current-password\""));
        assert!(standalone.contains("'sha256-__SCRIPT_SHA256__' 'wasm-unsafe-eval'"));
    }

    #[test]
    fn loads_only_its_own_script_and_the_recovery_wasm() {
        let html = page();
        assert!(html.contains("data-wasm-module=\"/ui/pkg/coordinator_recover_wasm.wasm?v=abc\""));
        assert!(html.contains(RECOVER_JS.url));
        assert!(html.contains(RECOVER_CSS.url));
        for script in html.split("<script").skip(1) {
            assert!(
                script.starts_with(" src=\"/assets/"),
                "inline script: <script{script}"
            );
        }
        assert!(!html.contains(" style="));
        assert!(!html.contains("checkbox"));
    }
}
