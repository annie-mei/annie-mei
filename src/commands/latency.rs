use std::{
    cell::RefCell,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use sentry::{
    Hub, Scope,
    protocol::{Log, LogAttribute, LogLevel},
};
use serenity::http::HttpError;
use tokio::task::{self, JoinHandle};
use tracing::{Span, dispatcher, instrument};

use super::BotCommand;

tokio::task_local! {
    static INVOCATION: RefCell<Invocation>;
    static SONG_IO: Arc<Mutex<SongIo>>;
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ReplyKind {
    Success,
    Fallback,
    Rejected,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Accepted,
    Rejected,
    Timeout,
    Error,
}

impl Transport {
    #[instrument(skip_all, level = "trace")]
    fn from_result<T>(result: &serenity::Result<T>) -> Self {
        match result {
            Ok(_) => Self::Accepted,
            Err(serenity::Error::Http(HttpError::Request(error))) if error.is_timeout() => {
                Self::Timeout
            }
            Err(serenity::Error::Http(HttpError::UnsuccessfulRequest(_))) => Self::Rejected,
            Err(_) => Self::Error,
        }
    }

    #[instrument(skip_all, level = "trace")]
    fn label(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Timeout => "timeout",
            Self::Error => "transport_error",
        }
    }
}

#[derive(Clone, Copy)]
struct Attempt {
    elapsed: Duration,
    status: Transport,
}

struct Invocation {
    command: BotCommand,
    received: Instant,
    receipt_hour: i64,
    ack_mode: Option<&'static str>,
    ack: Option<Attempt>,
    reply: Option<(Attempt, ReplyKind)>,
    used_fallback: bool,
    discord_io: Duration,
    song_io: Option<Arc<Mutex<SongIo>>>,
}

#[derive(Clone, Copy)]
pub(crate) enum SongStage {
    AniList,
    Mal,
    RedisRead,
    RedisWrite,
    Spotify,
}

#[derive(Clone, Copy)]
pub(crate) enum CacheEntry {
    Hit,
    NegativeHit,
    Miss,
    Error,
}

#[derive(Clone, Copy, Default)]
struct SongIo {
    elapsed: [Duration; 5],
    cache_reads: [u64; 4],
    cache_write_errors: u64,
    spotify_errors: u64,
}

#[instrument(skip_all, level = "trace")]
pub(crate) fn song_io_start() -> Option<Instant> {
    SONG_IO.try_with(|_| Instant::now()).ok()
}

#[instrument(skip_all, level = "trace")]
pub(crate) fn song_io_finish(stage: SongStage, started: Option<Instant>, failed: bool) {
    if let Some(started) = started {
        let elapsed = started.elapsed();
        let _ = SONG_IO.try_with(|io| {
            if let Ok(mut io) = io.lock() {
                io.elapsed[stage as usize] += elapsed;
                if failed {
                    match stage {
                        SongStage::RedisRead => io.cache_reads[CacheEntry::Error as usize] += 1,
                        SongStage::RedisWrite => io.cache_write_errors += 1,
                        SongStage::Spotify => io.spotify_errors += 1,
                        SongStage::AniList | SongStage::Mal => {}
                    }
                }
            }
        });
    }
}

#[instrument(skip_all, level = "trace")]
pub(crate) fn song_cache_entry(entry: CacheEntry) {
    let _ = SONG_IO.try_with(|io| {
        if let Ok(mut io) = io.lock() {
            io.cache_reads[entry as usize] += 1;
        }
    });
}

/// Keep both the trace and the per-invocation timings on the blocking worker.
#[instrument(skip_all, level = "trace")]
pub(crate) fn spawn_song_blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    let Ok(io) = SONG_IO.try_with(Arc::clone) else {
        return task::spawn_blocking(f);
    };
    let span = Span::current();
    let dispatch = dispatcher::get_default(Clone::clone);
    task::spawn_blocking(move || {
        dispatcher::with_default(&dispatch, || span.in_scope(|| SONG_IO.sync_scope(io, f)))
    })
}

