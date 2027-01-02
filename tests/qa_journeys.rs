//! Application journeys, not live Discord E2E. Run with `scripts/qa.sh`.
//! Only the HTTP boundaries are simulated; routing, SQLx, cache, parsing and
//! response serialization execute production code.

use std::{
    env,
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, Instant},
};

use annie_mei::{
    commands::{BotCommand, context::CommandContext, dispatch_command, dispatch_component},
    utils::{
        database::{DatabasePoolKey, DbPool, run_migrations},
        requests::anilist::AniListClient,
        statics::REDIS_URL,
    },
};
use axum::{
    Json, Router,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use httpmock::{Method as MockMethod, MockServer};
use sentry::{
    Client, ClientOptions, Envelope, Hub, Scope, SentryFutureExt, Transport,
    protocol::{EnvelopeItem, ItemContainer, Log},
};
use serde_json::{Value, json};
use serenity::{
    all::{ApplicationId, Interaction, Message},
    cache::Cache,
    http::HttpBuilder,
    prelude::{RwLock, TypeMap},
};
use sqlx::postgres::PgPoolOptions;
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle, time::timeout};
use tracing::instrument;

const QA_DATABASE_URL: &str = "QA_DATABASE_URL";
const APPLICATION: u64 = 200000000000000002;
const USER: &str = "200000000000000005";
const OTHER_USER: &str = "200000000000000006";
const GUILD: &str = "200000000000000007";
const TOKEN: &str = "synthetic-qa-token";

#[derive(Clone)]
enum Upstream {
    Success,
    EmptySearchThenSuccess,
    SearchResponses { first: Value, next: Value },
    RomajiOutageThenSuccess { native: Value, preferred: Value },
    Unavailable,
    Timeout,
}

#[derive(Debug)]
struct Request {
    method: Method,
    path: String,
    body: Value,
    arrived_at: Instant,
}

#[derive(Clone)]
struct ServerState {
    requests: Arc<Mutex<Vec<Request>>>,
    graphql_calls: Arc<std::sync::atomic::AtomicUsize>,
    upstream: Upstream,
}

