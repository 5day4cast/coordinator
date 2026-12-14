use std::{io::Write, sync::Arc};

use bitcoin::Network;
use coordinator::{
    api::admin_auth::{AdminAccess, AdminCredentials},
    config::Settings,
    domain::{CoordinatorFee, CreateEvent},
    startup::{admin_app, build_app},
};
use coordinator_cli::admin_cli::{list_table, show_text, AdminClient};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn token_access() -> AdminAccess {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(file, "{TOKEN}").unwrap();
    AdminAccess::Token(AdminCredentials::load(file.path()).unwrap())
}

/// `coordinator admin` against the real operator listener: create, list, show and delete a
/// competition with the bearer token, and be refused without it.
#[tokio::test]
async fn the_admin_command_line_drives_competitions_through_the_operator_listener() {
    let data = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.db_settings.data_folder = data.path().display().to_string();
    settings.bitcoin_settings.mock_enabled = true;
    settings.ln_settings.mock_enabled = true;
    settings.coordinator_settings.mock_oracle = true;
    settings.coordinator_settings.oracle_url = String::from("mock://oracle");
    settings.recovery_settings.key_file =
        data.path().join("recovery_key.pem").display().to_string();

    let (state, tasks, cancel, databases) = build_app(settings).await.unwrap();
    let state = Arc::new(state);
    let admin = admin_app(state.clone(), Arc::new(token_access()), Network::Regtest);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, admin).await.unwrap() });

    let mut token = tempfile::NamedTempFile::new().unwrap();
    writeln!(token, "  {TOKEN}  ").unwrap();
    let client = AdminClient::with_token_file(&url, Some(token.path())).unwrap();

    let now = time::OffsetDateTime::now_utc();
    let event = CreateEvent {
        id: uuid::Uuid::now_v7(),
        signing_date: now + time::Duration::hours(33),
        start_observation_date: now + time::Duration::hours(6),
        end_observation_date: now + time::Duration::hours(30),
        locations: vec!["KDEN".into()],
        number_of_values_per_entry: 1,
        number_of_places_win: 1,
        total_allowed_entries: 3,
        entry_fee: 5000,
        coordinator_fee: CoordinatorFee::whole_percent(5),
        total_competition_pool: 15000,
        relative_locktime_block_delta: None,
        unlisted: true,
        scoring_rules: None,
        scoring_fields: None,
        max_entries_per_player: 1,
        contract_options: None,
        streak: None,
    };
    let id = client.create(&event).await.unwrap();
    assert_eq!(id, event.id);

    let listed = client.competitions().await.unwrap();
    let created = listed.iter().find(|c| c.id == id).expect("listed");
    assert_eq!(created.state, "created");
    assert!(created.event_submission.unlisted);
    assert!(created.refunds.is_none());
    assert!(list_table(&listed).contains(&id.to_string()));

    let shown = client.competition(id).await.unwrap();
    assert_eq!(shown.milestones[0].name, "created");
    let text = show_text(&shown);
    assert!(
        text.contains("KDEN") && text.contains("no funded escrows"),
        "{text}"
    );

    let missing = client.competition(uuid::Uuid::now_v7()).await.unwrap_err();
    assert!(missing.to_string().contains("404"), "{missing:#}");

    let anonymous = AdminClient::new(&url, None).unwrap();
    let refused = anonymous.competitions().await.unwrap_err();
    assert!(refused.to_string().contains("401"), "{refused:#}");

    client.delete(id).await.unwrap();
    assert!(client.competition(id).await.is_err());

    server.abort();
    let _ = server.await;
    cancel.cancel();
    for handle in state.background_threads.values() {
        handle.abort();
    }
    tasks.wait().await;
    databases.close().await.unwrap();
}