/// Install one scope for the registered command, including cancellation or unwind.
#[instrument(skip_all, level = "trace")]
pub(crate) async fn track(command: BotCommand, received: Instant, run: impl Future<Output = ()>) {
    // Wall time only groups receipts into closed UTC cohorts. Durations are monotonic.
    let receipt_hour = chrono::Utc::now().timestamp().div_euclid(3600);
    let song_io = (command == BotCommand::Songs).then(|| Arc::new(Mutex::new(SongIo::default())));
    let invocation = Invocation {
        command,
        received,
        receipt_hour,
        ack_mode: None,
        ack: None,
        reply: None,
        used_fallback: false,
        discord_io: Duration::ZERO,
        song_io: song_io.clone(),
    };
    invocation.log("discord_command_latency_started", []);
    let run = INVOCATION.scope(RefCell::new(invocation), run);
    if let Some(io) = song_io {
        SONG_IO.scope(io, run).await;
    } else {
        run.await;
    }
}

/// Measure only the existing Discord await; return its result unchanged.
/// `None` is a defer; a direct response is both acknowledgement and final reply.
#[instrument(skip_all, level = "trace")]
pub(super) async fn discord<T>(
    is_callback: bool,
    reply_kind: Option<ReplyKind>,
    request: impl Future<Output = serenity::Result<T>>,
) -> serenity::Result<T> {
    let start = Instant::now();
    if is_callback {
        let mode = if reply_kind.is_some() {
            "direct"
        } else {
            "deferred"
        };
        let _ = INVOCATION.try_with(|invocation| invocation.borrow_mut().ack_mode = Some(mode));
    }
    let result = request.await;
    let end = Instant::now();
    let _ = INVOCATION.try_with(|invocation| {
        let mut invocation = invocation.borrow_mut();
        let attempt = Attempt {
            elapsed: end.duration_since(invocation.received),
            status: Transport::from_result(&result),
        };
        invocation.discord_io += end.duration_since(start);
        if is_callback {
            invocation.ack = Some(attempt);
        }
        if let Some(kind) = reply_kind {
            invocation.reply = Some((attempt, kind));
        }
    });
    result
}

#[instrument(skip_all, level = "trace")]
pub(crate) fn used_fallback() {
    let _ = INVOCATION.try_with(|invocation| invocation.borrow_mut().used_fallback = true);
}

