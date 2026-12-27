use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

use annie_mei::commands::{BotCommand, anime, ping};
use httpmock::{Method::PATCH, Method::POST, MockServer};
use serde_json::json;
use serenity::{
    http::HttpBuilder,
    model::{application::Interaction, id::ApplicationId},
};
use tracing::instrument::WithSubscriber;

// Both anime tests use the same tracing callsite. Keep the unsubscribed test
// from registering it while the capture test's scoped subscriber is active.
static ANIME_DELIVERY_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("log capture lock").write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn ping_fixture_routes_and_sends_interaction_callback() {
    let interaction: Interaction =
        serde_json::from_str(include_str!("fixtures/interactions/ping.json"))
            .expect("fixture should deserialize as a Serenity interaction");
    let command = interaction
        .into_command()
        .expect("fixture should contain a command interaction");

    let routed_command = BotCommand::from_name(&command.data.name);
    assert_eq!(routed_command, Some(BotCommand::Ping));

    let server = MockServer::start_async().await;
    let callback = server
        .mock_async(|when, then| {
            when.method(POST)
                .path(
                    "/api/v10/interactions/100000000000000001/\
                     synthetic-interaction-token/callback",
                )
                .json_body(json!({
                    "type": 4,
                    "data": {
                        "content": "Hi <@100000000000000005>! I'm Annie Mei, awake and ready to help with anime, manga, recommendations, and theme songs.",
                        "attachments": []
                    }
                }));
            then.status(204);
        })
        .await;
    let http = HttpBuilder::new("synthetic-bot-token")
        .proxy(server.base_url())
        .ratelimiter_disabled(true)
        .build();

    ping::run_with_http(&http, &command)
        .await
        .expect("ping adapter should send the callback");

    callback.assert_async().await;
}

#[tokio::test]
async fn invalid_anime_fixture_defers_then_edits_original_response() {
    let _delivery_test = ANIME_DELIVERY_TEST.lock().await;
    let interaction: Interaction =
        serde_json::from_str(include_str!("fixtures/interactions/anime-invalid.json"))
            .expect("fixture should deserialize as a Serenity interaction");
    let command = interaction
        .into_command()
        .expect("fixture should contain a command interaction");

    let routed_command = BotCommand::from_name(&command.data.name);
    assert_eq!(routed_command, Some(BotCommand::Anime));

    let server = MockServer::start_async().await;
    let defer = server
        .mock_async(|when, then| {
            when.method(POST)
                .path(
                    "/api/v10/interactions/200000000000000001/\
                     synthetic-anime-token/callback",
                )
                .json_body(json!({
                    "type": 5,
                    "data": { "attachments": [] }
                }));
            then.status(204);
        })
        .await;
    let edit = server
        .mock_async(|when, then| {
            when.method(PATCH)
                .path(
                    "/api/v10/webhooks/200000000000000002/\
                     synthetic-anime-token/messages/@original",
                )
                .json_body(json!({
                    "content": "I couldn't use that search: Input must not be empty. Try an anime title or AniList ID."
                }));
            then.delay(Duration::from_millis(50))
                .status(404)
                .json_body(json!({"message": "Unknown interaction", "code": 10062}));
        })
        .await;
    let http = HttpBuilder::new("synthetic-bot-token")
        .application_id(ApplicationId::new(200000000000000002))
        .proxy(server.base_url())
        .ratelimiter_disabled(true)
        .build();

    let captured = LogCapture::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let search_term = anime::command::defer_and_validate_search(&http, &command)
        .with_subscriber(subscriber)
        .await;

    assert_eq!(search_term, None);
    defer.assert_async().await;
    edit.assert_async().await;

    let bytes = captured.0.lock().expect("log capture lock");
    let logs = std::str::from_utf8(&bytes).expect("UTF-8 logs");
    let deliveries: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("organic_discord_delivery"))
        .collect();
    assert_eq!(deliveries.len(), 2, "{logs}");
    assert!(
        deliveries[0].contains("stage=\"ack\" outcome=\"accepted\""),
        "{logs}"
    );
    assert!(
        deliveries[1].contains("stage=\"reply\" outcome=\"rejected\""),
        "{logs}"
    );
    let cohort_times: Vec<i64> = deliveries
        .iter()
        .map(|line| {
            line.split_whitespace()
                .find_map(|field| field.strip_prefix("ack_at_ms="))
                .expect("acknowledgement timestamp")
                .parse()
                .expect("epoch milliseconds")
        })
        .collect();
    assert_eq!(cohort_times[0], cohort_times[1], "{logs}");
    assert!(
        deliveries
            .iter()
            .all(|line| !line.contains("synthetic-anime-token")
                && !line.contains("200000000000000001")),
        "{logs}"
    );
}

#[tokio::test]
async fn rejected_acknowledgement_cannot_send_a_final_reply() {
    let _delivery_test = ANIME_DELIVERY_TEST.lock().await;
    let command = serde_json::from_str::<Interaction>(include_str!(
        "fixtures/interactions/anime-invalid.json"
    ))
    .expect("valid fixture")
    .into_command()
    .expect("command interaction");
    let server = MockServer::start_async().await;
    let defer = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/api/v10/interactions/200000000000000001/synthetic-anime-token/callback");
            then.status(404)
                .json_body(json!({"message": "Unknown interaction", "code": 10062}));
        })
        .await;
    let edit = server
        .mock_async(|when, then| {
            when.method(PATCH);
            then.status(500);
        })
        .await;
    let http = HttpBuilder::new("synthetic-bot-token")
        .application_id(ApplicationId::new(200000000000000002))
        .proxy(server.base_url())
        .ratelimiter_disabled(true)
        .build();

    assert_eq!(
        anime::command::defer_and_validate_search(&http, &command).await,
        None
    );
    defer.assert_async().await;
    edit.assert_calls_async(0).await;
}
