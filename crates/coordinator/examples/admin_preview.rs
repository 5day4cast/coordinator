//! Render the discovery view from saved public oracle responses, without running a coordinator.
//! Usage: cargo run -p coordinator --example admin_preview -- eligible.json forecasts.json output-dir YYYY-MM-DD
use coordinator::{
    infra::{
        admin_weather::{Candidate, Discovery, EligibleStation, Filters, Forecast},
        refresh_cache::{Cached, Fetched},
    },
    templates::{
        admin::discovery::discovery,
        assets,
        layouts::admin::{admin_base, AdminPageConfig},
    },
};
use std::{path::PathBuf, sync::Arc};

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    anyhow::ensure!(
        args.len() == 4,
        "expected eligible.json forecasts.json output-dir YYYY-MM-DD"
    );
    let stations: Vec<EligibleStation> = serde_json::from_slice(&std::fs::read(&args[0])?)?;
    let forecasts: Vec<Forecast> = serde_json::from_slice(&std::fs::read(&args[1])?)?;
    let candidates: Vec<_> = stations
        .into_iter()
        .filter_map(|eligible| {
            let rows: Vec<_> = forecasts
                .iter()
                .filter(|f| f.station_id == eligible.station.station_id)
                .collect();
            Some(Candidate {
                eligible,
                high: rows.iter().map(|f| f.temp_high).max()?,
                low: rows.iter().map(|f| f.temp_low).min()?,
                wind_knots: rows.iter().filter_map(|f| f.wind_speed).max(),
                rain_chance: rows.iter().filter_map(|f| f.precip_chance).max(),
                precip_amt: None,
                snow_amt: None,
                mix_amt: None,
                forecasts: rows.into_iter().cloned().collect(),
            })
        })
        .collect();
    let day = time::Date::parse(
        &args[3],
        &time::format_description::parse_borrowed::<2>("[year]-[month]-[day]")?,
    )?;
    let filters = Filters {
        day: args[3].clone(),
        ..Default::default()
    };
    let window = filters.window(day.midnight().assume_utc() - time::Duration::DAY)?;
    let data = Cached {
        latest: Some(Arc::new(Fetched::new(Discovery {
            eligible_count: candidates.len(),
            missing_forecasts: 0,
            candidates,
        }))),
        refreshing: false,
    };
    let snapshot = data.snapshot();
    let content = maud::html! { div class="notification" { "Read-only layout preview · saved oracle data · creation is not connected" } (discovery(&filters, &window, &snapshot, "signet", 1)) };
    let page = admin_base(
        &AdminPageConfig {
            title: "Weather discovery preview",
            api_base: "",
            oracle_base: "",
            explorer_url: "",
            network: "signet",
            csrf_token: None,
            active: None,
        },
        content,
    )
    .into_string();
    let out = PathBuf::from(&args[2]);
    std::fs::create_dir_all(out.join("assets"))?;
    for asset in assets::ALL {
        if asset.content_type.starts_with("text/") {
            std::fs::write(out.join(asset.url.trim_start_matches('/')), asset.bytes)?;
        }
    }
    std::fs::write(out.join("index.html"), page)?;
    let script = bitcoin::ScriptBuf::from_bytes(hex::decode(
        "00141111111111111111111111111111111111111111",
    )?);
    let tx = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: bitcoin::OutPoint::new(
                "1111111111111111111111111111111111111111111111111111111111111111".parse()?,
                0,
            ),
            script_sig: bitcoin::ScriptBuf::new(),
            sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: bitcoin::Witness::new(),
        }],
        output: vec![
            bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(12000),
                script_pubkey: script.clone(),
            },
            bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(2500),
                script_pubkey: script.clone(),
            },
        ],
    };
    let mut psbt = bitcoin::Psbt::from_unsigned_tx(tx.clone())?;
    psbt.inputs[0].witness_utxo = Some(bitcoin::TxOut {
        value: bitcoin::Amount::from_sat(15000),
        script_pubkey: script,
    });
    let diagram = coordinator::api::routes::views::tx_diagram_view(
        &tx,
        "signet",
        "Preview only: this transaction has not been broadcast",
        Some(&psbt.to_string()),
        None,
    );
    let content = maud::html! { main.admin-workspace { p.eyebrow { "Layout fixture · synthetic transaction" } h1 { "Inspect the money" }
        (coordinator::templates::admin::transactions::transaction_diagram(&diagram, "", "Funding"))
    } };
    let page = admin_base(
        &AdminPageConfig {
            title: "Funds preview",
            api_base: "",
            oracle_base: "",
            explorer_url: "",
            network: "signet",
            csrf_token: None,
            active: None,
        },
        content,
    )
    .into_string();
    std::fs::write(out.join("funds.html"), page)?;

    funds_preview(&out, &tx)?;
    wallet_preview(&out)?;
    payments_preview(&out)?;
    scorecard_preview(&out)?;
    stats_preview(&out)?;
    visitors_ux_preview(&out)?;
    Ok(())
}