impl Invocation {
    #[instrument(skip_all, level = "trace")]
    fn log(
        &self,
        body: &'static str,
        fields: impl IntoIterator<Item = (&'static str, LogAttribute)>,
    ) {
        Hub::with_active(|hub| {
            let Some(client) = hub.client() else { return };
            // Keep only trace linkage from the current scope. The SDK would otherwise
            // add its user attributes. Logs queue independently of trace sampling.
            let mut scope = Scope::default();
            scope.set_span(Hub::new_from_top(hub).configure_scope(|scope| scope.get_span()));
            client.capture_log(
                Log {
                    level: LogLevel::Info,
                    body: body.to_owned(),
                    trace_id: None,
                    timestamp: SystemTime::now(),
                    severity_number: None,
                    attributes: fields
                        .into_iter()
                        .chain([
                            ("command", self.command.name().into()),
                            ("receipt_hour", self.receipt_hour.into()),
                        ])
                        .map(|(name, value)| (name.to_owned(), value))
                        .collect(),
                },
                &scope,
            );
        });
    }
}

impl Drop for Invocation {
    #[instrument(skip_all, level = "trace")]
    fn drop(&mut self) {
        let song_io = self
            .song_io
            .as_ref()
            .and_then(|io| io.lock().ok().map(|io| *io));
        let degraded = self.used_fallback || song_io.is_some_and(|io| io.spotify_errors > 0);
        let reply = self.reply.map(|(attempt, _)| attempt);
        let outcome = match (self.ack, self.reply) {
            (Some(ack), _) if ack.status != Transport::Accepted => "ack_failed",
            (_, Some((attempt, _))) if attempt.status != Transport::Accepted => "reply_failed",
            (_, Some((_, ReplyKind::Rejected))) => "rejected",
            (_, Some((_, ReplyKind::Fallback))) => "fallback",
            (_, Some((_, ReplyKind::Success))) if degraded => "fallback",
            (_, Some((_, ReplyKind::Success))) => "success",
            (Some(_), None) => "missing_reply",
            (None, None) => "missing_ack",
        };
        let ack_status = self.ack.map_or("missing", |ack| ack.status.label());
        let reply_status = reply.map_or("missing", |reply| reply.status.label());
        let ms = |time: Duration| time.as_secs_f64() * 1000.0;
        let timing = [("ack_ms", self.ack), ("final_ms", reply)]
            .into_iter()
            .filter_map(|(name, attempt)| Some((name, ms(attempt?.elapsed).into())));
        let song_fields = song_io.into_iter().flat_map(|io| {
            [
                (
                    "anilist_ms",
                    ms(io.elapsed[SongStage::AniList as usize]).into(),
                ),
                ("mal_ms", ms(io.elapsed[SongStage::Mal as usize]).into()),
                (
                    "redis_read_ms",
                    ms(io.elapsed[SongStage::RedisRead as usize]).into(),
                ),
                (
                    "redis_write_ms",
                    ms(io.elapsed[SongStage::RedisWrite as usize]).into(),
                ),
                (
                    "spotify_ms",
                    ms(io.elapsed[SongStage::Spotify as usize]).into(),
                ),
                (
                    "cache_hits",
                    io.cache_reads[CacheEntry::Hit as usize].into(),
                ),
                (
                    "cache_negative_hits",
                    io.cache_reads[CacheEntry::NegativeHit as usize].into(),
                ),
                (
                    "cache_misses",
                    io.cache_reads[CacheEntry::Miss as usize].into(),
                ),
                (
                    "cache_read_errors",
                    io.cache_reads[CacheEntry::Error as usize].into(),
                ),
                ("cache_write_errors", io.cache_write_errors.into()),
                ("spotify_errors", io.spotify_errors.into()),
            ]
        });
        self.log(
            "discord_command_latency_finished",
            [
                ("outcome", outcome.into()),
                ("ack_mode", self.ack_mode.unwrap_or("none").into()),
                ("ack_status", ack_status.into()),
                ("reply_status", reply_status.into()),
                ("discord_ms", ms(self.discord_io).into()),
            ]
            .into_iter()
            .chain(timing)
            .chain(song_fields),
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use httpmock::{
        Method::{PATCH, POST},
        MockServer,
    };
    use sentry::{
        Client, ClientOptions, Envelope, SentryFutureExt, Transport,
        protocol::{EnvelopeItem, ItemContainer},
    };
    use serenity::{
        builder::EditInteractionResponse, http::HttpBuilder, model::application::Interaction,
    };

    use super::*;
    use crate::commands::{ping, response};

    #[derive(Default)]
    struct Logs(Mutex<Vec<Log>>);

    impl Transport for Logs {
        #[instrument(skip_all)]
        fn send_envelope(&self, envelope: Envelope) {
            for item in envelope.items() {
                if let EnvelopeItem::ItemContainer(ItemContainer::Logs(logs)) = item {
                    self.0
                        .lock()
                        .expect("log capture lock")
                        .extend(logs.iter().cloned());
                }
                assert!(
                    !matches!(item, EnvelopeItem::Transaction(_)),
                    "trace was sampled"
                );
            }
        }
    }

    #[instrument(skip_all)]
    pub(crate) async fn capture_logs(run: impl Future<Output = ()>) -> Vec<Log> {
        let logs = Arc::new(Logs::default());
        let client = Arc::new(Client::from(
            ClientOptions::new()
                .dsn("http://synthetic@localhost/1")
                .environment("controlled")
                .release("synthetic@0")
                .traces_sample_rate(0.0)
                .transport(Arc::clone(&logs)),
        ));
        let mut scope = Scope::default();
        scope.set_user(Some(sentry::User {
            id: Some("synthetic-user".into()),
            ..Default::default()
        }));
        let hub = Arc::new(Hub::new(Some(Arc::clone(&client)), Arc::new(scope)));
        let trace = async {
            let transaction =
                sentry::start_transaction(sentry::TransactionContext::new("fake", "command"));
            let trace_id = transaction.get_trace_context().trace_id;
            sentry::configure_scope(|scope| scope.set_span(Some(transaction.clone().into())));
            run.await;
            transaction.finish();
            trace_id
        }
        .bind_hub(hub)
        .await;
        assert!(client.flush(Some(Duration::from_secs(1))));
        let records = std::mem::take(&mut *logs.0.lock().expect("log capture lock"));
        for record in &records {
            assert_eq!(record.trace_id, Some(trace));
            assert_eq!(record.attributes["sentry.environment"], "controlled".into());
            assert_eq!(record.attributes["sentry.release"], "synthetic@0".into());
            assert!(!record.attributes.keys().any(|key| key.starts_with("user.")));
        }
        records
    }

    #[tokio::test]
    #[instrument(skip_all)]
    async fn unsampled_commands_emit_one_terminal_log_with_discord_timings() {
        let command = serde_json::from_str::<Interaction>(include_str!(
            "../../tests/fixtures/interactions/ping.json"
        ))
        .expect("valid fixture")
        .into_command()
        .expect("command interaction");
        let server = MockServer::start_async().await;
        let path = format!(
            "/api/v10/interactions/{}/{}/callback",
            command.id, command.token
        );
        let callback = server
            .mock_async(|when, then| {
                when.method(POST).path(&path);
                then.status(204);
            })
            .await;
        let edit_path = format!(
            "/api/v10/webhooks/{}/{}/messages/@original",
            command.application_id, command.token
        );
        let http = HttpBuilder::new("synthetic-bot-token")
            .application_id(command.application_id)
            .proxy(server.base_url())
            .ratelimiter_disabled(true)
            .build();
        let records = capture_logs(async {
            track(
                BotCommand::Ping,
                Instant::now() - Duration::from_millis(15),
                async {
                    ping::run_with_http(&http, &command)
                        .await
                        .expect("direct callback");
                },
            )
            .await;
            callback.assert_async().await;

            for kind in [ReplyKind::Success, ReplyKind::Fallback, ReplyKind::Rejected] {
                track(BotCommand::Anime, Instant::now(), async {
                    response::defer(&http, &command, false)
                        .await
                        .expect("deferred callback");
                    discord(false, Some(kind), async {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Ok(())
                    })
                    .await
                    .expect("final edit");
                })
                .await;
            }

            callback.delete_async().await;
            let rejection = server
                .mock_async(|when, then| {
                    when.method(POST).path(&path);
                    then.status(404).json_body(
                        serde_json::json!({"message": "Unknown interaction", "code": 10062}),
                    );
                })
                .await;
            track(BotCommand::Anime, Instant::now(), async {
                assert!(response::defer(&http, &command, false).await.is_err());
            })
            .await;
            let failed_edit = server
                .mock_async(|when, then| {
                    when.method(PATCH).path(&edit_path);
                    then.status(404).json_body(
                        serde_json::json!({"message": "Unknown interaction", "code": 10062}),
                    );
                })
                .await;
            track(BotCommand::Anime, Instant::now(), async {
                discord(true, None, async { Ok(()) })
                    .await
                    .expect("deferred callback");
                assert!(
                    response::edit(
                        &http,
                        &command,
                        EditInteractionResponse::new().content("fake"),
                        ReplyKind::Success
                    )
                    .await
                    .is_err()
                );
            })
            .await;
            rejection.assert_async().await;
            failed_edit.assert_async().await;
            let cancelled = tokio::time::timeout(
                Duration::from_millis(1),
                track(BotCommand::Anime, Instant::now(), async {
                    discord(true, None, async { Ok(()) })
                        .await
                        .expect("deferred callback");
                    std::future::pending::<()>().await;
                }),
            )
            .await;
            assert!(cancelled.is_err());
        })
        .await;

        let expected = [
            "success",
            "success",
            "fallback",
            "rejected",
            "ack_failed",
            "reply_failed",
            "missing_reply",
        ];
        assert_eq!(records.len(), 2 * expected.len());
        for (pair, outcome) in records.chunks_exact(2).zip(expected) {
            assert_eq!(pair[0].body, "discord_command_latency_started");
            assert_eq!(pair[1].body, "discord_command_latency_finished");
            assert_eq!(
                pair[0].attributes["receipt_hour"],
                pair[1].attributes["receipt_hour"]
            );
            assert_eq!(pair[1].attributes["outcome"], outcome.into());
        }
        let direct = &records[1].attributes;
        assert_eq!(direct["ack_mode"], "direct".into());
        assert_eq!(direct["ack_ms"], direct["final_ms"]);
        assert!(direct["ack_ms"].0.as_f64().expect("numeric duration") >= 15.0);
        let deferred = &records[3].attributes;
        assert_eq!(deferred["ack_mode"], "deferred".into());
        assert!(
            deferred["final_ms"].0.as_f64().expect("numeric duration")
                - deferred["ack_ms"].0.as_f64().expect("numeric duration")
                >= 25.0
        );
        assert_eq!(records[9].attributes["ack_status"], "rejected".into());
        assert!(!records[9].attributes.contains_key("final_ms"));
        assert_eq!(records[11].attributes["reply_status"], "rejected".into());
    }
}