// A recording server, not a Discord emulator: record exact wire requests,
// return valid response schemas, and reject every unspecified route.
#[instrument(skip_all)]
async fn record_request(
    State(state): State<ServerState>,
    method: Method,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    let path = uri.path();
    state.requests.lock().await.push(Request {
        method: method.clone(),
        path: path.replace(TOKEN, "<token>"),
        body,
        arrived_at: Instant::now(),
    });
    if method == Method::POST && path == "/graphql" {
        match &state.upstream {
            Upstream::Success => {
                return Json(
                    serde_json::from_str::<Value>(include_str!("fixtures/anilist/qa-anime.json"))
                        .expect("valid fixture"),
                )
                .into_response();
            }
            Upstream::EmptySearchThenSuccess => {
                let call = state
                    .graphql_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if call == 0 {
                    return Json(
                        serde_json::from_str::<Value>(r#"{"data":{"Page":{"media":[]}}}"#)
                            .expect("valid empty search fixture"),
                    )
                    .into_response();
                }
                return Json(
                    serde_json::from_str::<Value>(include_str!("fixtures/anilist/qa-anime.json"))
                        .expect("valid fixture"),
                )
                .into_response();
            }
            Upstream::SearchResponses { first, next } => {
                let call = state
                    .graphql_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Json(if call == 0 { first } else { next }.clone()).into_response();
            }
            Upstream::RomajiOutageThenSuccess { native, preferred } => {
                let call = state
                    .graphql_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return match call {
                    0 | 2 => Json(native.clone()).into_response(),
                    1 => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    3 => Json(preferred.clone()).into_response(),
                    _ => StatusCode::BAD_REQUEST.into_response(),
                };
            }
            Upstream::Unavailable => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            Upstream::Timeout => {
                // Longer than both the injected HTTP timeout and journey deadline.
                tokio::time::sleep(Duration::from_secs(30)).await;
                return StatusCode::GATEWAY_TIMEOUT.into_response();
            }
        }
    }
    if method == Method::POST
        && path.starts_with("/api/v10/interactions/")
        && path.ends_with(&format!("/{TOKEN}/callback"))
    {
        return StatusCode::NO_CONTENT.into_response();
    }
    if method == Method::PATCH
        && path == format!("/api/v10/webhooks/{APPLICATION}/{TOKEN}/messages/@original")
    {
        return Json(message()).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

#[instrument(skip_all)]
fn message() -> Value {
    json!({
        "id": "200000000000000008", "channel_id": "200000000000000004",
        "author": {"id": APPLICATION.to_string(), "username": "qa-bot", "bot": true, "discriminator": "0000", "avatar": null},
        "content": "", "timestamp": "2026-01-01T00:00:00Z", "edited_timestamp": null,
        "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
        "attachments": [], "embeds": [], "pinned": false, "type": 0,
        "flags": 64, "components": []
    })
}

struct Journey {
    ctx: CommandContext,
    pool: DbPool,
    requests: Arc<Mutex<Vec<Request>>>,
    server: JoinHandle<()>,
    sequence: u64,
}

impl Journey {
    #[instrument(skip_all)]
    async fn new(upstream: Upstream) -> Self {
        // No DATABASE_URL fallback: accidental normal test invocation must not
        // touch a shared DB. The runner supplies a fresh loopback service.
        let database_url = env::var(QA_DATABASE_URL).expect("run scripts/qa.sh");
        let parsed = url::Url::parse(&database_url).expect("valid QA database URL");
        assert_eq!(parsed.host_str(), Some("127.0.0.1"));
        assert_eq!(parsed.username(), "annie_qa");
        let redis_url = env::var(REDIS_URL).expect("run scripts/qa.sh");
        assert_eq!(
            url::Url::parse(&redis_url)
                .expect("valid QA Redis URL")
                .host_str(),
            Some("127.0.0.1")
        );
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(3))
            .connect(&database_url)
            .await
            .expect("disposable PostgreSQL available");
        run_migrations(&pool).await.expect("bot migrations apply");

        // Confirm the HTTP response fixture actually deserializes. The app's
        // existing adapters discard some edit errors, so {} is not sufficient.
        serde_json::from_value::<Message>(message()).expect("valid Discord message response");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .fallback(record_request)
            .with_state(ServerState {
                requests: requests.clone(),
                graphql_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                upstream,
            });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test HTTP");
        let address = format!("http://{}", listener.local_addr().expect("local address"));
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve fixture requests");
        });
        let http = HttpBuilder::new("synthetic-bot-token")
            .proxy(&address)
            .application_id(ApplicationId::new(APPLICATION))
            .ratelimiter_disabled(true)
            .build();
        let mut data = TypeMap::new();
        data.insert::<DatabasePoolKey>(pool.clone());
        Self {
            ctx: CommandContext {
                http: Arc::new(http),
                cache: Arc::new(Cache::new()),
                data: Arc::new(RwLock::new(data)),
                anilist: AniListClient::new(
                    format!("{address}/graphql").parse().expect("local URL"),
                    Duration::from_millis(500),
                )
                .expect("AniList client"),
            },
            pool,
            requests,
            server,
            sequence: 100,
        }
    }

    #[instrument(skip_all)]
    async fn dispatch(&mut self, mut payload: Value, expected_upstream: &[(&str, Value)]) -> Value {
        self.sequence += 1;
        let id = 200000000000000000 + self.sequence;
        payload["id"] = json!(id.to_string());
        let component = payload["type"] == 3;
        let ephemeral = payload["data"]["name"] == "settings";
        let interaction: Interaction =
            serde_json::from_value(payload).expect("interaction fixture");
        let started = Instant::now();
        timeout(Duration::from_secs(5), async {
            match interaction {
                Interaction::Command(mut command) => {
                    dispatch_command(&self.ctx, &mut command, started).await
                }
                Interaction::Component(mut component) => {
                    dispatch_component(&self.ctx, &mut component).await
                }
                _ => panic!("expected command or component"),
            }
        })
        .await
        .expect("journey must complete within five seconds");

        let requests = std::mem::take(&mut *self.requests.lock().await);
        let expected_count = expected_upstream.len() + 2;
        assert_eq!(
            requests.len(),
            expected_count,
            "unexpected HTTP sequence: {requests:?}"
        );
        assert_eq!(requests[0].method, Method::POST);
        assert_eq!(
            requests[0].path,
            format!("/api/v10/interactions/{id}/<token>/callback")
        );
        assert_eq!(requests[0].body["type"], if component { 6 } else { 5 });
        assert!(
            requests[0].arrived_at.duration_since(started) < Duration::from_secs(3),
            "Discord acknowledgement deadline exceeded"
        );
        let flags = requests[0].body["data"]["flags"].as_u64().unwrap_or(0);
        assert_eq!(flags, if ephemeral { 64 } else { 0 });
        for (request, (query_fragment, variables)) in requests[1..].iter().zip(expected_upstream) {
            assert_eq!(&request.body["variables"], variables);
            assert_eq!(request.method, Method::POST);
            assert_eq!(request.path, "/graphql", "must defer before upstream work");
            assert!(
                request.body["query"]
                    .as_str()
                    .expect("GraphQL query")
                    .contains(*query_fragment)
            );
        }
        let edit = requests.last().expect("response edit");
        assert_eq!(edit.method, Method::PATCH);
        assert_eq!(
            edit.path,
            format!("/api/v10/webhooks/{APPLICATION}/<token>/messages/@original")
        );
        edit.body.clone()
    }
}

