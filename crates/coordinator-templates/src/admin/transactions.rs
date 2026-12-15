//! Public transaction records with fees derived only from verified previous-output evidence.
use coordinator_core::admin_reports::funds::TxDiagramView;
use maud::{html, Markup};

pub fn transaction_diagram(tx: &TxDiagramView, explorer_url: &str, title: &str) -> Markup {
    let txid = tx.txid.as_str();
    let short_start: String = txid.chars().take(8).collect();
    let short_end: String = txid
        .chars()
        .rev()
        .take(8)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    html! {
        details.transaction-record {
            summary { strong { (title) " transaction" } " · " code { (short_start) "…" (short_end) } }
            div.transaction-detail {
                @if !explorer_url.is_empty() { a href=(format!("{}/tx/{txid}", explorer_url.trim_end_matches('/'))) rel="noreferrer" { "Open in explorer ↗" } }
                pre.transaction-json tabindex="0" aria-label=(format!("{title} decoded transaction JSON")) { code { (tx.decoded_json) } }
                details { summary { "Raw transaction hex" } pre.transaction-hex tabindex="0" { code { (tx.raw_hex) } } }
                p.note { "Null values are unknown. Fees require complete previous outputs. An RBF signal does not establish that replacement is safe for the contract." }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_truncated_txid_explorer_link_and_escapes_json() {
        let tx = TxDiagramView {
            txid: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            decoded_json: "{\"note\":\"<script>\"}".into(),
            raw_hex: "02000000".into(),
        };
        let html =
            transaction_diagram(&tx, "https://mempool.space/signet/", "Funding").into_string();
        assert!(html.contains("Funding transaction"));
        assert!(html.contains("01234567…89abcdef"));
        assert!(html.contains("https://mempool.space/signet/tx/0123456789abcdef"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("02000000"));
    }
}