fn funds_preview(out: &std::path::Path, tx: &bitcoin::Transaction) -> anyhow::Result<()> {
    use bitcoin::{
        hashes::{sha256, Hash},
        secp256k1::{Secp256k1, SecretKey},
    };
    use coordinator::domain::{
        admin_funds::*, ArkCommitment, Competition, CoordinatorFee, CreateEvent,
    };
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
    let invoice = |sats: u64, proof: u8| {
        InvoiceBuilder::new(Currency::Signet)
            .description("Synthetic support preview".into())
            .payment_hash(sha256::Hash::hash(&[proof; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .amount_milli_satoshis(sats * 1000)
            .duration_since_epoch(std::time::Duration::from_secs(1_800_000_000))
            .min_final_cltv_expiry_delta(18)
            .build_signed(|hash| {
                Secp256k1::new()
                    .sign_ecdsa_recoverable(hash, &SecretKey::from_slice(&[9; 32]).unwrap())
            })
            .unwrap()
            .to_string()
    };
    let now = time::OffsetDateTime::now_utc();
    let mut c = Competition::new(&CreateEvent {
        id: uuid::Uuid::from_u128(100),
        signing_date: now,
        start_observation_date: now - time::Duration::DAY,
        end_observation_date: now - time::Duration::HOUR,
        locations: vec!["KSEA".into(), "KPDX".into()],
        number_of_values_per_entry: 1,
        number_of_places_win: 1,
        total_allowed_entries: 2,
        entry_fee: 5000,
        coordinator_fee: CoordinatorFee::whole_percent(5),
        total_competition_pool: 10000,
        relative_locktime_block_delta: None,
        unlisted: false,
        scoring_rules: None,
        scoring_fields: None,
        max_entries_per_player: 1,
        contract_options: None,
        streak: None,
    });
    c.funding_transaction = Some(tx.clone());
    c.funding_outpoint = Some(bitcoin::OutPoint::new(tx.compute_txid(), 0));
    c.funding_confirmed_at = Some(now);
    let mut tickets = Vec::new();
    for index in 0..2 {
        let t = FundsTicket {
            ticket_id: uuid::Uuid::from_u128(101 + index).to_string(),
            competition_id: c.id.to_string(),
            entry_id: Some(uuid::Uuid::from_u128(201 + index).to_string()),
            payment_hash: format!("{:064x}", 300 + index),
            invoice: Some(invoice(6050, 1 + index as u8)),
            paid_at: Some("2026-10-02 11:00:00".into()),
            settled_at: Some("2026-10-02 11:00:02".into()),
            network_fee_sats: 750,
            escrow_address: Some(format!("ark1_synthetic_escrow_{index}")),
            swap_id: Some(uuid::Uuid::from_u128(301 + index).to_string()),
            vtxo: Some(format!("{:064x}:0", 400 + index)),
            escrow_sats: Some(6000),
            funded_at: Some(now.unix_timestamp()),
            refund_opens_at: Some(now.unix_timestamp() + 3600),
            escrow_pooled: true,
            ..Default::default()
        };
        let mut flow = TicketFlow {
            ticket: t,
            ..Default::default()
        };
        flow.payouts.push(FundsPayout {
            id: uuid::Uuid::from_u128(401 + index).to_string(),
            entry_id: flow.ticket.entry_id.clone().unwrap(),
            invoice: invoice(5000, 5 + index as u8),
            payment_hash: Some(format!("{:064x}", 500 + index)),
            amount_sats: 5000,
            initiated_at: "2026-10-02 12:00:00".into(),
            failed_at: Some("2026-10-02 12:00:01".into()),
            send_attempts: 2,
            lightning_address: Some("player@example.test".into()),
            ..Default::default()
        });
        if index == 0 {
            let mut paid = flow.payouts[0].clone();
            paid.id = uuid::Uuid::from_u128(501).to_string();
            paid.payment_hash = Some("b".repeat(64));
            paid.failed_at = None;
            paid.succeeded_at = Some("2026-10-02 12:01:00".into());
            flow.payouts.push(paid);
        } else {
            flow.payouts[0].failed_at = None;
            flow.payouts[0].next_send_at = Some(now.unix_timestamp() + 60);
        }
        tickets.push(flow);
    }
    let data = FundsPage {
        total: 2,
        tickets,
        commitment: Some(ArkCommitment {
            batch_id: "batch-preview".into(),
            commitment_tx: bitcoin::consensus::encode::serialize_hex(tx),
            funding_vout: 0,
        }),
    };
    let c_view = coordinator::api::routes::views::funds_competition_view(&c, "signet");
    let data_view = coordinator::api::routes::views::funds_page_view(&c, &data, "signet");
    let content = maud::html! {main.admin-workspace {p.eyebrow {"Synthetic support fixture · no real customer payments"} h1 {"Follow the money"} (coordinator::templates::admin::funds::funds_graph(&c_view,&data_view,""))}};
    let page = admin_base(
        &AdminPageConfig {
            title: "Funds support preview",
            api_base: "",
            oracle_base: "",
            explorer_url: "",
            network: "signet",
            csrf_token: None,
            active: None,
        },
        content,
    )
    .into_string();
    std::fs::write(out.join("customer-funds.html"), page)?;
    large_pools_preview(out, &c, &data, &invoice)?;
    let mut refund = data;
    c.funding_transaction = None;
    c.funding_outpoint = None;
    c.funding_confirmed_at = None;
    c.cancelled_at = Some(now);
    refund.commitment = None;
    for flow in &mut refund.tickets {
        flow.payouts.clear();
        flow.ticket.escrow_pooled = false;
        flow.ticket.refund_created_at = Some(now.unix_timestamp() - 90);
        flow.ticket.refund_updated_at = Some(now.unix_timestamp() - 20);
        flow.ticket.refund_opens_at = Some(now.unix_timestamp() - 120);
        flow.ticket.entry_id = None;
        flow.ticket.refund_id = Some(uuid::Uuid::now_v7().to_string());
        flow.ticket.refund_hash = Some("d".repeat(64));
        flow.ticket.refund_state = Some("submitted".into());
        flow.ticket.refund_invoice = Some(invoice(5950, 7));
        flow.ticket.refund_ark_txid = Some("e".repeat(64));
        flow.ticket.refund_fee_sats = Some(50);
    }
    refund.tickets[1].ticket.write_off =
        Some("Player registration never arrived; customer support review".into());
    let c_view = coordinator::api::routes::views::funds_competition_view(&c, "signet");
    let refund_view = coordinator::api::routes::views::funds_page_view(&c, &refund, "signet");
    let content = maud::html! {main.admin-workspace {p.eyebrow {"Synthetic refund fixture · no real customer payments"} h1 {"Refunds and recovery"} (coordinator::templates::admin::funds::funds_graph(&c_view,&refund_view,""))}};
    std::fs::write(
        out.join("customer-refunds.html"),
        admin_base(
            &AdminPageConfig {
                title: "Funds support preview",
                api_base: "",
                oracle_base: "",
                explorer_url: "",
                network: "signet",
                csrf_token: None,
                active: None,
            },
            content,
        )
        .into_string(),
    )?;
    let mut waiting = coordinator::domain::admin_funds::FundsPage {
        total: 3,
        tickets: refund.tickets.clone(),
        commitment: None,
    };
    waiting.tickets.push(waiting.tickets[0].clone());
    for (index, flow) in waiting.tickets.iter_mut().enumerate() {
        let t = &mut flow.ticket;
        t.ticket_id = uuid::Uuid::from_u128(700 + index as u128).to_string();
        t.entry_id = Some(uuid::Uuid::from_u128(800 + index as u128).to_string());
        t.refund_id = None;
        t.refund_state = None;
        t.refund_hash = None;
        t.refund_invoice = None;
        t.refund_ark_txid = None;
        t.refund_fee_sats = None;
        t.refund_created_at = None;
        t.refund_updated_at = None;
        t.write_off = None;
        t.refund_opens_at = match index {
            0 => Some(now.unix_timestamp() + 3600),
            1 => Some(now.unix_timestamp() - 120),
            _ => None,
        };
    }
    let waiting_view = coordinator::api::routes::views::funds_page_view(&c, &waiting, "signet");
    let content = maud::html! {main.admin-workspace {p.eyebrow {"Synthetic refund fixture · no real customer payments"} h1 {"Refunds before the worker starts"} (coordinator::templates::admin::funds::funds_graph(&c_view,&waiting_view,""))}};
    std::fs::write(
        out.join("refund-waiting.html"),
        admin_base(
            &AdminPageConfig {
                title: "Refund timing preview",
                api_base: "",
                oracle_base: "",
                explorer_url: "",
                network: "signet",
                csrf_token: None,
                active: None,
            },
            content,
        )
        .into_string(),
    )?;
    Ok(())
}

fn large_pools_preview(
    out: &std::path::Path,
    source: &coordinator::domain::Competition,
    sample: &coordinator::domain::admin_funds::FundsPage,
    invoice: &impl Fn(u64, u8) -> String,
) -> anyhow::Result<()> {
    use coordinator::domain::{admin_funds::*, CompetitionKind, PoolSummary, QueueSummary};
    use coordinator::templates::admin::funds::{funds_graph, pool_funds, pool_navigation};
    use uuid::Uuid;
    let mut parent = source.clone();
    parent.id = Uuid::from_u128(900);
    parent.kind = CompetitionKind::Queued;
    parent.queue = Some(QueueSummary {
        pool_rules: coordinator_escrow::pools::PoolRules::new(2, 25).unwrap(),
        entries: 75,
        max_entries: 500,
        held: 75,
        stake_sats: 5000,
        terms_digest: "preview-terms".into(),
        pools: (0..3)
            .map(|index| PoolSummary {
                competition_id: Uuid::from_u128(901 + u128::from(index)),
                pool_index: index,
                players: 25,
            })
            .collect(),
    });
    let render = |content: maud::Markup| {
        let mut html = admin_base(
            &AdminPageConfig {
                title: "Funds support preview",
                api_base: "",
                oracle_base: "",
                explorer_url: "",
                network: "signet",
                csrf_token: None,
                active: None,
            },
            content,
        )
        .into_string();
        for index in 0..3 {
            let id = Uuid::from_u128(901 + index);
            // Keep this static preview's navigation local; live service links remain disconnected.
            for row in 0..25 {
                let ticket = Uuid::from_u128(10000 + index * 100 + row);
                html = html.replace(
                    &format!("/admin/funds?competition={id}&amp;ticket={ticket}"),
                    &format!("/pool-{}-entry-{}.html", index + 1, row + 1),
                );
            }
            html = html.replace(
                &format!("/admin/funds?competition={id}&amp;view=flow"),
                &format!("/pool-{}-flow.html", index + 1),
            );
            html = html.replace(
                &format!("/admin/funds?competition={id}"),
                &format!("/pool-{}.html", index + 1),
            );
        }
        html.replace(
            &format!("/admin/funds?competition={}", parent.id),
            "/competition-pools.html",
        )
    };
    let parent_view = coordinator::api::routes::views::funds_competition_view(&parent, "signet");
    std::fs::write(
        out.join("competition-pools.html"),
        render(maud::html! {
            main.admin-workspace {p.eyebrow {"Synthetic preview · 75 entries across three pools"} h1 {"KSEA · KPDX competition"}
                (pool_navigation(&parent_view,parent.id)) p.note {"Select a pool to follow its own contract and entries."}
            }
        }),
    )?;
    for index in 0..3u128 {
        let mut c = source.clone();
        c.id = Uuid::from_u128(901 + index);
        c.parent_id = Some(parent.id);
        c.pool_index = Some(index as u32);
        c.kind = CompetitionKind::Pool;
        c.event_submission.total_allowed_entries = 25;
        c.event_submission.total_competition_pool = 125000;
        let mut tx = c.funding_transaction.take().unwrap();
        tx.output[0].value = bitcoin::Amount::from_sat(125000);
        tx.lock_time = bitcoin::absolute::LockTime::from_consensus(index as u32);
        c.funding_outpoint = Some(bitcoin::OutPoint::new(tx.compute_txid(), 0));
        c.funding_transaction = Some(tx.clone());
        let mut tickets = Vec::new();
        for row in 0..25u128 {
            let mut flow = sample.tickets[0].clone();
            let id = Uuid::from_u128(10000 + index * 100 + row).to_string();
            flow.ticket.ticket_id = id.clone();
            flow.ticket.entry_id = Some(id.clone());
            flow.ticket.competition_id = c.id.to_string();
            flow.ticket.payment_hash = format!("{:064x}", 10000 + index * 100 + row);
            flow.ticket.invoice = Some(invoice(6050, (index * 25 + row + 1) as u8));
            flow.ticket.swap_id = Some(Uuid::from_u128(20000 + index * 100 + row).to_string());
            flow.ticket.vtxo = Some(format!("{:064x}:0", 30000 + index * 100 + row));
            flow.ticket.escrow_address =
                Some(format!("ark1_preview_pool_{}_entry_{}", index + 1, row + 1));
            flow.payouts.clear();
            if index == 1 && row == 0 {
                let mut payout = sample.tickets[0].payouts[0].clone();
                payout.entry_id = id;
                payout.id = Uuid::from_u128(40000).to_string();
                payout.amount_sats = 125000;
                payout.invoice = invoice(125000, 90);
                payout.payment_hash = Some("9".repeat(64));
                flow.payouts.push(payout.clone());
                payout.id = Uuid::from_u128(40001).to_string();
                payout.failed_at = None;
                payout.payment_hash = Some("8".repeat(64));
                payout.next_send_at = Some(1800000300);
                flow.payouts.push(payout);
            }
            if index == 2 {
                flow.ticket.escrow_pooled = false;
                flow.ticket.refund_opens_at =
                    Some(time::OffsetDateTime::now_utc().unix_timestamp() - 180);
                flow.ticket.refund_ark_txid = Some(format!("{:064x}", 60000 + row));
                flow.ticket.refund_created_at =
                    Some(time::OffsetDateTime::now_utc().unix_timestamp() - 120);
                flow.ticket.refund_updated_at =
                    Some(time::OffsetDateTime::now_utc().unix_timestamp() - 60);
                flow.ticket.refund_id = Some(Uuid::from_u128(50000 + row).to_string());
                flow.ticket.refund_hash = Some(format!("{:064x}", 50000 + row));
                flow.ticket.refund_state =
                    Some(if row < 23 { "settled" } else { "submitted" }.into());
                flow.ticket.refund_invoice = Some(invoice(5950, 100 + row as u8));
                if row == 24 {
                    flow.ticket.write_off = Some("Refund requires operator review".into());
                }
            }
            tickets.push(flow);
        }
        if index == 2 {
            c.funding_transaction = None;
            c.funding_outpoint = None;
            c.funding_confirmed_at = None;
            c.cancelled_at = Some(time::OffsetDateTime::now_utc());
        }
        let page = FundsPage {
            total: 25,
            tickets,
            commitment: None,
        };
        let c_view = coordinator::api::routes::views::funds_competition_view(&c, "signet");
        let page_view = coordinator::api::routes::views::funds_page_view(&c, &page, "signet");
        let heading = maud::html! {p.eyebrow {"Synthetic preview · no real payments"} h1 {"KSEA · KPDX competition"} (pool_navigation(&parent_view,c.id))};
        let content = maud::html! {main.admin-workspace {(heading.clone()) (pool_funds(&c_view,&page_view,""))}};
        std::fs::write(
            out.join(format!("pool-{}.html", index + 1)),
            render(content),
        )?;
        std::fs::write(
            out.join(format!("pool-{}-flow.html", index + 1)),
            render(
                maud::html! {main.admin-workspace {(heading.clone()) (funds_graph(&c_view,&page_view,""))}},
            ),
        )?;
        for (row, ticket) in page.tickets.iter().take(25).enumerate() {
            let entry_page = FundsPage {
                total: 1,
                tickets: vec![ticket.clone()],
                commitment: None,
            };
            let entry_page_view =
                coordinator::api::routes::views::funds_page_view(&c, &entry_page, "signet");
            std::fs::write(
                out.join(format!("pool-{}-entry-{}.html", index + 1, row + 1)),
                render(
                    maud::html! {main.admin-workspace {(heading.clone()) (funds_graph(&c_view,&entry_page_view,""))}},
                ),
            )?;
        }
    }
    Ok(())
}

fn wallet_preview(out: &std::path::Path) -> anyhow::Result<()> {
    use coordinator::{
        domain::admin_wallet::{OnchainBalance, WalletOverview},
        infra::{
            ark_swap::SwapWallet,
            lightning::{ChannelBalance, NodeInfo},
        },
        templates::admin::wallet::wallet_page,
    };
    let data = WalletOverview {
        settled_address: None,
        settled: None,
        node: Some(serde_json::from_value::<NodeInfo>(
            serde_json::json!({"alias":"Example coordinator node", "identity_pubkey":"02abcdef0123456789abcdef0123456789abcdef0123456789abcdef012345678901", "synced_to_chain":true, "synced_to_graph":true, "num_active_channels":3, "num_inactive_channels":1,"num_pending_channels":0,"block_height":283000}),
        )?),
        channels: Some(
            serde_json::from_value::<ChannelBalance>(
                serde_json::json!({"local_balance":{"sat":"1250000"},"remote_balance":{"sat":"2800000"},"unsettled_local_balance":{"sat":"15000"}}),
            )?
            .to_balances(),
        ),
        onchain: Some(OnchainBalance {
            confirmed_sat: 500000,
            unconfirmed_sat: 20000,
            locked_sat: 150000,
        }),
        ark_configured: true,
        ark: Some(SwapWallet {
            payable_sat: Some(120000),
            expiring_sat: Some(25000),
            boarding_sat: Some(30000),
            recoverable_sat: Some(0),
            confirmed_sat: Some(100000),
            pre_confirmed_sat: Some(45000),
            earliest_expiry: Some(1791100000),
            boarding_address: Some("Preview only · verify the live address in ark-swapd".into()),
            ..Default::default()
        }),
    };
    for (name, data) in [
        ("wallet", data),
        (
            "wallet-unavailable",
            WalletOverview {
                ark_configured: true,
                ..Default::default()
            },
        ),
    ] {
        let page = admin_base(&AdminPageConfig { title: "Node & wallets preview", active: None, api_base:"", oracle_base:"", explorer_url:"", network:"signet", csrf_token:None }, maud::html! { p.notice { "Synthetic layout preview · balances are examples" } (wallet_page("signet", &data)) }).into_string();
        std::fs::write(out.join(format!("{name}.html")), page)?;
    }
    Ok(())
}

fn payments_preview(out: &std::path::Path) -> anyhow::Result<()> {
    use coordinator::{
        domain::admin_payments::{
            ErrorBucket, LatencySummary, PaymentException, PaymentExceptionKind, PaymentFunnel,
            PaymentsReport, PaymentsWindow, RefundActivityRow, RefundPipeline,
        },
        templates::admin::payments::payments_page,
    };
    let now = time::OffsetDateTime::now_utc();
    let report = PaymentsReport {
        window: PaymentsWindow::Week,
        generated_at: now,
        arkade_unavailable: false,
        funnel: PaymentFunnel {
            reserved: 120,
            active_reserved: 3,
            expired_unpaid: 21,
            paid: 96,
            escrow_funded: 95,
            entry_used: 94,
            settled: 95,
            hold_released: 1,
            total_paid_sats: 480_000,
            reserved_to_paid: LatencySummary {
                count: 96,
                p50_secs: Some(34),
                p95_secs: Some(182),
                max_secs: Some(410),
            },
            paid_to_funded: LatencySummary {
                count: 95,
                p50_secs: Some(4),
                p95_secs: Some(19),
                max_secs: Some(61),
            },
        },
        refunds: RefundPipeline {
            timelocked: 4,
            timelocked_sats: 21_200,
            earliest_opens_at: Some(now + time::Duration::hours(3)),
            ready_unstarted: 1,
            ready_unstarted_sats: 5_300,
            minted: 1,
            submitting: 0,
            submitted: 1,
            in_progress_sats: 10_600,
            ln_hold_waiting: 0,
            active_errors: 1,
            missing_registration: 0,
            reminted_active: 1,
            paid_in_window: 2,
            settled_in_window: 14,
            ln_released_in_window: 3,
            written_off_in_window: 0,
            written_off_total: 1,
            written_off_sats: 5_000,
            refunded_sats_in_window: 84_420,
            refund_fees_sats_in_window: 380,
            time_to_refund: LatencySummary {
                count: 16,
                p50_secs: Some(48),
                p95_secs: Some(320),
                max_secs: Some(900),
            },
        },
        exceptions: vec![
            PaymentException {
                kind: PaymentExceptionKind::RefundError,
                is_action: true,
                ticket_id: uuid::Uuid::from_u128(9001).to_string(),
                competition_id: uuid::Uuid::from_u128(100).to_string(),
                locations: "KDEN · KSEA".into(),
                sats: Some(5_300),
                age_secs: 2_700,
                stage: "Refund minted (2 recovery remints)".into(),
                detail: "lightning address provider returned 503".into(),
            },
            PaymentException {
                kind: PaymentExceptionKind::PaidWithoutEntry,
                is_action: true,
                ticket_id: uuid::Uuid::from_u128(9002).to_string(),
                competition_id: uuid::Uuid::from_u128(100).to_string(),
                locations: "KDEN · KSEA".into(),
                sats: Some(5_300),
                age_secs: 720,
                stage: "Escrow funded · no entry".into(),
                detail: "Player paid but entry submission did not finish.".into(),
            },
        ],
        error_pareto: vec![
            ErrorBucket {
                reason: "lightning address provider returned 503".into(),
                count: 4,
                share_pct: 80.0,
            },
            ErrorBucket {
                reason: "the escrow's VTXO expired on Arkade".into(),
                count: 1,
                share_pct: 20.0,
            },
        ],
        recent_refunds: vec![
            RefundActivityRow {
                ticket_id: uuid::Uuid::from_u128(9001).to_string(),
                competition_id: uuid::Uuid::from_u128(100).to_string(),
                locations: "KDEN · KSEA".into(),
                state: "minted".into(),
                escrow_sats: Some(5_300),
                fee_sats: 25,
                recovery_remints: 2,
                error: Some("lightning address provider returned 503".into()),
                duration_secs: 2_700,
                updated_at: now - time::Duration::minutes(45),
            },
            RefundActivityRow {
                ticket_id: uuid::Uuid::from_u128(9003).to_string(),
                competition_id: uuid::Uuid::from_u128(101).to_string(),
                locations: "KJFK · KBOS".into(),
                state: "settled".into(),
                escrow_sats: Some(5_300),
                fee_sats: 22,
                recovery_remints: 0,
                error: None,
                duration_secs: 52,
                updated_at: now - time::Duration::minutes(12),
            },
        ],
    };
    let page = admin_base(
        &AdminPageConfig {
            title: "Payments & refunds preview",
            api_base: "",
            oracle_base: "",
            explorer_url: "",
            network: "signet",
            csrf_token: None,
            active: None,
        },
        maud::html! {
            p.notice { "Synthetic layout preview · no real payments or refunds" }
            (payments_page(&report))
        },
    )
    .into_string();
    std::fs::write(out.join("payments-andon.html"), page)?;
    Ok(())
}

fn scorecard_preview(out: &std::path::Path) -> anyhow::Result<()> {
    use coordinator::{
        domain::{
            admin_scorecard::{
                CompetitionScoreRow, FailureBucket, OracleIssue, OracleIssueKind, OracleVerdict,
                PayoutIssue, PayoutIssueKind, ScorecardReport, ScorecardTotals, ScorecardWindow,
                StationReliabilityRow,
            },
            oracle_snapshots::ReadingRevision,
            OperatorPayoutProgress,
        },
        templates::admin::scorecard::scorecard_page,
    };
    use std::collections::BTreeMap;
    let now = time::OffsetDateTime::now_utc();
    let report = ScorecardReport {
        window: ScorecardWindow::Month,
        generated_at: now,
        totals: ScorecardTotals {
            finished_competitions: 14,
            clean_success_competitions: 12,
            failed_or_expired_competitions: 1,
            active_payout_holds: 1,
            unpaid_owed_winners: 1,
            unpaid_owed_sats: 14_550,
            failing_or_retrying_payouts: 2,
            late_oracle_competitions: 1,
            expired_unsigned_in_window: 1,
            revised_oracle_in_window: 1,
            previously_blocked_in_window: 2,
            snapshots_synced: 13,
            settled_total: 14,
        },
        payout_issues: vec![
            PayoutIssue {
                kind: PayoutIssueKind::PayoutHold,
                is_action: true,
                competition_id: uuid::Uuid::from_u128(100).to_string(),
                locations: "KDEN · KSEA".into(),
                entry_id: uuid::Uuid::from_u128(201).to_string(),
                amount_sats: Some(14_550),
                attempts: 0,
                age_secs: 3_900,
                detail: "LND reported unrecorded payment after restore".into(),
                target_href: format!("/admin/funds?q={}", uuid::Uuid::from_u128(201)),
            },
            PayoutIssue {
                kind: PayoutIssueKind::JobRetrying,
                is_action: false,
                competition_id: uuid::Uuid::from_u128(101).to_string(),
                locations: "KJFK · KBOS".into(),
                entry_id: uuid::Uuid::from_u128(202).to_string(),
                amount_sats: Some(9_700),
                attempts: 2,
                age_secs: 720,
                detail: "LNURL callback timed out".into(),
                target_href: format!("/admin/funds?q={}", uuid::Uuid::from_u128(202)),
            },
        ],
        payout_error_pareto: vec![
            FailureBucket {
                reason: "LNURL callback timed out".into(),
                count: 2,
                share_pct: 66.7,
            },
            FailureBucket {
                reason: "LND reported unrecorded payment after restore".into(),
                count: 1,
                share_pct: 33.3,
            },
        ],
        oracle_issues: vec![
            OracleIssue {
                kind: OracleIssueKind::LateBlocked,
                is_action: true,
                competition_id: uuid::Uuid::from_u128(102).to_string(),
                locations: "PAGK · PAMD".into(),
                signing_date: now - time::Duration::hours(2),
                block_code: Some("incomplete_readings".into()),
                detail: "verified baseline and observation required".into(),
                incomplete_labels: vec!["PAGK wind_speed (no forecast)".into()],
            },
            OracleIssue {
                kind: OracleIssueKind::RevisedBeforeSigning,
                is_action: false,
                competition_id: uuid::Uuid::from_u128(100).to_string(),
                locations: "KDEN · KSEA".into(),
                signing_date: now - time::Duration::days(1),
                block_code: Some("data_quality".into()),
                detail: "1 post-window reading revisions · 1 pre-sign blocks".into(),
                incomplete_labels: vec![],
            },
        ],
        competitions: vec![CompetitionScoreRow {
            competition_id: uuid::Uuid::from_u128(100),
            locations: "KDEN · KSEA".into(),
            created_at: now - time::Duration::days(2),
            kind: "single",
            contract_label: "Completed",
            contract_is_ok: true,
            contract_is_action: false,
            paid_entries: 4,
            allowed_entries: 4,
            retained_errors: 0,
            oracle_verdict: OracleVerdict::Revised,
            oracle_note: "1 post-window reading revisions · 1 pre-sign blocks".into(),
            signing_delay_secs: Some(940),
            block_count: 1,
            revisions: vec![ReadingRevision {
                station: "KDEN".into(),
                metric: "temp_high".into(),
                prev_baseline: Some(71.0),
                new_baseline: Some(71.0),
                prev_observed: Some(74.0),
                new_observed: Some(75.5),
                recorded_at: now.unix_timestamp(),
            }],
            incomplete_pairs: vec![],
            payout_progress: Some(OperatorPayoutProgress {
                paid: 1,
                expected: 2,
            }),
            payout_issues_count: 1,
            refund_progress: None,
        }],
        stations: vec![
            StationReliabilityRow {
                station_id: "PAGK".into(),
                city_name: Some("Gulkana, AK".into()),
                competitions_run: 3,
                clean_attested: 1,
                delayed_or_blocked: 1,
                revised_readings: 0,
                expired_unsigned: 1,
                incomplete_by_metric: BTreeMap::from([("wind_speed".into(), 2)]),
                issue_rate_pct: 66.7,
            },
            StationReliabilityRow {
                station_id: "KDEN".into(),
                city_name: Some("Denver, CO".into()),
                competitions_run: 8,
                clean_attested: 7,
                delayed_or_blocked: 0,
                revised_readings: 1,
                expired_unsigned: 0,
                incomplete_by_metric: BTreeMap::new(),
                issue_rate_pct: 12.5,
            },
        ],
    };
    let page = admin_base(
        &AdminPageConfig {
            title: "Scorecard preview",
            api_base: "",
            oracle_base: "",
            explorer_url: "",
            network: "signet",
            csrf_token: None,
            active: None,
        },
        maud::html! {
            p.notice { "Synthetic layout preview · no real competitions or payouts" }
            (scorecard_page(&report))
        },
    )
    .into_string();
    std::fs::write(out.join("scorecard-andon.html"), page)?;
    Ok(())
}

fn stats_preview(out: &std::path::Path) -> anyhow::Result<()> {
    use coordinator::{
        domain::{
            admin_stats::{
                MetricBreakdown, PlayerSkillRow, RulesFilter, SideCounts, SkillAnalysis,
                SkillVerdict, StatsReport, StatsWindow, TieAnalysis, TieExample, TieFormatBucket,
            },
            leaderboard::progress::Metric,
        },
        templates::admin::stats::stats_page,
    };
    let now = time::OffsetDateTime::now_utc();
    let report = StatsReport {
        window: StatsWindow::Month,
        rules: RulesFilter::All,
        generated_at: now,
        total_entries: 92,
        total_picks: 460,
        overall_picks: SideCounts {
            over: 204,
            par: 146,
            under: 110,
            over_evaluated: 180,
            par_evaluated: 130,
            under_evaluated: 100,
            over_hits: 78,
            par_hits: 44,
            under_hits: 41,
            actual_over: 45,
            actual_par: 41,
            actual_under: 34,
        },
        showdown_picks: SideCounts::default(),
        lines_picks: SideCounts {
            over: 172,
            par: 132,
            under: 96,
            over_evaluated: 156,
            par_evaluated: 120,
            under_evaluated: 88,
            over_hits: 68,
            par_hits: 42,
            under_hits: 36,
            actual_over: 38,
            actual_par: 37,
            actual_under: 29,
        },
        fixed_picks: SideCounts {
            over: 32,
            par: 14,
            under: 14,
            over_evaluated: 24,
            par_evaluated: 10,
            under_evaluated: 12,
            over_hits: 10,
            par_hits: 2,
            under_hits: 5,
            actual_over: 7,
            actual_par: 4,
            actual_under: 5,
        },
        by_metric: vec![
            MetricBreakdown {
                metric: Metric::TempHigh,
                label: "Temp High",
                counts: SideCounts {
                    over: 96,
                    par: 48,
                    under: 36,
                    over_evaluated: 84,
                    par_evaluated: 44,
                    under_evaluated: 32,
                    over_hits: 38,
                    par_hits: 16,
                    under_hits: 14,
                    ..Default::default()
                },
                share_of_all_picks_pct: 39.1,
            },
            MetricBreakdown {
                metric: Metric::TempLow,
                label: "Temp Low",
                counts: SideCounts {
                    over: 64,
                    par: 54,
                    under: 42,
                    over_evaluated: 58,
                    par_evaluated: 48,
                    under_evaluated: 38,
                    over_hits: 24,
                    par_hits: 18,
                    under_hits: 15,
                    ..Default::default()
                },
                share_of_all_picks_pct: 34.8,
            },
            MetricBreakdown {
                metric: Metric::WindSpeed,
                label: "Wind Speed",
                counts: SideCounts {
                    over: 44,
                    par: 44,
                    under: 32,
                    over_evaluated: 38,
                    par_evaluated: 38,
                    under_evaluated: 30,
                    over_hits: 16,
                    par_hits: 10,
                    under_hits: 12,
                    ..Default::default()
                },
                share_of_all_picks_pct: 26.1,
            },
        ],
        ties: TieAnalysis {
            scored_competitions: 16,
            unsynced_settled_competitions: 0,
            any_tie_competitions: 9,
            payout_deciding_tie_competitions: 3,
            first_place_tie_competitions: 2,
            all_zero_refund_competitions: 0,
            tied_out_entries: 4,
            by_format: vec![
                TieFormatBucket {
                    rules_label: "Lines",
                    picks_per_entry: 3,
                    pool_bucket: "4–6 players",
                    competitions: 6,
                    any_tie: 5,
                    payout_deciding_ties: 2,
                    first_place_ties: 1,
                    all_zero_refunds: 0,
                },
                TieFormatBucket {
                    rules_label: "Lines",
                    picks_per_entry: 6,
                    pool_bucket: "4–6 players",
                    competitions: 10,
                    any_tie: 4,
                    payout_deciding_ties: 1,
                    first_place_ties: 1,
                    all_zero_refunds: 0,
                },
            ],
            recent_payout_ties: vec![TieExample {
                competition_id: uuid::Uuid::from_u128(100),
                locations: "KDEN · KSEA".into(),
                created_at: now - time::Duration::days(1),
                rules_label: "Lines",
                pool_size: 5,
                places_win: 1,
                cutoff_score: 30,
                tied_at_cutoff: 2,
                tied_out_count: 1,
            }],
        },
        skill: SkillAnalysis {
            unique_players: 18,
            repeat_players: 6,
            field_accuracy_pct: Some(39.8),
            top_quartile_accuracy_pct: Some(56.7),
            bottom_quartile_accuracy_pct: Some(26.7),
            top_quartile_percentile: Some(79.5),
            bottom_quartile_percentile: Some(29.0),
            verdict: SkillVerdict::SkillEmerging,
            leaderboard: vec![
                PlayerSkillRow {
                    pubkey: "aa11bb22cc33dd44".into(),
                    display_name: "stormchaser".into(),
                    entries_total: 10,
                    scored_entries: 9,
                    wins: 5,
                    expected_wins: 2.1,
                    avg_pool_percentile: 81.4,
                    evaluated_picks: 45,
                    correct_picks: 26,
                    pick_accuracy_pct: Some(57.8),
                    over_pct: 42.0,
                    par_pct: 36.0,
                    under_pct: 22.0,
                    paid_sats: 50_000,
                    won_sats: 112_000,
                },
                PlayerSkillRow {
                    pubkey: "ee55ff6677889900".into(),
                    display_name: "windwatcher".into(),
                    entries_total: 8,
                    scored_entries: 7,
                    wins: 1,
                    expected_wins: 1.6,
                    avg_pool_percentile: 34.2,
                    evaluated_picks: 35,
                    correct_picks: 10,
                    pick_accuracy_pct: Some(28.6),
                    over_pct: 62.0,
                    par_pct: 18.0,
                    under_pct: 20.0,
                    paid_sats: 40_000,
                    won_sats: 19_000,
                },
            ],
        },
    };
    let page = admin_base(
        &AdminPageConfig {
            title: "Stats preview",
            api_base: "",
            oracle_base: "",
            explorer_url: "",
            network: "signet",
            csrf_token: None,
            active: None,
        },
        maud::html! {
            p.notice { "Synthetic layout preview · no real entries or scores" }
            (stats_page(&report))
        },
    )
    .into_string();
    std::fs::write(out.join("stats-andon.html"), page)?;
    Ok(())
}

fn visitors_ux_preview(out: &std::path::Path) -> anyhow::Result<()> {
    use coordinator::{
        config::LogsSettings,
        domain::admin_ux::{UxBucket, UxReport, UxWindow},
        infra::visitor_logs::{FrictionReport, FrictionSession, VisitorLogs, Window},
        templates::admin::{
            visitors::{visitors_page_with_ux, VisitorQuery},
            visitors_ux::friction_sessions_fragment,
        },
    };
    use std::collections::BTreeMap;
    let now = time::OffsetDateTime::now_utc();
    let report = UxReport {
        window: UxWindow::Day,
        generated_at: now,
        telemetry_enabled: true,
        page_views_total: 412,
        game_page_views: 158,
        top_pages: vec![],
        marks: BTreeMap::from([
            ("login_start".into(), 26),
            ("login_ok".into(), 23),
            ("login_fail".into(), 3),
            ("session_restored".into(), 64),
            ("signup_start".into(), 19),
            ("signup_validation_fail".into(), 4),
            ("signup_step1_ok".into(), 15),
            ("signup_ok".into(), 13),
            ("signup_fail".into(), 2),
            ("picks_incomplete".into(), 14),
            ("entry_auth_gate".into(), 11),
            ("entry_start".into(), 52),
            ("pay_shown".into(), 48),
            ("pay_copy".into(), 19),
            ("pay_closed_unpaid".into(), 7),
            ("pay_reopen".into(), 4),
            ("pay_ok".into(), 39),
            ("pay_expired".into(), 3),
            ("pay_fail".into(), 1),
            ("entry_done".into(), 38),
            ("entry_fail".into(), 1),
            ("satchel_handoff".into(), 12),
            ("satchel_popup_blocked".into(), 2),
            ("payout_modal_open".into(), 5),
            ("payout_submit".into(), 4),
            ("payout_ok".into(), 4),
            ("ln_address_ok".into(), 7),
            ("ln_address_fail".into(), 1),
        ]),
        js_errors_total: 3,
        js_error_pareto: vec![
            UxBucket {
                key: "entry_form.js:412 · TypeError: cannot read properties of null".into(),
                count: 2,
                share_pct: 66.7,
            },
            UxBucket {
                key: "satchel.js:96 · Error: signer refused".into(),
                count: 1,
                share_pct: 33.3,
            },
        ],
        htmx_errors_total: 4,
        htmx_5xx_total: 1,
        htmx_error_pareto: vec![
            UxBucket {
                key: "GET /competitions/:id/tickets/:id/status -> 503".into(),
                count: 1,
                share_pct: 25.0,
            },
            UxBucket {
                key: "POST /api/v1/users/username/register -> 400".into(),
                count: 3,
                share_pct: 75.0,
            },
        ],
        slow_htmx_total: 6,
        slow_htmx_pareto: vec![UxBucket {
            key: "GET /competitions/:id/leaderboard".into(),
            count: 6,
            share_pct: 100.0,
        }],
        slow_pages_total: 3,
        slow_pages_pareto: vec![UxBucket {
            key: "/competitions/:id".into(),
            count: 3,
            share_pct: 100.0,
        }],
    };
    let logs = VisitorLogs::from_settings(&LogsSettings::default());
    let friction = FrictionReport {
        total_sessions_scanned: 42,
        sessions: vec![FrictionSession {
            sid: "Xq3vT9mPa1Lw0Zb8Yc7Rkd".into(),
            first_ns: (now - time::Duration::minutes(25)).unix_timestamp_nanos() as i64,
            last_ns: (now - time::Duration::minutes(20)).unix_timestamp_nanos() as i64,
            js_errors: 1,
            htmx_errors: 1,
            marks: vec![
                "picks_incomplete".into(),
                "entry_start".into(),
                "pay_shown".into(),
                "pay_closed_unpaid".into(),
            ],
            reasons: vec![
                "1 JS error(s)".into(),
                "1 failed HTMX request(s)".into(),
                "Opened payment modal without paying".into(),
            ],
        }],
        truncated: false,
        took: std::time::Duration::from_millis(85),
    };
    let logs_view = logs.view();
    let page = admin_base(
        &AdminPageConfig {
            title: "Visitors & UX preview",
            api_base: "",
            oracle_base: "",
            explorer_url: "",
            network: "signet",
            csrf_token: None,
            active: None,
        },
        maud::html! {
            p.notice { "Synthetic layout preview · no real browser sessions" }
            (visitors_page_with_ux(&logs_view, &VisitorQuery::default(), Some(&report)))
            div.admin-workspace { (friction_sessions_fragment(Ok(&friction), Window::Day)) }
        },
    )
    .into_string();
    std::fs::write(out.join("visitors-ux-andon.html"), page)?;
    Ok(())
}