impl Drop for Journey {
    #[instrument(skip_all)]
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[instrument(skip_all)]
fn command(name: &str, user: &str, search: Option<&str>) -> Value {
    let mut payload: Value =
        serde_json::from_str(include_str!("fixtures/interactions/anime-invalid.json"))
            .expect("base interaction");
    payload["token"] = json!(TOKEN);
    payload["user"]["id"] = json!(user);
    payload["authorizing_integration_owners"]["1"] = json!(user);
    payload["data"]["name"] = json!(name);
    payload["data"]["options"] = search.map_or(json!([]), |search| {
        let mut options = vec![json!({"name": "search", "type": 3, "value": search})];
        if name == "character" {
            options.push(json!({"name": "spoilers", "type": 3, "value": "disallow"}));
        }
        json!(options)
    });
    payload
}

#[instrument(skip_all)]
fn component(user: &str, custom_id: &str, value: Option<&str>, permissions: Option<u64>) -> Value {
    let mut payload = command("settings", user, None);
    payload["type"] = json!(3);
    payload["data"] = match value {
        Some(value) => json!({"custom_id": custom_id, "component_type": 3, "values": [value]}),
        None => json!({"custom_id": custom_id, "component_type": 2}),
    };
    payload["message"] = message();
    if let Some(permissions) = permissions {
        payload["guild_id"] = json!(GUILD);
        payload["context"] = json!(0);
        payload["member"] = json!({
            "user": payload["user"].clone(), "roles": [], "joined_at": "2026-01-01T00:00:00Z",
            "deaf": false, "mute": false, "flags": 0, "permissions": permissions.to_string()
        });
        payload.as_object_mut().expect("object").remove("user");
    }
    payload
}

#[instrument(skip_all)]
fn content(response: &Value) -> &str {
    response["content"].as_str().expect("text response")
}

#[derive(Default)]
struct CatalogLogs(SyncMutex<Vec<Log>>);

impl Transport for CatalogLogs {
    #[instrument(skip_all)]
    fn send_envelope(&self, envelope: Envelope) {
        for item in envelope.items() {
            match item {
                EnvelopeItem::ItemContainer(ItemContainer::Logs(logs)) => {
                    self.0
                        .lock()
                        .expect("log capture lock")
                        .extend_from_slice(logs);
                }
                EnvelopeItem::Transaction(_) => panic!("catalog trace was sampled"),
                _ => {}
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires a clean synthetic environment; run scripts/qa.sh"]
#[instrument(skip_all)]
async fn catalog_commands_acknowledge_and_finish_through_dispatch() {
    let server = MockServer::start_async().await;
    let ctx = CommandContext {
        http: Arc::new(
            HttpBuilder::new("synthetic-bot-token")
                .proxy(server.base_url())
                .application_id(ApplicationId::new(APPLICATION))
                .ratelimiter_disabled(true)
                .build(),
        ),
        cache: Arc::new(Cache::new()),
        data: Arc::new(RwLock::new(TypeMap::new())),
        anilist: AniListClient::new(
            format!("{}/graphql", server.base_url())
                .parse()
                .expect("local URL"),
            Duration::from_millis(500),
        )
        .expect("AniList client"),
    };
    let edit = server
        .mock_async(|when, then| {
            when.method(MockMethod::PATCH).path(format!(
                "/api/v10/webhooks/{APPLICATION}/{TOKEN}/messages/@original"
            ));
            then.status(200).json_body(message());
        })
        .await;
    let logs = Arc::new(CatalogLogs::default());
    let client = Arc::new(Client::from(
        ClientOptions::new()
            .dsn("http://synthetic@localhost/1")
            .traces_sample_rate(0.0)
            .transport(Arc::clone(&logs)),
    ));
    let hub = Arc::new(Hub::new(
        Some(Arc::clone(&client)),
        Arc::new(Scope::default()),
    ));
    let mut edits = 0;
    for (index, entry) in BotCommand::ALL.into_iter().enumerate() {
        let mut payload = command(entry.name(), USER, None);
        let id = 200000000000000000 + index;
        payload["id"] = json!(id.to_string());
        let mut interaction = serde_json::from_value::<Interaction>(payload)
            .expect("valid fixture")
            .into_command()
            .expect("slash command");
        let callback = server
            .mock_async(|when, then| {
                when.method(MockMethod::POST)
                    .path(format!("/api/v10/interactions/{id}/{TOKEN}/callback"));
                then.status(204);
            })
            .await;
        async {
            let trace =
                sentry::start_transaction(sentry::TransactionContext::new(entry.name(), "command"));
            sentry::configure_scope(|scope| scope.set_span(Some(trace.clone().into())));
            timeout(
                Duration::from_secs(3),
                dispatch_command(
                    &ctx,
                    &mut interaction,
                    Instant::now() - Duration::from_millis(20),
                ),
            )
            .await
            .expect("command must finish with fake dependencies");
            trace.finish();
        }
        .bind_hub(Arc::clone(&hub))
        .await;
        callback.assert_async().await;
        if !matches!(entry, BotCommand::Ping | BotCommand::Help) {
            edits += 1;
        }
        edit.assert_calls_async(edits).await;
    }
    edit.assert_calls_async(11).await;
    assert!(client.flush(Some(Duration::from_secs(1))));
    let records = logs.0.lock().expect("log capture lock");
    assert_eq!(records.len(), 2 * BotCommand::ALL.len());
    for (pair, entry) in records.chunks_exact(2).zip(BotCommand::ALL) {
        assert_eq!(pair[0].body, "discord_command_latency_started");
        assert_eq!(pair[1].body, "discord_command_latency_finished");
        for log in pair {
            assert_eq!(log.attributes["command"], entry.name().into());
        }
        let name = entry.name();
        let terminal = &pair[1].attributes;
        assert_eq!(terminal["ack_status"], "accepted".into(), "{name}");
        assert_eq!(terminal["reply_status"], "accepted".into(), "{name}");
        let ack = terminal["ack_ms"]
            .0
            .as_f64()
            .expect("numeric acknowledgement duration");
        let final_reply = terminal["final_ms"]
            .0
            .as_f64()
            .expect("numeric final reply duration");
        assert!(ack >= 20.0 && final_reply >= ack, "{name}");
        if matches!(entry, BotCommand::Ping | BotCommand::Help) {
            assert_eq!(terminal["ack_mode"], "direct".into(), "{name}");
            assert_eq!(ack, final_reply, "{name}");
        } else {
            assert_eq!(terminal["ack_mode"], "deferred".into(), "{name}");
        }
    }
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn settings_persist_into_anime_response_and_real_cache() {
    let mut journey = Journey::new(Upstream::Success).await;
    let opened = journey.dispatch(command("settings", USER, None), &[]).await;
    assert!(content(&opened).contains("User: not set"));
    let title_button = opened["components"][0]["components"][1]["custom_id"]
        .as_str()
        .expect("title button");
    assert_eq!(title_button, "settings:category:title_display");
    let category = journey
        .dispatch(component(USER, title_button, None, None), &[])
        .await;
    let select = category["components"][1]["components"][0]["custom_id"]
        .as_str()
        .expect("user select");
    assert_eq!(select, "settings:set:user:title_display");
    let saved = journey
        .dispatch(component(USER, select, Some("english"), None), &[])
        .await;
    assert!(content(&saved).contains("Saved `english`"));
    // Independent SQL assertion: do not derive expected state through production resolvers.
    let stored: String = sqlx::query_scalar("SELECT setting_value FROM annie_mei.user_settings WHERE discord_user_id = $1 AND setting_key = 'title_display'")
        .bind(USER).fetch_one(&journey.pool).await.expect("saved row");
    assert_eq!(stored, "english");
    let reopened = journey.dispatch(command("settings", USER, None), &[]).await;
    assert!(content(&reopened).contains("Effective: `english` (English title) (user override)"));
    let category = journey
        .dispatch(component(USER, title_button, None, None), &[])
        .await;
    let options = category["components"][1]["components"][0]["options"]
        .as_array()
        .expect("menu options");
    let selected: Vec<_> = options
        .iter()
        .filter(|option| option["default"].as_bool().unwrap_or(false))
        .map(|option| option["value"].as_str().expect("value"))
        .collect();
    assert_eq!(selected, ["english"]);

    let anime = journey
        .dispatch(
            command("anime", USER, Some("Hoshi no Tabi")),
            &[("Page", json!({"search":"Hoshi no Tabi"}))],
        )
        .await;
    assert_eq!(anime["embeds"][0]["title"], "Journey Among Stars");
    assert_eq!(anime["embeds"][0]["url"], "https://anilist.co/anime/900001");
    let other = journey
        .dispatch(command("anime", OTHER_USER, Some("Hoshi no Tabi")), &[])
        .await;
    assert_eq!(
        other["embeds"][0]["title"], "Hoshi No Tabi",
        "user preferences must not leak through cache"
    );

    let (cached, ttl): (String, i64) = tokio::task::spawn_blocking(|| {
        let client = redis::Client::open(env::var(REDIS_URL).expect("runner Redis URL"))
            .expect("Redis client");
        let mut connection = client.get_connection().expect("Redis connection");
        let value = redis::cmd("GET")
            .arg("Anime:Hoshi no Tabi")
            .query(&mut connection)
            .expect("cached response");
        let ttl = redis::cmd("TTL")
            .arg("Anime:Hoshi no Tabi")
            .query(&mut connection)
            .expect("cache TTL");
        (value, ttl)
    })
    .await
    .expect("cache assertions");
    assert_eq!(
        serde_json::from_str::<Value>(&cached).expect("cached JSON")["data"]["Page"]["media"][0]["id"],
        900001
    );
    assert!(
        (1..=18_000).contains(&ttl),
        "cache should expire, got {ttl}"
    );
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn guild_settings_require_manage_guild_and_preserve_stored_value() {
    let mut journey = Journey::new(Upstream::Success).await;
    let control = "settings:set:guild:title_display";
    let allowed = journey
        .dispatch(component(USER, control, Some("native"), Some(32)), &[])
        .await;
    assert!(content(&allowed).contains("Saved `native`"));
    let denied = journey
        .dispatch(
            component(OTHER_USER, control, Some("english"), Some(0)),
            &[],
        )
        .await;
    assert!(content(&denied).contains("You need the Manage Server permission"));
    let stored: String = sqlx::query_scalar("SELECT setting_value FROM annie_mei.guild_settings WHERE guild_id = $1 AND setting_key = 'title_display'")
        .bind(GUILD).fetch_one(&journey.pool).await.expect("guild row");
    assert_eq!(stored, "native");
    let personal_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM annie_mei.user_settings WHERE discord_user_id = $1",
    )
    .bind(OTHER_USER)
    .fetch_one(&journey.pool)
    .await
    .expect("personal rows");
    assert_eq!(
        personal_count, 0,
        "denied guild write must not become a personal write"
    );
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn anime_upstream_failure_finishes_deferred_response() {
    let mut journey = Journey::new(Upstream::Unavailable).await;
    let response = journey
        .dispatch(
            command("anime", USER, Some("qa unavailable anime")),
            &[("Page", json!({"search":"qa unavailable anime"}))],
        )
        .await;
    assert_eq!(content(&response), "I couldn't find that anime on AniList.");
    assert!(response.get("embeds").is_none());
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn anime_upstream_timeout_finishes_deferred_response() {
    let mut journey = Journey::new(Upstream::Timeout).await;
    let response = journey
        .dispatch(
            command("anime", USER, Some("qa timeout anime")),
            &[("Page", json!({"search":"qa timeout anime"}))],
        )
        .await;
    // Preserve the current contract: timeouts and missing results share this copy.
    assert_eq!(content(&response), "I couldn't find that anime on AniList.");
    assert!(response.get("embeds").is_none());
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn studio_and_recommendations_use_the_local_anilist_endpoint() {
    let mut journey = Journey::new(Upstream::Unavailable).await;
    let studio = journey
        .dispatch(
            command("studio", USER, Some("qa studio")),
            &[("Studio(search:", json!({"search":"qa studio"}))],
        )
        .await;
    assert_eq!(
        content(&studio),
        "I couldn't reach AniList to look up that studio. Please try again shortly."
    );

    for (search, variables) in [
        ("900002", json!({"id":900002})),
        ("qa source", json!({"search":"qa source"})),
    ] {
        let mut payload = command("recommend", USER, Some(search));
        payload["data"]["options"]
            .as_array_mut()
            .expect("command options")
            .insert(0, json!({"name":"type", "type":3, "value":"anime"}));
        let response = journey
            .dispatch(payload, &[("recommendations(", variables)])
            .await;
        assert_eq!(content(&response), "I couldn't find that anime on AniList.");
    }
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn empty_anilist_search_outage_is_not_cached_and_recovers_immediately() {
    let mut journey = Journey::new(Upstream::EmptySearchThenSuccess).await;
    let search = "Outage Recovery Anime";

    // First search hits AniList during an outage returning Page.media: [].
    let during_outage = journey
        .dispatch(
            command("anime", USER, Some(search)),
            &[("Page", json!({"search": search}))],
        )
        .await;
    assert_eq!(
        content(&during_outage),
        "I couldn't find that anime on AniList."
    );
    assert!(during_outage.get("embeds").is_none());

    // Confirm Redis did NOT store the empty search response.
    let cached_during_outage: Option<String> = tokio::task::spawn_blocking(move || {
        let client = redis::Client::open(env::var(REDIS_URL).expect("runner Redis URL"))
            .expect("Redis client");
        let mut connection = client.get_connection().expect("Redis connection");
        redis::cmd("GET")
            .arg(format!("Anime:{search}"))
            .query(&mut connection)
            .expect("query Redis key")
    })
    .await
    .expect("Redis check task");
    assert!(
        cached_during_outage.is_none(),
        "empty AniList search response must not be cached in Redis"
    );

    // Once AniList recovers, the very next search hits upstream and returns the real result.
    let after_recovery = journey
        .dispatch(
            command("anime", USER, Some(search)),
            &[("Page", json!({"search": search}))],
        )
        .await;
    assert_eq!(
        after_recovery["embeds"][0]["url"],
        "https://anilist.co/anime/900001"
    );

    // The recovered non-empty response IS cached and served without another upstream call.
    let cached_hit = journey
        .dispatch(command("anime", OTHER_USER, Some(search)), &[])
        .await;
    assert_eq!(
        cached_hit["embeds"][0]["url"],
        "https://anilist.co/anime/900001"
    );
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn japanese_romaji_outage_preserves_native_result_without_hiding_recovery() {
    let mut native: Value = serde_json::from_str(include_str!("fixtures/anilist/qa-anime.json"))
        .expect("valid anime fixture");
    native["data"]["Page"]["media"][0]["recommendations"] = json!({"nodes":[{
        "rating": 42,
        "mediaRecommendation": {
            "type": "ANIME", "title": {"romaji": "Fixture Recommendation"},
            "genres": [], "siteUrl": "https://anilist.co/anime/900003"
        }
    }]});
    let mut preferred = native.clone();
    preferred["data"]["Page"]["media"][0]["id"] = json!(900002);
    preferred["data"]["Page"]["media"][0]["siteUrl"] = json!("https://anilist.co/anime/900002");

    let search = "ほしのたび";
    for (name, query) in [("anime", "Page"), ("recommend", "recommendations(")] {
        let mut journey = Journey::new(Upstream::RomajiOutageThenSuccess {
            native: native.clone(),
            preferred: preferred.clone(),
        })
        .await;
        let mut payload = command(name, USER, Some(search));
        if name == "recommend" {
            payload["data"]["options"]
                .as_array_mut()
                .expect("command options")
                .insert(0, json!({"name":"type", "type":3, "value":"anime"}));
        }
        let expected_lookups = [
            (query, json!({"search": search})),
            (query, json!({"search": "hoshi no tabi"})),
        ];

        let degraded = journey.dispatch(payload.clone(), &expected_lookups).await;
        assert_eq!(
            degraded["embeds"][0]["url"], "https://anilist.co/anime/900001",
            "{name} lost the native result"
        );
        let recovered = journey.dispatch(payload.clone(), &expected_lookups).await;
        assert_eq!(
            recovered["embeds"][0]["url"], "https://anilist.co/anime/900002",
            "{name} did not recover the preferred result"
        );
        let cached = journey.dispatch(payload, &[]).await;
        assert_eq!(
            cached["embeds"][0]["url"],
            "https://anilist.co/anime/900002"
        );
    }
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn malformed_anilist_search_is_not_cached() {
    let mut journey = Journey::new(Upstream::SearchResponses {
        first: json!({"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}}}),
        next: json!({"data":{"Page":{"characters":[{"id":2}]}}}),
    })
    .await;
    let search = "Malformed upstream fixture";
    for (name, key) in [("anime", "Anime"), ("character", "character:v2")] {
        let response = journey
            .dispatch(
                command(name, USER, Some(search)),
                &[("Page", json!({"search": search}))],
            )
            .await;
        assert!(content(&response).contains("couldn't find"));
        let cached: Option<String> = tokio::task::spawn_blocking(move || {
            let client = redis::Client::open(env::var(REDIS_URL).expect("runner Redis URL"))
                .expect("Redis client");
            redis::cmd("GET")
                .arg(format!("{key}:{search}"))
                .query(&mut client.get_connection().expect("Redis connection"))
                .expect("query Redis key")
        })
        .await
        .expect("Redis check task");
        assert!(
            cached.is_none(),
            "malformed {name} response was cached: {cached:?}"
        );
    }
}

#[tokio::test]
#[ignore = "requires disposable services; run scripts/qa.sh"]
#[instrument]
async fn malformed_anilist_cache_hits_are_replaced_and_reused() {
    let anime: Value = serde_json::from_str(include_str!("fixtures/anilist/qa-anime.json"))
        .expect("valid anime fixture");
    let mut manga = anime.clone();
    manga["data"]["Page"]["media"][0]["type"] = json!("MANGA");
    manga["data"]["Page"]["media"][0]["siteUrl"] = json!("https://anilist.co/manga/900001");
    let character = json!({"data":{"Page":{"characters":[{
        "id": 900003, "name": {"full":"Fixture Hero"},
        "siteUrl": "https://anilist.co/character/900003"
    }]}}});
    for (name, key, malformed, healthy, url) in [
        (
            "anime",
            "Anime",
            json!({"data":{"Page":{"media":[{"id":1,"type":"ANIME"}]}}}),
            anime,
            "https://anilist.co/anime/900001",
        ),
        (
            "manga",
            "Manga",
            json!({"data":{"Page":{"media":[{"id":1,"type":"MANGA"}]}}}),
            manga,
            "https://anilist.co/manga/900001",
        ),
        (
            "character",
            "character:v2",
            json!({"data":{"Page":{"characters":[{"id":1}]}}}),
            character,
            "https://anilist.co/character/900003",
        ),
    ] {
        let mut journey = Journey::new(Upstream::SearchResponses {
            first: healthy.clone(),
            next: json!({"errors":[{"message":"Unexpected extra request"}]}),
        })
        .await;
        let search = "Legacy cache fixture";
        let cache_key = format!("{key}:{search}");
        let seed_key = cache_key.clone();
        tokio::task::spawn_blocking(move || {
            let client = redis::Client::open(env::var(REDIS_URL).expect("runner Redis URL"))
                .expect("Redis client");
            redis::cmd("SETEX")
                .arg(seed_key)
                .arg(60)
                .arg(malformed.to_string())
                .query::<()>(&mut client.get_connection().expect("Redis connection"))
                .expect("seed malformed Redis value");
        })
        .await
        .expect("Redis seed task");

        let recovered = journey
            .dispatch(
                command(name, USER, Some(search)),
                &[("Page", json!({"search": search}))],
            )
            .await;
        assert_eq!(recovered["embeds"][0]["url"], url);
        let (cached, ttl): (String, i64) = tokio::task::spawn_blocking(move || {
            let client = redis::Client::open(env::var(REDIS_URL).expect("runner Redis URL"))
                .expect("Redis client");
            redis::pipe()
                .get(&cache_key)
                .ttl(&cache_key)
                .query(&mut client.get_connection().expect("Redis connection"))
                .expect("read Redis replacement and TTL")
        })
        .await
        .expect("Redis check task");
        assert_eq!(
            serde_json::from_str::<Value>(&cached).expect("cached JSON"),
            healthy
        );
        assert!(
            (17_990..=18_000).contains(&ttl),
            "expected normal TTL, got {ttl}"
        );

        let cached_hit = journey
            .dispatch(command(name, OTHER_USER, Some(search)), &[])
            .await;
        assert_eq!(cached_hit["embeds"][0]["url"], url);
    }
}
